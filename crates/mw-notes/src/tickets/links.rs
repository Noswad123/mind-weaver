//! Pure, destination-span-only editing in the original snapshot namespace.

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    ops::Range,
};

use pulldown_cmark::{Event, LinkType, Parser, Tag};

#[derive(Clone, Default)]
pub(crate) struct Namespace {
    pub note_ids: BTreeMap<String, Vec<String>>,
    pub note_paths: BTreeSet<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Markdown,
    Angle,
    Wiki,
    Root,
}

struct Editor<'a> {
    before: &'a str,
    after: &'a str,
    moves: &'a BTreeMap<String, String>,
    original: &'a Namespace,
    planned: &'a Namespace,
}

/// All paths and IDs are supplied by the caller; this helper never consults the
/// filesystem, environment, graph cache, or metadata parser.
pub(crate) fn rewrite(
    content: &str,
    source_before: &str,
    source_after: &str,
    moves: &BTreeMap<String, String>,
    before: &Namespace,
    after: &Namespace,
) -> io::Result<String> {
    let editor = Editor {
        before: source_before,
        after: source_after,
        moves,
        original: before,
        planned: after,
    };
    let bytes = content.as_bytes();
    let mut scopes = markdown_scopes(content);
    let mut edits = Vec::new();
    let mut definitions = BTreeMap::<String, Vec<Destination>>::new();
    for definition in reference_destinations(content, &scopes.hidden)? {
        definitions
            .entry(definition.0)
            .or_default()
            .push(definition.1);
    }
    for spans in definitions.values() {
        for span in spans {
            let replacement = markdown_target(&editor, content, span)?;
            if let Some(replacement) = replacement {
                if spans.len() > 1 {
                    return Err(located(
                        content,
                        span.path.start,
                        "duplicate affected reference definition",
                    ));
                }
                edits.push((span.path.start, span.path.end, replacement));
            }
            scopes.hidden[span.scope.clone()].fill(true);
        }
    }
    // Each nested image/link event has its own range. Never skip the children
    // just because an outer link's destination is external or unchanged.
    for span in &scopes.links {
        if let Some(replacement) = markdown_target(&editor, content, span)? {
            edits.push((span.path.start, span.path.end, replacement));
        }
    }
    for span in &scopes.links {
        scopes.hidden[span.scope.clone()].fill(true);
    }
    for span in &scopes.html {
        inspect_html_destinations(&editor, content, span.clone())?;
    }
    let hidden = scopes.hidden;
    let brackets = brackets(bytes, &hidden);
    let custom_ends: BTreeSet<_> = bytes
        .windows(2)
        .enumerate()
        .filter_map(|(i, pair)| (pair == b":}").then_some(i))
        .collect();
    let mut i = 0;
    while i < bytes.len() {
        if hidden[i] || escaped(bytes, i) {
            i += 1;
            continue;
        }
        // Root links can precede their label. Do not interpret standalone prose.
        if bytes[i..].starts_with(b"{:")
            && let Some(&end) = custom_ends.range(i + 2..).next()
        {
            let label = end + 2;
            if bytes.get(label) == Some(&b'[') {
                if let Some(&close) = brackets.get(&label) {
                    edit_span(&editor, content, i + 2, end, Kind::Root, &mut edits)?;
                    i = close + 1;
                    continue;
                }
                refuse_if_sensitive(&editor, content, i + 2, end, Kind::Root)?;
            }
        }
        if bytes[i] != b'[' {
            i += 1;
            continue;
        }
        if bytes[i..].starts_with(b"[[") {
            let mut end = i + 2;
            while end < bytes.len() {
                if hidden[end] || bytes[end] == b'\n' {
                    break;
                }
                if bytes[end..].starts_with(b"]]") && !escaped(bytes, end) {
                    break;
                }
                end += 1;
            }
            let mut target_end = i + 2;
            while target_end < end {
                if matches!(bytes[target_end], b'|' | b'#' | b'?') && !escaped(bytes, target_end) {
                    break;
                }
                target_end += 1;
            }
            if bytes.get(end..end.saturating_add(2)) != Some(b"]]") {
                refuse_if_sensitive(&editor, content, i + 2, target_end, Kind::Wiki)?;
                i = end.max(i + 2);
                continue;
            }
            let start = i + 2;
            let raw = &content[start..target_end];
            let trimmed = raw.trim();
            let left = raw.len() - raw.trim_start().len();
            edit_span(
                &editor,
                content,
                start + left,
                start + left + trimmed.len(),
                Kind::Wiki,
                &mut edits,
            )?;
            i = end + 2;
            continue;
        }
        let Some(&close) = brackets.get(&i) else {
            i += 1;
            continue;
        };
        if bytes.get(close + 1..close + 3) == Some(b"{:") {
            if let Some(&end) = custom_ends.range(close + 3..).next() {
                edit_span(&editor, content, close + 3, end, Kind::Root, &mut edits)?;
                i = end + 2;
                continue;
            }
            let start = close + 3;
            let end = content[start..]
                .find('\n')
                .map_or(bytes.len(), |n| start + n);
            refuse_if_sensitive(&editor, content, start, end, Kind::Root)?;
        }
        let definition = bytes.get(close + 1) == Some(&b':')
            && content[..i]
                .rsplit_once('\n')
                .map_or(&content[..i], |(_, line)| line)
                .trim_matches([' ', '\t', '\u{feff}'])
                .is_empty();
        let inline = bytes.get(close + 1) == Some(&b'(');
        if !definition && !inline {
            // A label may itself contain an image; continue inside it.
            i += 1;
            continue;
        }
        let mut start = close + 2;
        while start < bytes.len() && bytes[start].is_ascii_whitespace() && !hidden[start] {
            start += 1;
        }
        if start == bytes.len() || hidden[start] {
            i = close + 1;
            continue;
        }
        let (dest_start, dest_end, next, kind, _) = destination(bytes, start, inline, &hidden);
        // Parser-recognized Markdown was handled above. Anything resembling a
        // link here is unsupported syntax, not permission to repair plain text.
        refuse_if_sensitive(&editor, content, dest_start, dest_end, kind)?;
        i = next.max(close + 2);
    }
    edits.sort_by_key(|edit| edit.0);
    let mut result = String::with_capacity(content.len());
    let mut cursor = 0;
    for (start, end, replacement) in edits {
        if start < cursor {
            return Err(located(content, start, "overlapping destination spans"));
        }
        result.push_str(&content[cursor..start]);
        result.push_str(&replacement);
        cursor = end;
    }
    result.push_str(&content[cursor..]);
    Ok(result)
}

fn invalid(reason: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason.into())
}

fn located(content: &str, offset: usize, reason: impl std::fmt::Display) -> io::Error {
    let prefix = &content[..offset];
    let line = prefix.bytes().filter(|&b| b == b'\n').count() + 1;
    let column = prefix
        .rsplit('\n')
        .next()
        .unwrap_or_default()
        .chars()
        .count()
        + 1;
    invalid(format!("link at {line}:{column}: {reason}"))
}

fn edit_span(
    editor: &Editor<'_>,
    content: &str,
    start: usize,
    end: usize,
    kind: Kind,
    edits: &mut Vec<(usize, usize, String)>,
) -> io::Result<()> {
    if let Some(replacement) = editor
        .target(&content[start..end], kind, false)
        .map_err(|e| located(content, start, e))?
    {
        edits.push((start, end, replacement));
    }
    Ok(())
}

fn refuse_if_sensitive(
    editor: &Editor<'_>,
    content: &str,
    start: usize,
    end: usize,
    kind: Kind,
) -> io::Result<()> {
    let raw = &content[start..end];
    // An unterminated angle/wiki destination can include the closing Markdown
    // delimiter or trailing prose. Check recognizable prefixes, not just the
    // whole malformed token, without using incidental whole-pane text.
    let ends = std::iter::once(raw.len()).chain(raw.char_indices().filter_map(|(i, c)| {
        (!escaped(raw.as_bytes(), i)
            && (c.is_whitespace() || matches!(c, ')' | ']' | '>' | '"' | '\'')))
        .then_some(i)
    }));
    for end in ends {
        if editor
            .target(&raw[..end], kind, false)
            .map_err(|e| located(content, start, e))?
            .is_some()
        {
            return Err(located(
                content,
                start,
                "unsupported or malformed affected link syntax",
            ));
        }
    }
    Ok(())
}

fn directory(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

fn normalize(base: &str, path: &str) -> Option<String> {
    let absolute = path.starts_with('/');
    let mut parts: Vec<&str> = if absolute {
        Vec::new()
    } else {
        base.split('/').filter(|p| !p.is_empty()).collect()
    };
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() && !absolute {
                    return None;
                }
            }
            _ => parts.push(part),
        }
    }
    let normalized = parts.join("/");
    Some(if absolute {
        format!("/{normalized}")
    } else {
        normalized
    })
}

fn relative(source: &str, target: &str) -> String {
    let from: Vec<_> = directory(source)
        .split('/')
        .filter(|p| !p.is_empty())
        .collect();
    let to: Vec<_> = target.split('/').collect();
    let shared = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut result = vec![".."; from.len() - shared];
    result.extend_from_slice(&to[shared..]);
    result.join("/")
}

fn scheme(path: &str) -> bool {
    path.split_once(':').is_some_and(|(prefix, _)| {
        !prefix.is_empty()
            && prefix.as_bytes()[0].is_ascii_alphabetic()
            && prefix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    })
}

