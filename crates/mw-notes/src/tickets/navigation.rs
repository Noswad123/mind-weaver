use std::{collections::BTreeSet, io::Result};

use super::metadata::invalid;

const OPEN: &str = "<!-- mw-ticket-archive-navigation:v1 -->";
const CLOSE: &str = "<!-- /mw-ticket-archive-navigation:v1 -->";

pub(super) fn link(from: &str, to: &str, label: &str) -> String {
    let mut base: Vec<_> = from.split('/').collect();
    base.pop();
    let target: Vec<_> = to.split('/').collect();
    let common = base.iter().zip(&target).take_while(|(a, b)| a == b).count();
    let mut parts = vec![".."; base.len() - common];
    parts.extend_from_slice(&target[common..]);
    let path = parts.join("/");
    let mut encoded = String::new();
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            encoded.push(char::from(b));
        } else {
            encoded.push_str(&format!("%{b:02X}"));
        }
    }
    let mut escaped = String::new();
    for ch in label.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '\\' | '[' | ']' | '*' | '_' | '`' => {
                escaped.push('\\');
                escaped.push(ch);
            }
            _ => escaped.push(ch),
        }
    }
    format!("- [{escaped}]({encoded})")
}

pub(super) fn update(content: &str, additions: &BTreeSet<String>) -> Result<String> {
    let markers_live = |text: &str, start: usize, end: usize| {
        super::links::navigation_context_is_live(text, start, start + OPEN.len())
            && super::links::navigation_context_is_live(text, end, end + CLOSE.len())
    };
    let opens: Vec<_> = content.match_indices(OPEN).collect();
    let closes: Vec<_> = content.match_indices(CLOSE).collect();
    let marker_mentions = content.matches("mw-ticket-archive-navigation:").count();
    if opens.is_empty() && closes.is_empty() && marker_mentions == 0 {
        let newline = if content.contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        let mut output = content.to_owned();
        if !output.is_empty() && !output.ends_with('\n') {
            output.push_str(newline);
        }
        if !output.is_empty() && !output.ends_with(&format!("{newline}{newline}")) {
            output.push_str(newline);
        }
        let start = output.len();
        output.push_str(OPEN);
        output.push_str(newline);
        for entry in additions {
            output.push_str(entry);
            output.push_str(newline);
        }
        let end = output.len();
        output.push_str(CLOSE);
        output.push_str(newline);
        if !markers_live(&output, start, end) {
            return Err(invalid(
                "cannot append live archive navigation after unterminated Markdown context",
            ));
        }
        return Ok(output);
    }
    if opens.len() != 1 || closes.len() != 1 || marker_mentions != 2 || opens[0].0 >= closes[0].0 {
        return Err(invalid(
            "malformed or duplicate ticket archive navigation markers",
        ));
    }
    let start = opens[0].0;
    let end = closes[0].0;
    if !markers_live(content, start, end) {
        return Err(invalid(
            "archive navigation markers must be standalone live Markdown comments, not code or nested comments",
        ));
    }
    if (start > 0 && !content[..start].ends_with('\n'))
        || !content[..end].ends_with('\n')
        || !content[end + CLOSE.len()..].starts_with(['\r', '\n'])
            && end + CLOSE.len() != content.len()
    {
        return Err(invalid("navigation markers must occupy their own lines"));
    }
    let body = &content[start + OPEN.len()..end];
    if !body.starts_with('\n') && !body.starts_with("\r\n") {
        return Err(invalid(
            "navigation opening marker must occupy its own line",
        ));
    }
    let mut entries = BTreeSet::new();
    for line in body.lines() {
        if line.is_empty() {
            continue;
        }
        // Only this deliberately narrow bullet-link grammar belongs to the engine.
        let Some((label, destination)) = line.strip_prefix("- [").and_then(|s| s.rsplit_once("]("))
        else {
            return Err(invalid("unrecognizable owned navigation entry"));
        };
        let Some(destination) = destination.strip_suffix(')') else {
            return Err(invalid("invalid navigation destination"));
        };
        if label.is_empty()
            || destination.is_empty()
            || destination
                .chars()
                .any(|c| c.is_whitespace() || "()<>\\".contains(c))
        {
            return Err(invalid("unrecognizable owned navigation link"));
        }
        let mut escaped = false;
        for ch in label.chars() {
            if escaped {
                if !"\\[]*_`".contains(ch) {
                    return Err(invalid("unrecognizable navigation label escape"));
                }
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if "[]<>*_`".contains(ch) || ch.is_control() {
                return Err(invalid("unrecognizable owned navigation label"));
            }
        }
        if escaped {
            return Err(invalid("unterminated navigation label escape"));
        }
        entries.insert(line.to_owned());
    }
    let missing: Vec<_> = additions.difference(&entries).collect();
    if missing.is_empty() {
        return Ok(content.to_owned());
    }
    let newline = if body.starts_with("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut output = content[..end].to_owned();
    for entry in missing {
        output.push_str(entry);
        output.push_str(newline);
    }
    output.push_str(&content[end..]);
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_authored_bytes_and_prior_entries() {
        let first = BTreeSet::from([link("p/hub.md", "a/y2026/hub.md", "Year 2026")]);
        let original = "---\r\nid: Project\r\n---\r\n# Authored";
        let once = update(original, &first).unwrap();
        assert!(once.starts_with(original));
        assert_eq!(update(&once, &first).unwrap(), once);
        let second = BTreeSet::from([link("p/hub.md", "a/y2027/hub.md", "Year 2027")]);
        let twice = update(&once, &second).unwrap();
        assert!(twice.contains(first.first().unwrap()));
        assert!(twice.contains(second.first().unwrap()));
        assert!(!twice.replace("\r\n", "").contains('\n'));
    }

    #[test]
    fn rejects_unknown_owned_content_and_markers() {
        assert!(
            update(
                &format!("{OPEN}\nAuthored prose\n{CLOSE}"),
                &BTreeSet::new()
            )
            .is_err()
        );
        assert!(update(OPEN, &BTreeSet::new()).is_err());
        assert!(update(&format!("{OPEN}\n- [a](x){CLOSE}"), &BTreeSet::new()).is_err());
        assert!(update("<!-- mw-ticket-archive-navigation:v2 -->", &BTreeSet::new()).is_err());
        assert!(
            update(
                &format!("{OPEN}\n- [a](x) [b](y)\n{CLOSE}"),
                &BTreeSet::new()
            )
            .is_err()
        );
    }

    #[test]
    fn generated_labels_cannot_inject_markdown_and_paths_are_encoded() {
        let entry = link(
            "project/hub.md",
            "archive/a (b)#%.md",
            "X](evil) <script> *bold* `code`",
        );
        assert!(entry.contains("a%20%28b%29%23%25.md"));
        assert!(!entry.contains("<script>"));
        assert!(entry.contains("X\\](evil)"));
        let entries = BTreeSet::from([entry]);
        let once = update("# Hub", &entries).unwrap();
        assert_eq!(update(&once, &entries).unwrap(), once);
    }

    #[test]
    fn generated_paths_resolve_through_the_note_parser() {
        for target in [
            "archive/ticket one.md",
            "archive/雪.md",
            "archive/a#b?c%.md",
            "archive/ticket%20one.md",
        ] {
            let entry = link("project/hub.md", target, "Ticket");
            let content = update("# Hub", &BTreeSet::from([entry])).unwrap();
            let parsed = crate::parse_note(&content, "project/hub.md");
            assert_eq!(parsed.links.len(), 1, "{content}");
            assert_eq!(parsed.links[0].resolved_path, target);
        }
    }

    #[test]
    fn example_markers_never_authorize_writes_into_code_or_larger_comments() {
        let block = format!("{OPEN}\n- [Year 2025](y2025/hub.md)\n{CLOSE}");
        let additions = BTreeSet::from([link("hub.md", "y2026/hub.md", "Year 2026")]);
        for content in [
            format!("```markdown\n{block}\n```\n"),
            format!("~~~markdown\n{block}\n~~~\n"),
            format!("`{block}`\n"),
            format!("<!-- example\n{block}\n-->\n"),
            format!("    {OPEN}\n    - [Year 2025](y2025/hub.md)\n    {CLOSE}\n"),
        ] {
            assert!(update(&content, &additions).is_err(), "{content}");
            assert!(update(&content, &BTreeSet::new()).is_err(), "{content}");
        }
    }

    #[test]
    fn appended_navigation_must_be_live_in_final_markdown() {
        let additions = BTreeSet::from([link("hub.md", "y2026/hub.md", "Year 2026")]);
        for content in [
            "# Hub\n\n```markdown\nexample",
            "# Hub\n\n~~~\nexample",
            "# Hub\n\n<!-- unterminated comment",
        ] {
            assert!(update(content, &additions).is_err(), "{content}");
        }
        let authored = "# Hub\n\n[Manual](project.md)\n\n```markdown\nexample\n```";
        let output = update(authored, &additions).unwrap();
        assert!(output.starts_with(authored));
        assert_eq!(update(&output, &additions).unwrap(), output);
    }
}
