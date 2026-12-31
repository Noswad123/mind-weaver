use std::{env, path::Path};

use regex::Regex;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParseContext {
    pub source_rel_path: String,
    pub notes_root_abs: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LinkType {
    Internal,
    External,
}

impl Default for LinkType {
    fn default() -> Self {
        Self::Internal
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Link {
    #[serde(rename = "type")]
    pub link_type: LinkType,
    pub target: String,
    pub label: String,
    pub resolved_path: String,
}

pub fn parse_links(content: &str, source_path: &str) -> Vec<Link> {
    parse_links_with_context(
        content,
        &ParseContext {
            source_rel_path: source_path.to_string(),
            notes_root_abs: String::new(),
        },
    )
}

pub fn parse_links_with_context(content: &str, ctx: &ParseContext) -> Vec<Link> {
    let mut links = Vec::new();

    // Pattern A: {:label:}[link], Pattern B: [link]{:label:}
    let internal = Regex::new(r#"\{:([^}]+):}\[([^\]]+)]|\[([^\]]+)]\{:([^}]+):}"#)
        .expect("valid internal link regex");
    let external = Regex::new(r#"\{(https?://[^}]+)}\[([^\]]+)]|\[([^\]]+)]\{(https?://[^}]+)}"#)
        .expect("valid external link regex");
    let wiki_link = Regex::new(r#"\[\[([^\]|#]+(?:#[^\]|]+)?)(?:\|([^\]]+))?\]\]"#)
        .expect("valid wiki link regex");
    let markdown_link =
        Regex::new(r#"(!?)\[([^\]]+)]\(([^)]+)\)"#).expect("valid markdown link regex");

    for captures in internal.captures_iter(content) {
        let raw_path = capture_first(&captures, &[1, 4]);
        let label = capture_first(&captures, &[2, 3]);
        links.push(Link {
            link_type: LinkType::Internal,
            target: raw_path.clone(),
            label,
            resolved_path: resolve_internal_link(&raw_path),
        });
    }

    for captures in external.captures_iter(content) {
        let url = capture_first(&captures, &[1, 4]);
        let label = capture_first(&captures, &[2, 3]);
        links.push(Link {
            link_type: LinkType::External,
            target: url,
            label,
            resolved_path: String::new(),
        });
    }

    for captures in wiki_link.captures_iter(content) {
        let raw_target =
            normalize_wiki_link_target(captures.get(1).map(|m| m.as_str()).unwrap_or_default());
        if raw_target.is_empty() {
            continue;
        }
        let label = captures
            .get(2)
            .map(|m| m.as_str().trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| raw_target.clone());
        links.push(Link {
            link_type: LinkType::Internal,
            target: raw_target.clone(),
            label,
            resolved_path: resolve_local_path(split_once_any(&raw_target, ['#', '?']), ctx),
        });
    }

    for captures in markdown_link.captures_iter(content) {
        if captures.get(1).map(|m| m.as_str()).unwrap_or_default() == "!" {
            continue;
        }
        let label = captures
            .get(2)
            .map(|m| m.as_str().trim().to_string())
            .unwrap_or_default();
        let target = captures
            .get(3)
            .map(|m| m.as_str().trim().trim_matches(['<', '>']).to_string())
            .unwrap_or_default();
        if target.is_empty() || target.starts_with('#') {
            continue;
        }
        if is_external_link_target(&target) {
            links.push(Link {
                link_type: LinkType::External,
                target,
                label,
                resolved_path: String::new(),
            });
            continue;
        }
        links.push(Link {
            link_type: LinkType::Internal,
            resolved_path: resolve_markdown_local_link_with_context(&target, ctx),
            target,
            label,
        });
    }

    links
}

pub fn resolve_internal_link(raw_path: &str) -> String {
    let mut clean = raw_path.trim().to_string();
    clean = clean.trim_start_matches('$').to_string();
    clean = split_once_any(&clean, ['#', '?']).to_string();
    clean = clean.strip_suffix(".md").unwrap_or(&clean).to_string();
    clean_path(&clean)
}

pub fn resolve_markdown_local_link(raw_path: &str, source_path: &str) -> String {
    resolve_markdown_local_link_with_context(
        raw_path,
        &ParseContext {
            source_rel_path: source_path.to_string(),
            notes_root_abs: String::new(),
        },
    )
}

pub fn resolve_markdown_local_link_with_context(raw_path: &str, ctx: &ParseContext) -> String {
    let raw = raw_path.trim().trim_matches(['<', '>']);
    // Split URI suffixes before decoding: encoded '#' and '?' are filename bytes.
    let split = raw
        .char_indices()
        .find_map(|(i, c)| {
            if !matches!(c, '#' | '?') {
                return None;
            }
            let backslashes = raw.as_bytes()[..i]
                .iter()
                .rev()
                .take_while(|&&b| b == b'\\')
                .count();
            (backslashes % 2 == 0).then_some(i)
        })
        .unwrap_or(raw.len());
    let Ok(clean) = decode_markdown_path(&raw[..split]) else {
        return String::new();
    };
    if is_external_link_target(&clean) {
        return String::new();
    }
    resolve_local_path(&clean, ctx)
}

pub(crate) fn decode_markdown_path(raw: &str) -> std::io::Result<String> {
    let invalid = |reason| std::io::Error::new(std::io::ErrorKind::InvalidData, reason);
    // CommonMark backslash escapes are removed before interpreting the URI.
    let mut unescaped = Vec::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && bytes.get(i + 1).is_some_and(u8::is_ascii_punctuation) {
            unescaped.push(bytes[i + 1]);
            i += 2;
        } else {
            unescaped.push(bytes[i]);
            i += 1;
        }
    }
    // Decode exactly once: bytes produced by %25 are not fresh escapes.
    let bytes = unescaped.as_slice();
    let mut result = Vec::with_capacity(bytes.len());
    i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let Some(pair) = bytes.get(i + 1..i + 3) else {
                return Err(invalid("incomplete percent escape"));
            };
            let hex = |b: u8| (b as char).to_digit(16).map(|n| n as u8);
            let (Some(a), Some(b)) = (hex(pair[0]), hex(pair[1])) else {
                return Err(invalid("invalid percent escape"));
            };
            result.push(a * 16 + b);
            i += 3;
        } else {
            result.push(bytes[i]);
            i += 1;
        }
    }
    if result.iter().any(|b| *b == 0 || *b == b'\n' || *b == b'\r') {
        return Err(invalid("unsupported control byte in destination"));
    }
    String::from_utf8(result).map_err(|_| invalid("non-UTF-8 percent destination"))
}

fn resolve_local_path(clean: &str, ctx: &ParseContext) -> String {
    if clean.is_empty() {
        return String::new();
    }
    let clean = expand_home_path(clean);

    if Path::new(&clean).is_absolute() {
        if !ctx.notes_root_abs.is_empty() {
            return rel_if_under_root(&clean, &ctx.notes_root_abs).unwrap_or_default();
        }
        return clean_path(&clean);
    }

    let source_dir = source_dir(&ctx.source_rel_path);
    clean_path(&join_slash(&source_dir, &clean))
}

pub fn normalize_wiki_link_target(raw: &str) -> String {
    let mut target = raw.trim();
    if let Some((before, _)) = target.split_once('|') {
        target = before;
    }
    if let Some((before, _)) = target.split_once('#') {
        target = before;
    }
    target.trim().to_string()
}

pub fn is_external_link_target(target: &str) -> bool {
    let target = target.trim().trim_matches(['<', '>']);
    target.starts_with("//")
        || target.split_once(':').is_some_and(|(prefix, _)| {
            !prefix.is_empty()
                && prefix.as_bytes()[0].is_ascii_alphabetic()
                && prefix
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
        })
}

fn capture_first(captures: &regex::Captures<'_>, indexes: &[usize]) -> String {
    indexes
        .iter()
        .find_map(|idx| {
            captures
                .get(*idx)
                .map(|m| m.as_str())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_default()
        .to_string()
}

fn expand_home_path(path: &str) -> String {
    if path == "~" {
        return home_dir().unwrap_or_else(|| path.to_string());
    }
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = home_dir() {
            return join_slash(&home, rest);
        }
    }
    path.to_string()
}

fn home_dir() -> Option<String> {
    env::var("HOME").ok().filter(|home| !home.trim().is_empty())
}

fn rel_if_under_root(abs_target: &str, notes_root: &str) -> Option<String> {
    let root = clean_path(&expand_home_path(notes_root));
    let target = clean_path(&expand_home_path(abs_target));

    if target == root {
        return Some(".".to_string());
    }
    let prefix = format!("{root}/");
    target.strip_prefix(&prefix).map(|rel| clean_path(rel))
}

fn source_dir(path: &str) -> String {
    let path = path.replace('\\', "/");
    match path.rsplit_once('/') {
        Some((dir, _)) => dir.to_string(),
        None => String::new(),
    }
}

fn join_slash(base: &str, child: &str) -> String {
    if base.is_empty() {
        child.to_string()
    } else if child.is_empty() {
        base.to_string()
    } else {
        format!(
            "{}/{}",
            base.trim_end_matches('/'),
            child.trim_start_matches('/')
        )
    }
}

fn split_once_any(value: &str, chars: impl IntoIterator<Item = char>) -> &str {
    let idx = chars
        .into_iter()
        .filter_map(|ch| value.find(ch))
        .min()
        .unwrap_or(value.len());
    &value[..idx]
}

fn clean_path(path: &str) -> String {
    let path = path.replace('\\', "/");
    let absolute = path.starts_with('/');
    let mut stack: Vec<&str> = Vec::new();

    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if let Some(last) = stack.last() {
                    if *last != ".." {
                        stack.pop();
                        continue;
                    }
                }
                if !absolute {
                    stack.push("..");
                }
            }
            _ => stack.push(part),
        }
    }

    let joined = stack.join("/");
    if absolute {
        if joined.is_empty() {
            "/".to_string()
        } else {
            format!("/{joined}")
        }
    } else if joined.is_empty() {
        ".".to_string()
    } else {
        joined
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_wiki_links() {
        let parsed = parse_links(
            r#"
# Hub

- [[benefits]]
- [[ez-pass|EZ Pass]]
- [[medical#Insurance]]
"#,
            "introspection/remember/hub.md",
        );

        assert_eq!(parsed.len(), 3, "{parsed:#?}");
        assert_eq!(parsed[0].target, "benefits");
        assert_eq!(parsed[0].label, "benefits");
        assert_eq!(parsed[0].link_type, LinkType::Internal);
        assert_eq!(parsed[1].target, "ez-pass");
        assert_eq!(parsed[1].label, "EZ Pass");
        assert_eq!(parsed[2].target, "medical");
    }

    #[test]
    fn extracts_standard_markdown_links() {
        let parsed = parse_links(
            r#"
[Local](child.md)
[Relative](../other/hub.md#section)
[Absolute](/Users/me/notes/absolute.md)
[External](https://example.com)
![Image](diagram.png)
"#,
            "areas/current/hub.md",
        );

        assert_eq!(parsed.len(), 4, "{parsed:#?}");
        assert_eq!(parsed[0].link_type, LinkType::Internal);
        assert_eq!(parsed[0].resolved_path, "areas/current/child.md");
        assert_eq!(parsed[1].resolved_path, "areas/other/hub.md");
        assert_eq!(parsed[2].resolved_path, "/Users/me/notes/absolute.md");
        assert_eq!(parsed[3].link_type, LinkType::External);
        assert_eq!(parsed[3].target, "https://example.com");
    }

    #[test]
    fn root_aware_absolute_links() {
        let home = env::var("HOME").unwrap_or_else(|_| "/Users/me".to_string());
        let notes_root = format!("{home}/notes");
        let abs_under_root = format!("{notes_root}/autodactyl/topic.md");
        let abs_outside_root = format!("{home}/elsewhere/topic.md");

        let content = format!(
            r#"
[UnderRoot]({abs_under_root}#part)
[TildeUnderRoot](~/notes/autodactyl/tilde.md?x=1)
[OutsideRoot]({abs_outside_root})
[Relative](../other.md)
"#
        );
        let parsed = parse_links_with_context(
            &content,
            &ParseContext {
                source_rel_path: "areas/current/hub.md".to_string(),
                notes_root_abs: notes_root,
            },
        );

        assert_eq!(parsed.len(), 4, "{parsed:#?}");
        assert_eq!(parsed[0].resolved_path, "autodactyl/topic.md");
        assert_eq!(parsed[1].resolved_path, "autodactyl/tilde.md");
        assert_eq!(parsed[2].resolved_path, "");
        assert_eq!(parsed[3].resolved_path, "areas/other.md");
    }

    #[test]
    fn resolves_custom_internal_links() {
        assert_eq!(resolve_internal_link("$foo/bar.md#part"), "foo/bar");
        assert_eq!(resolve_internal_link("foo/../bar.md?x=1"), "bar");
    }

    #[test]
    fn markdown_decodes_once_without_changing_wiki_or_custom_paths() {
        let links = parse_links(
            "[space](ticket%20one.md) [unicode](%E9%9B%AA.md) [reserved](a%23b%3Fc.md?q=1#part) [literal](ticket%2520one.md) [[ticket%20one.md]] {:ticket%20one.md:}[custom]",
            "project/hub.md",
        );
        assert_eq!(
            links
                .iter()
                .map(|l| l.resolved_path.as_str())
                .collect::<Vec<_>>(),
            [
                "ticket%20one",
                "project/ticket%20one.md",
                "project/ticket one.md",
                "project/雪.md",
                "project/a#b?c.md",
                "project/ticket%20one.md"
            ]
        );
    }

    #[test]
    fn markdown_unescapes_before_exactly_one_percent_decode() {
        for (raw, expected) in [
            (r"a\%20b.png", "a b.png"),
            (r"a\%2520b.png", "a%20b.png"),
            ("a%2520b.png", "a%20b.png"),
            ("a%5C%2520b.png", r"a\%20b.png"),
        ] {
            assert_eq!(decode_markdown_path(raw).unwrap(), expected, "{raw}");
        }
        let parsed = parse_links(
            r"[Space](a\%20b.png) [Literal](a\%2520b.png)",
            "project/hub.md",
        );
        assert_eq!(parsed[0].resolved_path, "project/a b.png");
        assert_eq!(parsed[1].resolved_path, "project/a%20b.png");
    }

    #[test]
    fn decoded_markdown_paths_keep_external_and_root_boundaries() {
        let ctx = ParseContext {
            source_rel_path: "project/hub.md".into(),
            notes_root_abs: "/vault".into(),
        };
        for target in [
            "%2Foutside/a.md",
            "%2Fvault/%2E%2E/outside.md",
            "%2F%2Fhost/a.md",
            "https%3A%2F%2Fhost/a.md",
            "bad%zz.md",
            "bad%FF.md",
            "bad%00.md",
        ] {
            assert_eq!(
                resolve_markdown_local_link_with_context(target, &ctx),
                "",
                "{target}"
            );
        }
        assert_eq!(
            resolve_markdown_local_link_with_context("%2Fvault/ticket%20one.md", &ctx),
            "ticket one.md"
        );
        for target in ["git+ssh://host/a.md", "data:text/plain,a", "//host/a.md"] {
            assert_eq!(
                parse_links(&format!("[x]({target})"), "hub.md")[0].link_type,
                LinkType::External
            );
        }
    }
}