impl Editor<'_> {
    fn validate_post_path(&self, base: &str, path: &str, expected: &str) -> io::Result<()> {
        let resolved = normalize(base, path)
            .ok_or_else(|| invalid("relative destination escapes the vault"))?;
        let candidates = [
            resolved.clone(),
            format!("{resolved}.md"),
            format!("{resolved}/hub.md"),
        ];
        if self.planned.note_paths.iter().any(|p| {
            p != expected
                && candidates
                    .iter()
                    .any(|c| c.to_lowercase() == p.to_lowercase())
        }) {
            return Err(invalid(
                "ambiguous affected post-move path shadow or case-fold collision",
            ));
        }
        Ok(())
    }

    fn moved<'a>(&'a self, path: &'a str) -> &'a str {
        self.moves.get(path).map_or(path, String::as_str)
    }

    fn potential_absolute(&self, path: &str) -> bool {
        // This is only a lexical alias check, not a mapping of an absolute/home
        // prefix to the vault. Do not infer a filesystem root from the suffix.
        let normalized = normalize("", path);
        let path = normalized.as_deref().unwrap_or(path);
        self.moves.iter().any(|(old, new)| {
            [old, new].iter().any(|p| {
                let path = path.strip_suffix(".md").unwrap_or(path).to_lowercase();
                let p = p.strip_suffix(".md").unwrap_or(p).to_lowercase();
                path == p || path.ends_with(&format!("/{p}"))
            })
        })
    }

    fn target(&self, raw: &str, kind: Kind, graph_uid: bool) -> io::Result<Option<String>> {
        let url_destination = matches!(kind, Kind::Markdown | Kind::Angle);
        let split = raw
            .char_indices()
            .find(|&(i, c)| {
                matches!(c, '#' | '?') && (!url_destination || !escaped(raw.as_bytes(), i))
            })
            .map_or(raw.len(), |(i, _)| i);
        let (spelling, suffix) = raw.split_at(split);
        if spelling.is_empty() || scheme(spelling) || spelling.starts_with("//") {
            return Ok(None);
        }
        // Only Markdown URL destinations decode percent/backslash escapes.
        // The existing wiki/root consumers treat those bytes literally.
        let decoded = if url_destination {
            crate::links::decode_markdown_path(spelling)
        } else {
            Ok(spelling.to_owned())
        };
        let path = match decoded {
            Ok(path) => path,
            Err(_) if self.before == self.after && !self.potential_absolute(spelling) => {
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        if url_destination && (scheme(&path) || path.starts_with("//")) {
            return Ok(None);
        }
        let dollars = if kind == Kind::Root {
            path.len() - path.trim_start_matches('$').len()
        } else {
            0
        };
        let clean = &path[dollars..];
        if clean.starts_with('/') || clean.starts_with('~') {
            if self.potential_absolute(clean) {
                return Err(invalid(
                    "potentially affected absolute/home path requires a proven vault mapping",
                ));
            }
            return Ok(None);
        }
        let base = if kind == Kind::Root {
            ""
        } else {
            directory(self.before)
        };
        let Some(resolved) = normalize(base, clean) else {
            if self.before != self.after {
                return Err(invalid("relative destination escapes the vault"));
            }
            return Ok(None);
        };
        let explicit_md = clean.ends_with(".md");
        let candidates = [
            resolved.clone(),
            format!("{resolved}.md"),
            format!("{resolved}/hub.md"),
        ];
        let exact: Vec<_> = candidates
            .iter()
            .filter(|p| self.original.note_paths.contains(*p))
            .collect();
        let target = exact.first().map_or(resolved.as_str(), |p| p.as_str());
        let mut affected = directory(self.before) != directory(self.after) && kind != Kind::Root
            || candidates.iter().any(|p| self.moves.contains_key(p));

        // The graph tries paths, raw target UID, then resolved-path UID.
        // Wiki consumers also try bare IDs first. Refuse affected disagreements
        // rather than converting an existing UID fallback into a path link.
        if (url_destination && graph_uid)
            || (kind == Kind::Wiki && !clean.contains('/') && !explicit_md)
        {
            let post = normalize(directory(self.after), clean).unwrap_or_default();
            let uid_key = if url_destination { raw } else { clean };
            let lookup = |namespace: &'_ Namespace, fallback: &str| {
                let find = |key: &str| -> Vec<String> {
                    namespace
                        .note_ids
                        .iter()
                        .filter(|(id, _)| id.to_lowercase() == key.to_lowercase())
                        .flat_map(|(_, paths)| paths.iter().cloned())
                        .collect()
                };
                let ids = find(uid_key);
                if ids.is_empty() && url_destination {
                    find(fallback)
                } else {
                    ids
                }
            };
            let ids = lookup(self.original, &resolved);
            let post_ids = lookup(self.planned, &post);
            if url_destination && !exact.is_empty() {
                // A real path must remain a path even when its UID agrees.
                // Only genuine graph fallback references can stay unchanged.
                if affected
                    && !ids.is_empty()
                    && (ids.len() != 1 || exact.iter().any(|p| **p != ids[0]))
                {
                    return Err(invalid(
                        "ambiguous affected ID/path shadow or case-fold UID collision",
                    ));
                }
            } else if !ids.is_empty() || !post_ids.is_empty() {
                let post_candidates =
                    [post.clone(), format!("{post}.md"), format!("{post}/hub.md")];
                let shadows: Vec<_> = self
                    .original
                    .note_paths
                    .iter()
                    .filter(|p| {
                        candidates
                            .iter()
                            .any(|c| c.to_lowercase() == p.to_lowercase())
                    })
                    .collect();
                let post_shadows: Vec<_> = self
                    .planned
                    .note_paths
                    .iter()
                    .filter(|p| {
                        post_candidates
                            .iter()
                            .any(|c| c.to_lowercase() == p.to_lowercase())
                    })
                    .collect();
                let expected_ids: BTreeSet<_> = ids.iter().map(|p| self.moved(p)).collect();
                let actual_ids: BTreeSet<_> = post_ids.iter().map(|p| p.as_str()).collect();
                let expected_shadows: BTreeSet<_> = shadows.iter().map(|p| self.moved(p)).collect();
                let actual_shadows: BTreeSet<_> = post_shadows.iter().map(|p| p.as_str()).collect();
                affected |= ids.iter().any(|p| self.moves.contains_key(p))
                    || shadows.iter().any(|p| self.moves.contains_key(*p))
                    || expected_ids != actual_ids
                    || expected_shadows != actual_shadows
                    || ids.len() != post_ids.len();
                if affected
                    && (ids.len() != 1
                        || post_ids.len() != 1
                        || self.moved(&ids[0]) != post_ids[0]
                        || shadows.iter().any(|p| **p != ids[0])
                        || post_shadows.iter().any(|p| **p != post_ids[0]))
                {
                    return Err(invalid(
                        "ambiguous affected ID/path shadow or case-fold UID collision",
                    ));
                }
                return Ok(None);
            }
        }

        let folded: Vec<_> = self
            .original
            .note_paths
            .iter()
            .filter(|p| {
                candidates
                    .iter()
                    .any(|c| c.to_lowercase() == p.to_lowercase())
            })
            .collect();
        affected |= folded.iter().any(|p| self.moves.contains_key(*p));
        if affected
            && (exact.len() > 1 || folded.len() > 1 || (exact.is_empty() && !folded.is_empty()))
        {
            return Err(invalid(
                "ambiguous affected path spelling or case-fold collision",
            ));
        }
        if !affected {
            return Ok(None);
        }
        if clean.contains('\\')
            || (url_destination
                && spelling.split('&').skip(1).any(|tail| {
                    tail.split_once(';').is_some_and(|(entity, _)| {
                        !entity.is_empty()
                            && entity.len() <= 32
                            && entity
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b == b'#')
                    })
                }))
            || clean.contains('\n')
            || clean.contains('\r')
        {
            return Err(invalid("unsupported affected destination encoding"));
        }
        let moved = self.moved(target);
        if kind == Kind::Root && moved.starts_with('$') {
            return Err(invalid(
                "root-custom destination begins with syntax-reserved '$'",
            ));
        }
        let post_base = if kind == Kind::Root {
            ""
        } else {
            directory(self.after)
        };
        if let Some(post) = normalize(post_base, clean) {
            let post_target = if target == candidates[1] {
                format!("{post}.md")
            } else if target == candidates[2] {
                format!("{post}/hub.md")
            } else {
                post
            };
            if post_target == moved {
                self.validate_post_path(post_base, clean, moved)?;
                return Ok(None);
            }
        }
        let mut rendered = if kind == Kind::Root {
            moved.to_string()
        } else {
            relative(self.after, moved)
        };
        if !explicit_md
            && rendered.ends_with(".md")
            && (self.original.note_paths.contains(target) || self.moves.contains_key(target))
        {
            let strip = if target == candidates[2] && rendered.ends_with("/hub.md") {
                7
            } else {
                3
            };
            rendered.truncate(rendered.len() - strip);
        }
        if clean.starts_with("./") && !rendered.starts_with('.') {
            rendered.insert_str(0, "./");
        }
        self.validate_post_path(post_base, &rendered, moved)?;
        if dollars != 0 {
            rendered.insert_str(0, &"$".repeat(dollars));
        }
        if rendered == path {
            return Ok(None);
        }
        Ok(Some(format!(
            "{}{suffix}",
            encode(&rendered, spelling, kind)?
        )))
    }
}

fn escaped(bytes: &[u8], at: usize) -> bool {
    // Backslashes are not delimiters at any call site. This also keeps long
    // runs of literal backslashes linear rather than rescanning every prefix.
    if bytes.get(at) == Some(&b'\\') {
        return false;
    }
    let mut start = at;
    while start > 0 && bytes[start - 1] == b'\\' {
        start -= 1;
    }
    (at - start) % 2 == 1
}

fn html_destinations(bytes: &[u8], mut i: usize, end: usize) -> Vec<(usize, usize)> {
    let mut result = Vec::new();
    // Skip the tag name; then parse attributes so examples in other quoted
    // attributes cannot be mistaken for href/src attributes.
    while i < end && !bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    while i < end {
        while i < end && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let name = i;
        while i < end && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' {
            i += 1;
        }
        let relevant = bytes[name..i].eq_ignore_ascii_case(b"href")
            || bytes[name..i].eq_ignore_ascii_case(b"src");
        while i < end && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if bytes.get(i) != Some(&b'=') {
            continue;
        }
        i += 1;
        while i < end && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let quote = bytes.get(i).copied().filter(|b| matches!(b, b'\'' | b'"'));
        i += usize::from(quote.is_some());
        let start = i;
        while i < end && quote.map_or(!bytes[i].is_ascii_whitespace(), |q| bytes[i] != q) {
            i += 1;
        }
        if relevant {
            result.push((start, i));
        }
        i += usize::from(quote.is_some() && i < end);
    }
    result
}

fn encode(path: &str, original: &str, kind: Kind) -> io::Result<String> {
    if matches!(kind, Kind::Wiki | Kind::Root) {
        let reserved = match kind {
            Kind::Root => path.contains(['#', '?', '}', '\\']),
            Kind::Wiki => path.contains(['|', '#', '?', '[', ']', '<', '>', '\\']),
            _ => false,
        };
        if reserved || path.trim() != path || path.chars().any(char::is_control) {
            return Err(invalid(
                "affected destination cannot be represented in wiki/root-custom grammar",
            ));
        }
        return Ok(path.to_owned());
    }
    let mut encoded = BTreeSet::new();
    let bytes = original.as_bytes();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == b'%'
            && let (Some(a), Some(b)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            )
        {
            encoded.insert((a * 16 + b) as u8);
            i += 2;
        }
        i += 1;
    }
    let percent_unicode = encoded.iter().any(|b| !b.is_ascii());
    let mut result = String::new();
    for c in path.chars() {
        if c.is_ascii()
            && (encoded.contains(&(c as u8))
                || matches!(c, '%' | '#' | '?' | '<' | '>')
                || (kind == Kind::Markdown && c.is_whitespace()))
            || (!c.is_ascii() && percent_unicode)
        {
            for byte in c.to_string().as_bytes() {
                result.push_str(&format!("%{byte:02X}"));
            }
        } else {
            if kind == Kind::Markdown && matches!(c, '(' | ')' | '\\') {
                result.push('\\');
            }
            result.push(c);
        }
    }
    Ok(result)
}

fn brackets(bytes: &[u8], hidden: &[bool]) -> BTreeMap<usize, usize> {
    let mut stack = Vec::new();
    let mut result = BTreeMap::new();
    for i in 0..bytes.len() {
        if hidden[i] {
            continue;
        }
        if !escaped(bytes, i) {
            match bytes[i] {
                b'[' => stack.push(i),
                b']' => {
                    if let Some(start) = stack.pop() {
                        result.insert(start, i);
                    }
                }
                _ => {}
            }
        }
    }
    result
}

// Returns only the destination span, never label/title/angle delimiters.
fn destination(
    bytes: &[u8],
    start: usize,
    inline: bool,
    hidden: &[bool],
) -> (usize, usize, usize, Kind, bool) {
    let angle = bytes[start] == b'<';
    let kind = if angle { Kind::Angle } else { Kind::Markdown };
    let begin = start + usize::from(angle);
    let mut end = begin;
    let mut depth = 0usize;
    while end < bytes.len() && !hidden[end] {
        let b = bytes[end];
        if !escaped(bytes, end) {
            if angle && b == b'>' {
                break;
            }
            if !angle {
                if b.is_ascii_whitespace() || (b == b')' && depth == 0) {
                    break;
                }
                if b == b'(' {
                    depth += 1;
                }
                if b == b')' {
                    depth = depth.saturating_sub(1);
                }
            }
            if matches!(b, b'\n' | b'\r') {
                break;
            }
        }
        end += 1;
    }
    let mut next = end;
    if angle {
        if bytes.get(next) != Some(&b'>') {
            return (begin, end, next, kind, false);
        }
        next += 1;
    }
    let mut tail_from = next;
    let had_space = bytes.get(next).is_some_and(u8::is_ascii_whitespace);
    while next < bytes.len() && bytes[next].is_ascii_whitespace() && !hidden[next] {
        next += 1;
    }
    if had_space && matches!(bytes.get(next), Some(b'\'' | b'"' | b'(')) {
        let delimiter = if bytes[next] == b'(' {
            b')'
        } else {
            bytes[next]
        };
        next += 1;
        while next < bytes.len()
            && !hidden[next]
            && !(bytes[next] == delimiter && !escaped(bytes, next))
        {
            next += 1;
        }
        if bytes.get(next) != Some(&delimiter) {
            return (begin, end, next, kind, false);
        }
        next += 1;
        tail_from = next;
        while next < bytes.len() && bytes[next].is_ascii_whitespace() && !hidden[next] {
            next += 1;
        }
    }
    let valid = depth == 0
        && if inline {
            bytes.get(next) == Some(&b')')
        } else {
            next == bytes.len() || bytes[tail_from..next].contains(&b'\n')
        };
    (
        begin,
        end,
        if inline && valid {
            next + 1
        } else {
            end + usize::from(angle)
        },
        kind,
        valid,
    )
}

struct Destination {
    path: Range<usize>,
    scope: Range<usize>,
    semantic: String,
    kind: Kind,
    graph_uid: bool,
}

struct Scopes {
    hidden: Vec<bool>,
    links: Vec<Destination>,
    html: Vec<Range<usize>>,
    comments: Vec<Range<usize>>,
}

fn blank(bytes: &mut [u8]) {
    for byte in bytes {
        if !matches!(*byte, b'\n' | b'\r') {
            *byte = b' ';
        }
    }
}

fn bom_len(content: &str) -> usize {
    if content.starts_with('\u{feff}') {
        3
    } else {
        0
    }
}

fn parser_scopes(content: &str, parse_text: String, mut hidden: Vec<bool>) -> Scopes {
    let bom = bom_len(content);
    let mut links = Vec::new();
    let mut html = Vec::new();
    let empty = vec![false; content.len()];
    let brackets = brackets(content.as_bytes(), &empty);
    for (event, span) in Parser::new(&parse_text[bom..]).into_offset_iter() {
        let span = span.start + bom..span.end + bom;
        let graph_uid = matches!(&event, Event::Start(Tag::Link { .. }));
        match event {
            Event::Start(Tag::CodeBlock(_)) | Event::Code(_) => hidden[span].fill(true),
            Event::Start(Tag::HtmlBlock) | Event::InlineHtml(_) => {
                hidden[span.clone()].fill(true);
                html.push(span);
            }
            Event::Start(Tag::Link {
                link_type,
                dest_url,
                ..
            })
            | Event::Start(Tag::Image {
                link_type,
                dest_url,
                ..
            }) => {
                if link_type == LinkType::Inline {
                    let open =
                        span.start + usize::from(content.as_bytes().get(span.start) == Some(&b'!'));
                    if let Some(&close) = brackets.get(&open) {
                        let mut start = close + 2;
                        while start < span.end && content.as_bytes()[start].is_ascii_whitespace() {
                            start += 1;
                        }
                        if start < span.end {
                            let (start, end, _, kind, _) =
                                destination(&content.as_bytes()[..span.end], start, true, &empty);
                            links.push(Destination {
                                path: start..end,
                                scope: span,
                                semantic: dest_url.to_string(),
                                kind,
                                graph_uid,
                            });
                            continue;
                        }
                    }
                }
                if link_type == LinkType::Inline {
                    links.push(Destination {
                        path: span.start..span.start,
                        scope: span,
                        semantic: dest_url.to_string(),
                        kind: Kind::Markdown,
                        graph_uid,
                    });
                    continue;
                }
                // Reference uses/autolinks contain no destination to repair.
                // Their labels must not be scanned as fresh Markdown links.
                if link_type != LinkType::Inline {
                    hidden[span].fill(true);
                }
            }
            _ => {}
        }
    }
    Scopes {
        hidden,
        links,
        html,
        comments: Vec::new(),
    }
}

fn markdown_scopes(content: &str) -> Scopes {
    let mut hidden = vec![false; content.len()];
    let bom = bom_len(content);
    hidden[..bom].fill(true);
    let mut parse_bytes = content.as_bytes().to_vec();
    // Frontmatter and legacy @code are project syntax, not CommonMark. Blank
    // these bytes only in the parser input, preserving every source offset.
    if content[bom..]
        .split('\n')
        .next()
        .is_some_and(|line| line.trim_end_matches('\r') == "---")
    {
        let mut end = bom;
        for (index, line) in content[bom..].split_inclusive('\n').enumerate() {
            end += line.len();
            if index > 0 && matches!(line.trim_end_matches(['\r', '\n']), "---" | "...") {
                break;
            }
        }
        hidden[bom..end].fill(true);
        blank(&mut parse_bytes[bom..end]);
    }
    // Replacing full UTF-8 codepoints with ASCII spaces remains valid UTF-8.
    let parse_text = String::from_utf8_lossy(&parse_bytes).into_owned();
    let initial = parser_scopes(content, parse_text, hidden.clone());
    let mut legacy = false;
    let mut offset = 0;
    for line in content.split_inclusive('\n') {
        let live_line = if offset == 0 {
            line.trim_start_matches('\u{feff}')
        } else {
            line
        };
        let text = live_line.trim();
        let first = offset + line.len() - live_line.trim_start().len();
        if !legacy
            && text.split_whitespace().next() == Some("@code")
            && !initial.hidden.get(first).copied().unwrap_or(true)
        {
            legacy = true;
        }
        if legacy {
            hidden[offset..offset + line.len()].fill(true);
            blank(&mut parse_bytes[offset..offset + line.len()]);
            if text == "@end" {
                legacy = false;
            }
        }
        offset += line.len();
    }
    let parse_text = String::from_utf8_lossy(&parse_bytes).into_owned();
    let mut scopes = parser_scopes(content, parse_text, hidden);
    scopes.html.sort_by_key(|span| span.start);
    scopes.html.dedup();
    // HTML block events may be emitted one line at a time. Lex whole comment
    // tokens across those events, and retain raw container nesting across blank
    // lines (which end a CommonMark HTML block but not the HTML container).
    let mut containers: Vec<String> = Vec::new();
    let mut cursor = 0;
    for range in &scopes.html {
        let mut i = range.start.max(cursor);
        while i < range.end {
            if content.as_bytes()[i..].starts_with(b"<!--") {
                let stop = content[i + 4..]
                    .find("-->")
                    .map_or(content.len(), |n| i + 4 + n + 3);
                if containers.is_empty() && content[i..stop].ends_with("-->") {
                    scopes.comments.push(i..stop);
                }
                scopes.hidden[i..stop].fill(true);
                i = stop;
            } else if content.as_bytes()[i] == b'<' {
                let stop = html_tag_end(content.as_bytes(), i, range.end);
                let tag = &content[i + 1..stop];
                let closing = tag.starts_with('/');
                let name: String = tag
                    .trim_start_matches('/')
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
                    .collect::<String>()
                    .to_ascii_lowercase();
                if !name.is_empty() {
                    if closing {
                        if containers.last() == Some(&name) {
                            containers.pop();
                        }
                    } else if !tag.trim_end().ends_with('/')
                        && !matches!(
                            name.as_str(),
                            "area"
                                | "base"
                                | "br"
                                | "col"
                                | "embed"
                                | "hr"
                                | "img"
                                | "input"
                                | "link"
                                | "meta"
                                | "param"
                                | "source"
                                | "track"
                                | "wbr"
                        )
                    {
                        containers.push(name);
                    }
                }
                i = (stop + 1).min(content.len());
            } else {
                i += 1;
            }
        }
        cursor = i;
    }
    scopes
}

/// The caller supplies the exact complete comment-token byte range.
pub(crate) fn navigation_context_is_live(
    content: &str,
    marker_start: usize,
    marker_end: usize,
) -> bool {
    let Some(token) = content.get(marker_start..marker_end) else {
        return false;
    };
    if !token.starts_with("<!--") || !token.ends_with("-->") {
        return false;
    }
    let start = content[..marker_start].rfind('\n').map_or(0, |i| i + 1);
    let end = content[marker_end..]
        .find('\n')
        .map_or(content.len(), |i| marker_end + i);
    if !content[start..marker_start]
        .trim_start_matches('\u{feff}')
        .trim()
        .is_empty()
        || !content[marker_end..end].trim().is_empty()
    {
        return false;
    }
    markdown_scopes(content)
        .comments
        .contains(&(marker_start..marker_end))
}

fn html_tag_end(bytes: &[u8], start: usize, limit: usize) -> usize {
    let mut end = start + 1;
    let mut quote = None;
    while end < limit {
        match (quote, bytes[end]) {
            (None, b'>') => break,
            (None, b'\'' | b'"') => quote = Some(bytes[end]),
            (Some(q), b) if q == b => quote = None,
            _ => {}
        }
        end += 1;
    }
    end
}

fn inspect_html_destinations(
    editor: &Editor<'_>,
    content: &str,
    range: Range<usize>,
) -> io::Result<()> {
    let mut i = range.start;
    while i < range.end {
        if content.as_bytes()[i..].starts_with(b"<!--") {
            i = content[i + 4..]
                .find("-->")
                .map_or(range.end, |n| i + 4 + n + 3);
        } else if content.as_bytes()[i] == b'<'
            && content
                .as_bytes()
                .get(i + 1)
                .is_some_and(u8::is_ascii_alphabetic)
        {
            let end = html_tag_end(content.as_bytes(), i, range.end);
            for (start, stop) in html_destinations(content.as_bytes(), i + 1, end) {
                refuse_if_sensitive(editor, content, start, stop, Kind::Angle)?;
            }
            i = (end + 1).min(content.len());
        } else {
            i += 1;
        }
    }
    Ok(())
}

fn reference_destinations(
    content: &str,
    hidden: &[bool],
) -> io::Result<Vec<(String, Destination)>> {
    let mut text = content.as_bytes().to_vec();
    for (i, byte) in text.iter_mut().enumerate() {
        if hidden[i] && !matches!(*byte, b'\r' | b'\n') {
            *byte = b' ';
        }
    }
    let bom = bom_len(content);
    let original_text = String::from_utf8_lossy(&text).into_owned();
    let original_parser = Parser::new(&original_text[bom..]);
    let mut result = Vec::new();
    let empty = vec![false; content.len()];
    let mut work = 0usize;
    loop {
        work += text.len();
        if work > 256 * 1024 * 1024 {
            return Err(invalid(
                "reference definition analysis exceeds 256 MiB parser-work bound",
            ));
        }
        let source = String::from_utf8_lossy(&text);
        let parser = Parser::new(&source[bom..]);
        let definitions: Vec<_> = parser
            .reference_definitions()
            .iter()
            .map(|(label, def)| {
                (
                    label.to_string(),
                    def.span.start + bom..def.span.end + bom,
                    def.dest.to_string(),
                )
            })
            .collect();
        if definitions.is_empty() {
            break;
        }
        // The parser's lookup map retains the first definition only. Blanking
        // its complete scope exposes duplicates on the next bounded pass,
        // without guessing whether indentation belongs to a list or code.
        for (label, scope, semantic) in definitions {
            let key = original_parser
                .reference_definitions()
                .get(&label)
                .map_or_else(
                    || label.to_lowercase(),
                    |def| format!("definition:{}", def.span.start),
                );
            let map = brackets(content[scope.clone()].as_bytes(), &empty[..scope.len()]);
            if let Some(&close) = map.get(&0) {
                let mut start = scope.start + close + 2;
                while start < scope.end && content.as_bytes()[start].is_ascii_whitespace() {
                    start += 1;
                }
                if start < scope.end {
                    let (start, end, _, kind, _) =
                        destination(&content.as_bytes()[..scope.end], start, false, &empty);
                    result.push((
                        key,
                        Destination {
                            path: start..end,
                            scope: scope.clone(),
                            semantic,
                            kind,
                            // The graph extractor does not consume reference
                            // definitions, which may also serve image uses.
                            graph_uid: false,
                        },
                    ));
                }
            }
            blank(&mut text[scope]);
        }
    }
    Ok(result)
}

fn markdown_target(
    editor: &Editor<'_>,
    content: &str,
    span: &Destination,
) -> io::Result<Option<String>> {
    let raw = &content[span.path.clone()];
    let probe = if span.kind == Kind::Angle {
        format!("[destination](<{raw}>)")
    } else {
        format!("[destination]({raw})")
    };
    let located_semantic = Parser::new(&probe).find_map(|event| match event {
        Event::Start(Tag::Link { dest_url, .. }) => Some(dest_url.to_string()),
        _ => None,
    });
    if located_semantic.as_deref() != Some(span.semantic.as_str()) || entity_in_path(raw) {
        if editor
            .target(&span.semantic, span.kind, span.graph_uid)
            .map_err(|e| located(content, span.path.start, e))?
            .is_some()
        {
            let reason = if entity_in_path(raw) {
                "unsupported affected entity-encoded destination"
            } else {
                "cannot prove affected Markdown destination byte span"
            };
            return Err(located(content, span.path.start, reason));
        }
        return Ok(None);
    }
    editor
        .target(raw, span.kind, span.graph_uid)
        .map_err(|e| located(content, span.path.start, e))
}

fn entity_in_path(raw: &str) -> bool {
    for (i, c) in raw.char_indices() {
        if escaped(raw.as_bytes(), i) {
            continue;
        }
        if matches!(c, '?' | '#') {
            break;
        }
        if c == '&'
            && raw[i + 1..].split_once(';').is_some_and(|(entity, _)| {
                !entity.is_empty()
                    && entity.len() <= 32
                    && entity
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'#')
            })
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    // Existing fixtures describe the original namespace; construct the fully
    // moved namespace just as the planner does. Generated hubs are added in
    // the explicit before/after namespace regression tests below.
    fn rewrite(
        content: &str,
        source_before: &str,
        source_after: &str,
        moves: &BTreeMap<String, String>,
        ids: &BTreeMap<String, Vec<String>>,
        paths: &BTreeSet<String>,
    ) -> io::Result<String> {
        let before = Namespace {
            note_ids: ids.clone(),
            note_paths: paths.clone(),
        };
        let after = planned(&before, moves);
        super::rewrite(content, source_before, source_after, moves, &before, &after)
    }

    fn planned(before: &Namespace, moves: &BTreeMap<String, String>) -> Namespace {
        let map = |path: &String| moves.get(path).unwrap_or(path).clone();
        Namespace {
            note_ids: before
                .note_ids
                .iter()
                .map(|(id, paths)| (id.clone(), paths.iter().map(map).collect()))
                .collect(),
            note_paths: before.note_paths.iter().map(map).collect(),
        }
    }

    type LinkContext = (
        BTreeMap<String, String>,
        BTreeMap<String, Vec<String>>,
        BTreeSet<String>,
    );

    fn context() -> LinkContext {
        (
            BTreeMap::from([
                ("project/one.md".into(), "archive/y2026/one.md".into()),
                ("project/two.md".into(), "archive/y2025/two.md".into()),
            ]),
            BTreeMap::from([
                ("T-1".into(), vec!["project/one.md".into()]),
                ("T-2".into(), vec!["project/two.md".into()]),
            ]),
            [
                "project/one.md",
                "project/two.md",
                "project/hub.md",
                "project/other.md",
                "README.md",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
        )
    }

    fn run(text: &str, before: &str, after: &str) -> io::Result<String> {
        let (moves, ids, paths) = context();
        rewrite(text, before, after, &moves, &ids, &paths)
    }

    #[test]
    fn incoming_preserves_everything_but_destination() {
        let input = "\u{feff}# Résumé\r\n[a **label**](project/one.md?q=%20#frag \"a title\")\r\n";
        let expected =
            "\u{feff}# Résumé\r\n[a **label**](archive/y2026/one.md?q=%20#frag \"a title\")\r\n";
        assert_eq!(run(input, "README.md", "README.md").unwrap(), expected);
    }

    #[test]
    fn outgoing_assets_and_project_context_stay_in_project() {
        assert_eq!(
            run(
                "![証拠](evidence/a.png 'caption') [project](hub.md) [other](./other#x)",
                "project/one.md",
                "archive/y2026/one.md",
            )
            .unwrap(),
            "![証拠](../../project/evidence/a.png 'caption') [project](../../project/hub.md) [other](../../project/other#x)"
        );
    }

    #[test]
    fn mutual_moves_are_resolved_in_original_namespace() {
        assert_eq!(
            run(
                "[two](two.md) [[two#h|two]] [[T-2]]",
                "project/one.md",
                "archive/y2026/one.md"
            )
            .unwrap(),
            "[two](../y2025/two.md) [[../y2025/two#h|two]] [[T-2]]"
        );
        assert_eq!(
            run("[one](one.md)", "project/two.md", "archive/y2025/two.md").unwrap(),
            "[one](../y2026/one.md)"
        );
    }

    #[test]
    fn balanced_parentheses_and_escaped_delimiters() {
        let input = r#"[x](evidence/a(b(c)).png "t )") ![y](a\(b\).png) [a\]b](other.md)"#;
        assert_eq!(
            run(input, "project/one.md", "archive/y2026/one.md").unwrap(),
            r#"[x](../../project/evidence/a\(b\(c\)\).png "t )") ![y](../../project/a\(b\).png) [a\]b](../../project/other.md)"#
        );
    }

    #[test]
    fn angle_paths_and_optional_titles() {
        let input = "[a](<evidence/a b.png> (title)) [b](two.md 'title') [c](two.md \"title\")";
        assert_eq!(
            run(input, "project/one.md", "archive/y2026/one.md").unwrap(),
            "[a](<../../project/evidence/a b.png> (title)) [b](../y2025/two.md 'title') [c](../y2025/two.md \"title\")"
        );
    }

    #[test]
    fn percent_encoding_and_suffix_bytes_are_not_reinterpreted() {
        let input = "[a](evidence/a%20b.png?q=%2f#%aa) [u](%E9%9B%AA.png)";
        assert_eq!(
            run(input, "project/one.md", "archive/y2026/one.md").unwrap(),
            "[a](../../project/evidence/a%20b.png?q=%2f#%aa) [u](../../project/%E9%9B%AA.png)"
        );
        let (mut moves, ids, mut paths) = context();
        moves.insert("project/a b.md".into(), "archive/a b.md".into());
        paths.insert("project/a b.md".into());
        assert_eq!(
            rewrite(
                "[x](project/a%20b.md)",
                "README.md",
                "README.md",
                &moves,
                &ids,
                &paths
            )
            .unwrap(),
            "[x](archive/a%20b.md)"
        );
    }

    #[test]
    fn reference_definitions_are_edited_not_uses() {
        let input = "[label][ref] ![image][ref]\r\n\r\n[ref]: <project/one.md#part>\r\n  \"keep title\"\r\n";
        assert_eq!(
            run(input, "README.md", "README.md").unwrap(),
            "[label][ref] ![image][ref]\r\n\r\n[ref]: <archive/y2026/one.md#part>\r\n  \"keep title\"\r\n"
        );
    }

    #[test]
    fn duplicate_affected_definitions_are_refused_even_if_same_target() {
        let error = run(
            "[REF]: project/one.md\n[ref]: project/one.md",
            "README.md",
            "README.md",
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("duplicate affected reference"));
        let unaffected = "[REF]: missing.md\n[ref]: other.md";
        assert_eq!(
            run(unaffected, "README.md", "README.md").unwrap(),
            unaffected
        );
    }

    #[test]
    fn wiki_path_embeds_aliases_and_extension_style() {
        let input = "![[project/one.md#section|别名]] [[project/two|two]] [[T-1#h|ID]]";
        assert_eq!(
            run(input, "README.md", "README.md").unwrap(),
            "![[archive/y2026/one.md#section|别名]] [[archive/y2025/two|two]] [[T-1#h|ID]]"
        );
    }

    #[test]
    fn root_custom_both_orders_preserve_dollars_extension_and_suffix() {
        let input = "{:$$project/one.md?q=1#x:}[One] [Two]{:$project/two#part:}";
        assert_eq!(
            run(input, "project/one.md", "archive/y2026/one.md").unwrap(),
            "{:$$archive/y2026/one.md?q=1#x:}[One] [Two]{:$archive/y2025/two#part:}"
        );
        let input = "{:$project/other:}[Other] [Hub]{:project/hub.md:}";
        assert_eq!(
            run(input, "project/one.md", "archive/y2026/one.md").unwrap(),
            input
        );
    }

    #[test]
    fn all_schemes_fragments_and_external_absolute_paths_are_opaque() {
        let input = "[a](#one) [[#self]] [q](?q=1) [h](HTTPS://x/one.md) [g](git+ssh://host/x) [m](mailto:x@y) [d](data:image/png,abc) [a](/tmp/unrelated.md) [n](//host/path)";
        assert_eq!(
            run(input, "project/one.md", "archive/y2026/one.md").unwrap(),
            input
        );
    }

    #[test]
    fn all_excluded_contexts_and_frontmatter_remain_byte_identical() {
        let input = concat!(
            "\u{feff}---\r\nid: T-1\r\nlink: '[x](two.md)'\r\n---\r\n",
            "```markdown\r\n[x](two.md)\r\n```\r\n",
            "~~~\n[[two]]\n~~~\n",
            "    [x](two.md)\n\t[[two]]\n",
            "`[x](two.md)` ``a ` [[two]]``\n",
            "<!-- [x](two.md)\n[[two]] -->\n",
            "@code sh\n[x](two.md)\n@end\n",
            "\\[x](two.md) \\[[two]] \\{:project/two:}[x]\n",
            "literal two.md and project/one.md are not links\n",
        );
        assert_eq!(
            run(input, "project/one.md", "archive/y2026/one.md").unwrap(),
            input
        );
    }

    #[test]
    fn frontmatter_id_is_never_rewritten() {
        let input = "---\nid: T-1\nparent: '[[two]]'\n---\n[[two]]";
        assert_eq!(
            run(input, "project/one.md", "archive/y2026/one.md").unwrap(),
            "---\nid: T-1\nparent: '[[two]]'\n---\n[[../y2025/two]]"
        );
    }

    #[test]
    fn unique_id_is_stable_but_pre_and_post_path_shadow_are_checked() {
        let (moves, ids, mut paths) = context();
        assert_eq!(
            rewrite("[[T-1]]", "README.md", "README.md", &moves, &ids, &paths).unwrap(),
            "[[T-1]]"
        );
        paths.insert("T-1.md".into());
        assert!(rewrite("[[T-1]]", "README.md", "README.md", &moves, &ids, &paths).is_err());
        paths.remove("T-1.md");
        paths.insert("archive/y2026/T-1.md".into());
        assert!(
            rewrite(
                "[[T-1]]",
                "project/one.md",
                "archive/y2026/one.md",
                &moves,
                &ids,
                &paths
            )
            .is_err()
        );
    }

    #[test]
    fn markdown_uid_fallback_preserves_bytes_and_checks_both_namespaces() {
        let (moves, mut ids, mut paths) = context();
        let input = "[Dependency](T-2) [Angle](<T-2>)";
        assert_eq!(
            rewrite(
                input,
                "project/one.md",
                "archive/y2026/one.md",
                &moves,
                &ids,
                &paths
            )
            .unwrap(),
            input
        );
        for shadow in [
            "project/T-2.md",
            "project/T-2/hub.md",
            "archive/y2026/T-2.md",
            "archive/y2026/t-2/hub.md",
        ] {
            paths.insert(shadow.into());
            assert!(
                rewrite(
                    input,
                    "project/one.md",
                    "archive/y2026/one.md",
                    &moves,
                    &ids,
                    &paths
                )
                .is_err(),
                "{shadow}"
            );
            paths.remove(shadow);
        }
        ids.insert("t-2".into(), vec!["project/other.md".into()]);
        assert!(
            rewrite(
                input,
                "project/one.md",
                "archive/y2026/one.md",
                &moves,
                &ids,
                &paths
            )
            .is_err()
        );
    }

    #[test]
    fn markdown_images_and_existing_paths_do_not_switch_to_uid_semantics() {
        let (moves, mut ids, mut paths) = context();
        ids.insert("result.png".into(), vec!["project/other.md".into()]);
        ids.insert("spec.md".into(), vec!["project/spec.md".into()]);
        paths.insert("project/spec.md".into());
        let input = "![Evidence](result.png) ![Angle](<result.png>) [Spec](spec.md)\n\n![Ref][e]\n\n[e]: result.png\n";
        let output = rewrite(
            input,
            "project/one.md",
            "archive/y2026/one.md",
            &moves,
            &ids,
            &paths,
        )
        .unwrap();
        assert_eq!(
            output,
            "![Evidence](../../project/result.png) ![Angle](<../../project/result.png>) [Spec](../../project/spec.md)\n\n![Ref][e]\n\n[e]: ../../project/result.png\n"
        );
        let parsed = crate::parse_note(&output, "archive/y2026/one.md");
        assert_eq!(parsed.links.len(), 1);
        assert_eq!(parsed.links[0].resolved_path, "project/spec.md");
    }

    #[test]
    fn absolute_dot_aliases_require_mapping_without_guessing_the_root() {
        for target in [
            "/vault/project/sub/../one.md",
            "%2Fvault/project/sub/../one.md",
            "/../vault/project/sub/../one.md",
            "%2F../vault/project/sub/../one.md",
            "/vault/project/./one.md",
            "~/vault/project/sub/../one.md",
        ] {
            let error = run(&format!("[x]({target})"), "README.md", "README.md").unwrap_err();
            assert!(
                error.to_string().contains("proven vault mapping"),
                "{target}: {error}"
            );
        }
        let unrelated = "[x](/outside/sub/../unrelated.md)";
        assert_eq!(run(unrelated, "README.md", "README.md").unwrap(), unrelated);
        assert_eq!(
            normalize("", "/../vault/project/sub/../one.md").as_deref(),
            Some("/vault/project/one.md")
        );
        assert_eq!(normalize("", "../vault/project/one.md"), None);
        assert_eq!(normalize("project", "../../outside.md"), None);
    }

    #[test]
    fn markdown_percent_uid_is_literal_but_its_path_is_decoded() {
        let (moves, mut ids, mut paths) = context();
        ids.insert("T%202".into(), vec!["project/two.md".into()]);
        let input = "[Dependency](T%202)";
        assert_eq!(
            rewrite(
                input,
                "project/one.md",
                "archive/y2026/one.md",
                &moves,
                &ids,
                &paths
            )
            .unwrap(),
            input
        );
        paths.insert("project/T 2.md".into());
        assert!(
            rewrite(
                input,
                "project/one.md",
                "archive/y2026/one.md",
                &moves,
                &ids,
                &paths
            )
            .is_err()
        );
        paths.remove("project/T 2.md");
        paths.insert("archive/y2026/T 2.md".into());
        assert!(
            rewrite(
                input,
                "project/one.md",
                "archive/y2026/one.md",
                &moves,
                &ids,
                &paths
            )
            .is_err()
        );
        ids.remove("T%202");
        ids.insert("T 2".into(), vec!["project/two.md".into()]);
        paths.remove("archive/y2026/T 2.md");
        // A decoded path is not permission to invent a decoded raw-target UID.
        assert_eq!(
            rewrite(
                input,
                "project/one.md",
                "archive/y2026/one.md",
                &moves,
                &ids,
                &paths
            )
            .unwrap(),
            "[Dependency](../../project/T%202)"
        );
    }

    #[test]
    fn generated_markdown_uid_and_repaired_path_shadows_fail_closed() {
        let (moves, ids, paths) = context();
        let before = Namespace {
            note_ids: ids,
            note_paths: paths,
        };
        let mut after = planned(&before, &moves);
        after.note_paths.insert("T-1/hub.md".into());
        assert!(
            super::rewrite(
                "[x](T-1)",
                "README.md",
                "README.md",
                &moves,
                &before,
                &after
            )
            .is_err()
        );
        after
            .note_paths
            .insert("archive/y2026/one.md/hub.md".into());
        assert!(
            super::rewrite(
                "[x](project/one.md)",
                "README.md",
                "README.md",
                &moves,
                &before,
                &after
            )
            .is_err()
        );
        after
            .note_ids
            .insert("t-2".into(), vec!["new/hub.md".into()]);
        assert!(
            super::rewrite(
                "[x](T-2)",
                "README.md",
                "README.md",
                &moves,
                &before,
                &after
            )
            .is_err()
        );
    }

    #[test]
    fn newly_created_path_shadow_in_unmoved_note_blocks() {
        let (mut moves, ids, paths) = context();
        moves.insert("project/two.md".into(), "T-1.md".into());
        assert!(rewrite("[[T-1]]", "README.md", "README.md", &moves, &ids, &paths).is_err());
    }

    #[test]
    fn casefold_uid_collision_blocks_only_affected_links() {
        let (moves, mut ids, paths) = context();
        ids.insert("t-1".into(), vec!["project/other.md".into()]);
        assert!(rewrite("[[T-1]]", "README.md", "README.md", &moves, &ids, &paths).is_err());
        ids.insert("OTHER".into(), vec!["a.md".into(), "b.md".into()]);
        assert_eq!(
            rewrite("[[OTHER]]", "README.md", "README.md", &moves, &ids, &paths).unwrap(),
            "[[OTHER]]"
        );
    }

    #[test]
    fn affected_path_casefold_and_extension_ambiguity_blocks() {
        let (moves, ids, mut paths) = context();
        assert!(
            rewrite(
                "[x](project/ONE.md)",
                "README.md",
                "README.md",
                &moves,
                &ids,
                &paths
            )
            .is_err()
        );
        paths.insert("project/ONE.md".into());
        assert!(
            rewrite(
                "[[project/one.md]]",
                "README.md",
                "README.md",
                &moves,
                &ids,
                &paths
            )
            .is_err()
        );
        paths.insert("project/one".into());
        assert!(
            rewrite(
                "[[project/one]]",
                "README.md",
                "README.md",
                &moves,
                &ids,
                &paths
            )
            .is_err()
        );
    }

    #[test]
    fn outgoing_traversal_blocks_but_old_unaffected_outside_link_is_opaque() {
        assert!(
            run(
                "[x](../../outside.md)",
                "project/one.md",
                "archive/y2026/one.md"
            )
            .is_err()
        );
        let input = "[x](../../outside.md)";
        assert_eq!(run(input, "README.md", "README.md").unwrap(), input);
    }

    #[test]
    fn affected_absolute_and_home_paths_require_mapping() {
        for input in [
            "[x](/vault/project/one.md)",
            "[[~/vault/project/one]]",
            "[x](/project/one.md)",
        ] {
            let error = run(input, "README.md", "README.md")
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("1:") && error.contains("proven vault mapping"),
                "{error}"
            );
        }
    }

    #[test]
    fn malformed_affected_links_fail_without_partial_result() {
        for input in [
            "[ok](project/two.md) [x](project/one.md bad)",
            "[[project/one",
            "[x](<project/one.md)",
        ] {
            assert!(run(input, "README.md", "README.md").is_err(), "{input}");
        }
        let input = "[[unrelated\n[x](missing.md bad) and [x](bad%zz)";
        assert_eq!(run(input, "README.md", "README.md").unwrap(), input);
    }

    #[test]
    fn html_links_are_refused_only_if_sensitive_and_comments_are_not_live() {
        assert!(run("<a href='project/one.md'>x</a>", "README.md", "README.md").is_err());
        assert!(
            run(
                "<img src=proof.png>",
                "project/one.md",
                "archive/y2026/one.md"
            )
            .is_err()
        );
        let input = "<a href='unrelated.md' title=\"href='project/one.md'\">x</a><!-- <a href='project/one.md'> -->";
        assert_eq!(run(input, "README.md", "README.md").unwrap(), input);
    }

    #[test]
    fn directory_hub_links_remain_directory_style() {
        assert_eq!(
            run("[p](.) [[.]]", "project/one.md", "archive/y2026/one.md").unwrap(),
            "[p](../../project) [[../../project]]"
        );
    }

    #[test]
    fn unicode_cursors_malformed_notes_and_literal_paths_do_not_panic() {
        for input in [
            "雪 [未完",
            "[雪](証拠.png",
            "[[雪",
            "[x](<雪",
            "{:雪",
            "💡 project/one.md",
            "[broken 💡 [x](project/one.md)",
        ] {
            let _ = run(input, "README.md", "README.md");
        }
        let input = "project/one.md `project/one.md` <project/one.md>";
        assert_eq!(run(input, "README.md", "README.md").unwrap(), input);
    }

    #[test]
    fn unmatched_code_ticks_do_not_hide_live_links() {
        assert_eq!(
            run("unclosed ` [x](project/one.md)", "README.md", "README.md").unwrap(),
            "unclosed ` [x](archive/y2026/one.md)"
        );
    }

    #[test]
    fn block_markers_inside_comments_and_code_do_not_leak_state() {
        for prefix in [
            "<!--\n```\n@code sh\n-->\n",
            "```sh\n<!--\n```\n",
            "`<!--`\n",
            "@code\tsh\n<!--\n@end\n",
            "> ~~~md\n> [x](project/one.md)\n> ~~~\n",
        ] {
            assert_eq!(
                run(
                    &format!("{prefix}[x](project/one.md)"),
                    "README.md",
                    "README.md"
                )
                .unwrap(),
                format!("{prefix}[x](archive/y2026/one.md)")
            );
        }
    }

    #[test]
    fn multiline_inline_code_is_opaque_but_does_not_cross_blocks() {
        let input = "`a\n[x](project/one.md)` [live](project/one.md)";
        assert_eq!(
            run(input, "README.md", "README.md").unwrap(),
            "`a\n[x](project/one.md)` [live](archive/y2026/one.md)"
        );
        let input = "unclosed `\n\n[x](project/one.md) `";
        assert_eq!(
            run(input, "README.md", "README.md").unwrap(),
            "unclosed `\n\n[x](archive/y2026/one.md) `"
        );
    }

    #[test]
    fn no_op_destinations_keep_noncanonical_spelling() {
        let (mut moves, ids, paths) = context();
        moves.insert("project/two.md".into(), "archive/y2026/two.md".into());
        assert_eq!(
            rewrite(
                "[x](./sub/../two.md)",
                "project/one.md",
                "archive/y2026/one.md",
                &moves,
                &ids,
                &paths
            )
            .unwrap(),
            "[x](./sub/../two.md)"
        );
        let input = "[x](./evidence/../proof.png)";
        assert_eq!(
            run(input, "project/one.md", "project/renamed.md").unwrap(),
            input
        );
    }

    #[test]
    fn malformed_affected_root_links_are_refused() {
        for input in ["{:project/one.md:}[missing", "[label]{:project/one.md"] {
            assert!(run(input, "README.md", "README.md").is_err(), "{input}");
        }
    }

    #[test]
    fn encoded_fragments_are_path_bytes_not_suffixes() {
        assert_eq!(
            run(
                "[x](evidence/a%23b%3Fc.png?q=%20#x)",
                "project/one.md",
                "archive/y2026/one.md"
            )
            .unwrap(),
            "[x](../../project/evidence/a%23b%3Fc.png?q=%20#x)"
        );
        assert!(
            run(
                "[x](%2E%2E/%2E%2E/outside.png)",
                "project/one.md",
                "archive/y2026/one.md"
            )
            .is_err()
        );
        assert_eq!(
            run(
                "[x](proof/a%26b.png) [y](proof/a&b.png)",
                "project/one.md",
                "archive/y2026/one.md"
            )
            .unwrap(),
            "[x](../../project/proof/a%26b.png) [y](../../project/proof/a&b.png)"
        );
    }

    #[test]
    fn graph_directory_hub_shadow_of_uid_blocks() {
        let (moves, ids, mut paths) = context();
        paths.insert("T-1/hub.md".into());
        assert!(rewrite("[[T-1]]", "README.md", "README.md", &moves, &ids, &paths).is_err());
    }

    #[test]
    fn unrelated_malformed_notes_are_not_blanket_errors() {
        for input in [
            "",
            "[",
            "[[",
            "{:",
            "[x](",
            "<!--",
            "---\nid: [[T-1]]",
            "\\",
        ] {
            assert_eq!(run(input, "README.md", "README.md").unwrap(), input);
        }
    }

    #[test]
    fn malformed_definition_tails_block_only_if_affected() {
        assert!(run("[ref]: project/one.md garbage", "README.md", "README.md").is_err());
        let input = "[ref]: missing.md garbage";
        assert_eq!(run(input, "README.md", "README.md").unwrap(), input);
    }

    #[test]
    fn multiline_html_destinations_are_not_silently_missed() {
        assert!(
            run(
                "<a\n href=\"project/one.md\" title=\"a > b\">x</a>",
                "README.md",
                "README.md"
            )
            .is_err()
        );
    }

    #[test]
    fn short_unicode_and_delimiter_combinations_never_panic() {
        let atoms = [
            "雪", "💡", "[", "]", "(", ")", "\\", "`", "\n", "{:", ":}", "<", "%", "[[", "'",
            "<!--",
        ];
        for a in atoms {
            for b in atoms {
                for c in atoms {
                    let input = format!("{a}{b}{c}");
                    let _ = run(&input, "project/one.md", "archive/y2026/one.md");
                }
            }
        }
    }

    #[test]
    fn deeply_nested_list_links_are_live_not_indented_code() {
        let input = "- [Cap](one.md)\n  - [Epic](other.md)\n    - [Spike](two.md)\n";
        assert_eq!(
            run(input, "project/one.md", "archive/y2026/one.md").unwrap(),
            "- [Cap](one.md)\n  - [Epic](../../project/other.md)\n    - [Spike](../y2025/two.md)\n"
        );
        let input = "- [Cap](project/one.md)\n  - [Epic](project/other.md)\n    - [Spike](project/two.md)\n";
        assert_eq!(
            run(input, "README.md", "README.md").unwrap(),
            "- [Cap](archive/y2026/one.md)\n  - [Epic](project/other.md)\n    - [Spike](archive/y2025/two.md)\n"
        );
    }

    #[test]
    fn list_fences_are_opaque_without_hiding_following_links() {
        let input = "- ~~~markdown\r\n  [x](project/two.md)\r\n  [[project/one.md]]\r\n  ~~~\r\n\r\n[x](project/two.md)\r\n";
        assert_eq!(
            run(input, "README.md", "README.md").unwrap(),
            "- ~~~markdown\r\n  [x](project/two.md)\r\n  [[project/one.md]]\r\n  ~~~\r\n\r\n[x](archive/y2025/two.md)\r\n"
        );
        let input = "> - ~~~\n>   [[project/two]]\n>   ~~~\n\n[[project/two]]";
        assert_eq!(
            run(input, "README.md", "README.md").unwrap(),
            "> - ~~~\n>   [[project/two]]\n>   ~~~\n\n[[archive/y2025/two]]"
        );
    }

    #[test]
    fn external_outer_link_does_not_swallow_image_destination() {
        assert_eq!(
            run(
                "[![Evidence](evidence/chart.png)](https://example.com)",
                "project/one.md",
                "archive/y2026/one.md"
            )
            .unwrap(),
            "[![Evidence](../../project/evidence/chart.png)](https://example.com)"
        );
        assert_eq!(
            run(
                "[![Selected](project/two.md)](https://example.com)",
                "README.md",
                "README.md"
            )
            .unwrap(),
            "[![Selected](archive/y2025/two.md)](https://example.com)"
        );
        assert_eq!(
            run(
                "[![Selected](two.md)](one.md)",
                "project/one.md",
                "archive/y2026/one.md"
            )
            .unwrap(),
            "[![Selected](../y2025/two.md)](one.md)"
        );
    }

    #[test]
    fn container_reference_destinations_are_repaired() {
        for input in [
            "> [ticket]: project/two.md\n",
            "- [ticket]: project/two.md\n",
            "- parent\n  - [ticket]: project/two.md\n",
        ] {
            assert_eq!(
                run(input, "README.md", "README.md").unwrap(),
                input.replace("project/two.md", "archive/y2025/two.md")
            );
        }
    }

    #[test]
    fn definition_and_inline_titles_are_never_rescanned_as_links() {
        for input in [
            "[ref]: unrelated.md \"Example [x](project/two.md) [[project/one]]\"\n",
            "> [ref]: unrelated.md \"Example [x](project/two.md)\"\n",
            "[ref]: unrelated.md\n  \"Example [x](project/two.md)\"\n",
            "[ref](https://example.com \"Example [x](project/two.md)\")",
        ] {
            assert_eq!(run(input, "README.md", "README.md").unwrap(), input);
        }
    }

    #[test]
    fn newly_generated_hubs_and_ids_participate_in_post_shadow_checks() {
        let (moves, ids, paths) = context();
        let before = Namespace {
            note_ids: ids,
            note_paths: paths,
        };
        let mut after = planned(&before, &moves);
        after.note_paths.insert("T-1/hub.md".into());
        after
            .note_ids
            .insert("generated-hub".into(), vec!["T-1/hub.md".into()]);
        assert!(
            super::rewrite("[[T-1]]", "README.md", "README.md", &moves, &before, &after).is_err()
        );
        after.note_paths.remove("T-1/hub.md");
        after
            .note_ids
            .insert("t-1".into(), vec!["new/hub.md".into()]);
        assert!(
            super::rewrite("[[T-1]]", "README.md", "README.md", &moves, &before, &after).is_err()
        );
        assert_eq!(
            super::rewrite("[[T-2]]", "README.md", "README.md", &moves, &before, &after).unwrap(),
            "[[T-2]]"
        );
    }

    #[test]
    fn entity_encoded_affected_destinations_fail_closed() {
        for input in [
            "[Ticket](project/one&period;md)",
            "[Ticket](project/one&#46;md)",
            "[Ticket](project/one&#x2e;md)",
            "[ref]: project/one&period;md\n",
            "> [ref]: project/one&#46;md\n",
        ] {
            let error = run(input, "README.md", "README.md").unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert!(error.to_string().contains("entity-encoded"), "{error}");
        }
        let input = "[Ticket](unrelated&period;md) [url](https&colon;//example.com)";
        assert_eq!(run(input, "README.md", "README.md").unwrap(), input);
        let input = "[Ticket](project/one.md?q=a&amp;b#anchor)";
        assert_eq!(
            run(input, "README.md", "README.md").unwrap(),
            "[Ticket](archive/y2026/one.md?q=a&amp;b#anchor)"
        );
    }

    #[test]
    fn reserved_root_custom_output_is_refused_not_misresolved() {
        let (mut moves, ids, paths) = context();
        moves.insert("project/one.md".into(), "$archive/y2026/one.md".into());
        for input in ["{:project/one.md:}[Ticket]", "[Ticket]{:$project/one:}"] {
            let error = rewrite(input, "README.md", "README.md", &moves, &ids, &paths).unwrap_err();
            assert!(error.to_string().contains("syntax-reserved"));
        }
    }

    #[test]
    fn literal_percent_and_spaced_paths_are_distinct_by_syntax_kind() {
        let moves = BTreeMap::from([
            (
                "project/ARC%20file.md".into(),
                "archive/literal/ARC%20file.md".into(),
            ),
            (
                "project/ARC file.md".into(),
                "archive/spaced/ARC file.md".into(),
            ),
        ]);
        let before = Namespace {
            note_ids: BTreeMap::new(),
            note_paths: moves.keys().cloned().collect(),
        };
        let after = planned(&before, &moves);
        let input = concat!(
            "{:$$project/ARC%20file.md?q=%20#part:}[literal] [spaced]{:$project/ARC file:}\r\n",
            "[[project/ARC%20file.md#part|literal]] [[project/ARC file#part|spaced]]\r\n",
            "[md spaced](project/ARC%20file.md?q=%20#part) [md literal](project/ARC%2520file.md)\r\n",
            "[angle spaced](<project/ARC%20file.md>) [angle literal](<project/ARC%2520file.md>)\r\n",
            "\r\n[ref]: <project/ARC%2520file.md> \"keep title\"\r\n",
        );
        let expected = concat!(
            "{:$$archive/literal/ARC%20file.md?q=%20#part:}[literal] [spaced]{:$archive/spaced/ARC file:}\r\n",
            "[[archive/literal/ARC%20file.md#part|literal]] [[archive/spaced/ARC file#part|spaced]]\r\n",
            "[md spaced](archive/spaced/ARC%20file.md?q=%20#part) [md literal](archive/literal/ARC%2520file.md)\r\n",
            "[angle spaced](<archive/spaced/ARC%20file.md>) [angle literal](<archive/literal/ARC%2520file.md>)\r\n",
            "\r\n[ref]: <archive/literal/ARC%2520file.md> \"keep title\"\r\n",
        );
        assert_eq!(
            super::rewrite(input, "README.md", "README.md", &moves, &before, &after).unwrap(),
            expected
        );
        // Check the authored/emitted root and wiki spellings against the actual
        // consumers, not another copy of the archive editor's resolution logic.
        assert_eq!(
            crate::resolve_internal_link("$$project/ARC%20file.md?q=%20#part"),
            "project/ARC%20file"
        );
        assert_eq!(
            crate::resolve_internal_link("$$archive/literal/ARC%20file.md?q=%20#part"),
            "archive/literal/ARC%20file"
        );
        assert_eq!(
            crate::resolve_internal_link("$archive/spaced/ARC file"),
            "archive/spaced/ARC file"
        );
        assert_eq!(
            crate::parse_links("[[project/ARC%20file.md#part]]", "README.md")[0].resolved_path,
            "project/ARC%20file.md"
        );
        assert_eq!(
            crate::parse_links("[[archive/literal/ARC%20file.md#part]]", "README.md")[0]
                .resolved_path,
            "archive/literal/ARC%20file.md"
        );
        assert_eq!(
            crate::resolve_markdown_local_link("archive/spaced/ARC file#part", "README.md"),
            "archive/spaced/ARC file"
        );
    }

    #[test]
    fn moving_only_spaced_file_does_not_touch_literal_percent_wiki_or_root() {
        let moves = BTreeMap::from([("project/ARC file.md".into(), "archive/ARC file.md".into())]);
        let before = Namespace {
            note_ids: BTreeMap::new(),
            note_paths: ["project/ARC file.md", "project/ARC%20file.md"]
                .into_iter()
                .map(String::from)
                .collect(),
        };
        let after = planned(&before, &moves);
        let input = "{:project/ARC%20file.md:}[literal] [[project/ARC%20file.md|literal]]";
        assert_eq!(
            super::rewrite(input, "README.md", "README.md", &moves, &before, &after).unwrap(),
            input
        );
        assert_eq!(
            crate::resolve_internal_link("project/ARC%20file.md"),
            "project/ARC%20file"
        );
    }

    #[test]
    fn wiki_asset_rebase_preserves_literal_percent_and_uri_spelling() {
        for path in [
            "evidence/chart%20file.png",
            "evidence/chart%23.png",
            "evidence/chart%zz.png",
            "evidence/chart%.png",
            "evidence/chart&amp;.png",
        ] {
            let input = format!("![[{path}#section|Evidence]]");
            let expected = format!("![[../../project/{path}#section|Evidence]]");
            assert_eq!(
                run(&input, "project/one.md", "archive/y2026/one.md").unwrap(),
                expected
            );
            assert_eq!(
                crate::parse_links(&format!("[[{path}#section]]"), "project/one.md")[0]
                    .resolved_path,
                crate::parse_links(
                    &format!("[[../../project/{path}#section]]"),
                    "archive/y2026/one.md"
                )[0]
                .resolved_path
            );
        }
    }

    #[test]
    fn root_and_wiki_literal_percent_sequences_need_not_be_valid_url_escapes() {
        for name in [
            "ARC%file",
            "ARC%zzfile",
            "ARC%FFfile",
            "ARC%23file",
            "ARC%3Ffile",
            "ARC&amp;file",
        ] {
            let old = format!("project/{name}.md");
            let new = format!("archive/{name}.md");
            let moves = BTreeMap::from([(old.clone(), new.clone())]);
            let before = Namespace {
                note_ids: BTreeMap::new(),
                note_paths: BTreeSet::from([old]),
            };
            let after = planned(&before, &moves);
            let input =
                format!("{{:$project/{name}.md#part:}}[root] [[project/{name}.md#part|wiki]]");
            let expected =
                format!("{{:$archive/{name}.md#part:}}[root] [[archive/{name}.md#part|wiki]]");
            assert_eq!(
                super::rewrite(&input, "README.md", "README.md", &moves, &before, &after).unwrap(),
                expected
            );
            assert_eq!(
                crate::resolve_internal_link(&format!("$archive/{name}.md#part")),
                format!("archive/{name}")
            );
            assert_eq!(
                crate::parse_links(&format!("[[archive/{name}.md#part]]"), "README.md")[0]
                    .resolved_path,
                new
            );
        }
    }

    #[test]
    fn percent_spelled_wiki_ids_use_literal_namespace_and_shadow_checks() {
        let moves = BTreeMap::from([
            ("project/literal.md".into(), "archive/literal.md".into()),
            ("project/spaced.md".into(), "archive/spaced.md".into()),
        ]);
        let mut before = Namespace {
            note_ids: BTreeMap::from([
                ("ARC%20ID".into(), vec!["project/literal.md".into()]),
                ("ARC ID".into(), vec!["project/spaced.md".into()]),
                ("ARC%zzID".into(), vec!["project/literal.md".into()]),
            ]),
            note_paths: moves.keys().cloned().collect(),
        };
        let mut after = planned(&before, &moves);
        let input = "[[ARC%20ID#part|literal]] [[ARC ID]] [[ARC%zzID]]";
        assert_eq!(
            super::rewrite(
                input,
                "project/literal.md",
                "archive/literal.md",
                &moves,
                &before,
                &after
            )
            .unwrap(),
            input
        );
        after.note_paths.insert("archive/ARC%20ID.md".into());
        assert!(
            super::rewrite(
                "[[ARC%20ID]]",
                "project/literal.md",
                "archive/literal.md",
                &moves,
                &before,
                &after
            )
            .is_err()
        );
        before.note_paths.insert("ARC%20ID.md".into());
        after = planned(&before, &moves);
        assert!(
            super::rewrite(
                "[[ARC%20ID]]",
                "README.md",
                "README.md",
                &moves,
                &before,
                &after
            )
            .is_err()
        );
    }

    #[test]
    fn root_reserved_output_characters_fail_instead_of_url_encoding() {
        for destination in [
            "archive#root/one.md",
            "archive?root/one.md",
            "archive}root/one.md",
            "archive/one#file.md",
            "archive/one?file.md",
            "archive/one}file.md",
            "archive\\root/one.md",
        ] {
            let (mut moves, ids, paths) = context();
            moves.insert("project/one.md".into(), destination.into());
            for input in ["{:project/one.md:}[root]", "[root]{:$$project/one#part:}"] {
                let error =
                    rewrite(input, "README.md", "README.md", &moves, &ids, &paths).unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::InvalidData);
                assert!(
                    error.to_string().contains("cannot be represented"),
                    "{destination}: {error}"
                );
                assert!(error.to_string().contains("link at 1:"));
            }
        }
        // These spellings demonstrably do not name the desired literal '#/?'
        // paths in the existing consumer, so percent-escaping is not a repair.
        assert_eq!(
            crate::resolve_internal_link("archive%23root/one.md"),
            "archive%23root/one"
        );
        assert_eq!(
            crate::resolve_internal_link("archive%3Froot/one.md"),
            "archive%3Froot/one"
        );
    }

    #[test]
    fn wiki_reserved_output_characters_fail_instead_of_backslash_or_url_encoding() {
        for character in ['|', '#', '?', ']', '[', '<', '>', '\\'] {
            let (mut moves, ids, paths) = context();
            for destination in [
                format!("archive{character}root/one.md"),
                format!("archive/one{character}file.md"),
            ] {
                moves.insert("project/one.md".into(), destination.clone());
                for input in ["[[project/one.md#part|label]]", "![[project/one|label]]"] {
                    let error =
                        rewrite(input, "README.md", "README.md", &moves, &ids, &paths).unwrap_err();
                    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
                    assert!(
                        error.to_string().contains("cannot be represented"),
                        "{destination}: {error}"
                    );
                }
            }
        }
        assert_eq!(
            crate::parse_links("[[archive/one%23file.md]]", "README.md")[0].resolved_path,
            "archive/one%23file.md"
        );
        assert_eq!(
            crate::normalize_wiki_link_target(r"archive/one\|file.md"),
            r"archive/one\"
        );
        assert_ne!(
            crate::parse_links(r"[[archive/one\[file.md]]", "README.md")[0].resolved_path,
            "archive/one[file.md"
        );
    }

    #[test]
    fn markdown_reserved_output_still_uses_url_destination_encoding() {
        let (mut moves, ids, paths) = context();
        moves.insert(
            "project/one.md".into(),
            "archive#root/one?file%20.md".into(),
        );
        let input = "[md](project/one.md?q=%23#part) [angle](<project/one.md>)\n\n[ref]: project/one.md \"title\"\n";
        assert_eq!(
            rewrite(input, "README.md", "README.md", &moves, &ids, &paths).unwrap(),
            "[md](archive%23root/one%3Ffile%2520.md?q=%23#part) [angle](<archive%23root/one%3Ffile%2520.md>)\n\n[ref]: archive%23root/one%3Ffile%2520.md \"title\"\n"
        );
    }

    const MARKER: &str = "<!-- mw-ticket-archive-navigation:v1 -->";

    fn marker_is_live(content: &str) -> bool {
        let start = content.find(MARKER).unwrap();
        navigation_context_is_live(content, start, start + MARKER.len())
    }

    #[test]
    fn navigation_accepts_only_exact_standalone_live_comment_tokens() {
        for input in [
            format!("{MARKER}\n"),
            format!("\u{feff}{MARKER}\r\n"),
            format!("# Title\n\n  {MARKER}\r\n"),
        ] {
            assert!(marker_is_live(&input), "{input}");
        }
        for input in [
            format!("```md\n{MARKER}\n```\n"),
            format!("- ~~~md\n  {MARKER}\n  ~~~\n"),
            format!("> ~~~\n> {MARKER}\n> ~~~\n"),
            format!("    {MARKER}\n"),
            format!("`{MARKER}`"),
            format!("\\{MARKER}\n"),
            format!("<!-- larger comment\n{MARKER}\n-->\n"),
            format!("<!-- larger unclosed\n{MARKER}\n"),
            format!("<div>\n{MARKER}\n</div>\n"),
            format!("<div>\n\n{MARKER}\n\n</div>\n"),
            format!("<span>\n\n{MARKER}\n\n</span>\n"),
            format!("---\nid: T-1\n{MARKER}\n---\n"),
            format!("\u{feff}---\r\n{MARKER}\r\n---\r\n"),
            format!("@code sh\n{MARKER}\n@end\n"),
            format!("before {MARKER}\n"),
            format!("{MARKER} after\n"),
        ] {
            assert!(!marker_is_live(&input), "{input}");
        }
        assert!(!navigation_context_is_live(MARKER, 1, MARKER.len()));
        assert!(!navigation_context_is_live("💡", 1, 2));
        assert!(!navigation_context_is_live(MARKER, MARKER.len(), 0));
    }

    #[test]
    fn appended_navigation_rejects_unclosed_fences_comments_and_containers() {
        for prefix in ["```md\n", "<!-- unclosed\n", "<div>\n\n", "@code sh\n"] {
            let input = format!("{prefix}\n{MARKER}\n");
            assert!(!marker_is_live(&input), "{input}");
        }
        assert!(!marker_is_live(&format!("- ~~~md\n  code\n\n  {MARKER}\n")));
        assert!(marker_is_live(&format!("<div>\n\n</div>\n\n{MARKER}\n")));
    }
}
