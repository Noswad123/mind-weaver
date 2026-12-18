//! Reusable predicates over the engine's supported simple frontmatter format.
use std::collections::BTreeMap;

use crate::metadata::{frontmatter_block_strict, parse_yaml_key_raw_value, strip_yaml_comment};

/// Shape-preserving metadata for queries, separate from the legacy metadata view.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueryMetadata {
    fields: BTreeMap<String, QueryValue>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum QueryValue {
    Scalar(String),
    InlineList(Vec<String>),
}

pub fn extract_query_metadata(content: &str) -> QueryMetadata {
    let mut metadata = QueryMetadata::default();
    let Some(block) = frontmatter_block_strict(content) else {
        return metadata;
    };

    for line in block.lines() {
        // Indented lines belong to unsupported block collections/scalars.
        if line.starts_with(char::is_whitespace) {
            continue;
        }
        let Some((key, raw_value)) = parse_yaml_key_raw_value(line) else {
            continue;
        };
        metadata.fields.remove(key);
        if let Some(value) = query_value(raw_value.trim_end()) {
            metadata.fields.insert(key.to_string(), value);
        }
    }
    metadata
}

fn query_value(value: &str) -> Option<QueryValue> {
    if let Some(inner) = value.strip_prefix('[') {
        let mut items = Vec::new();
        let mut start = 0;
        let mut quote = None;
        for (index, ch) in inner.char_indices() {
            if let Some(delimiter) = quote {
                if ch == delimiter {
                    quote = None;
                }
                continue;
            }
            match ch {
                '\'' | '"' => {
                    if !inner[start..index].trim().is_empty() {
                        return None;
                    }
                    quote = Some(ch);
                }
                '[' | '{' | '}' => return None,
                ',' | ']' => {
                    let item = inner[start..index].trim();
                    if !item.is_empty() {
                        items.push(query_scalar(item)?);
                    } else if ch == ',' || !items.is_empty() {
                        return None;
                    }
                    if ch == ']' {
                        return strip_yaml_comment(&inner[index + 1..])
                            .is_empty()
                            .then_some(QueryValue::InlineList(items));
                    }
                    start = index + 1;
                }
                '#' => return None,
                _ => {}
            }
        }
        None
    } else {
        query_scalar(value).map(QueryValue::Scalar)
    }
}

fn query_scalar(value: &str) -> Option<String> {
    if value.starts_with(['\'', '"']) {
        let delimiter = value.chars().next()?;
        let (text, rest) = value[1..].split_once(delimiter)?;
        // Escaped quotes are outside the supported simple frontmatter subset.
        if (delimiter == '"' && text.contains('\\')) || !strip_yaml_comment(rest).is_empty() {
            return None;
        }
        return Some(text.to_string());
    }
    let value = strip_yaml_comment(value);
    if value.is_empty()
        || value.starts_with(['[', ']', '{', '}', '|', '>', '&', '*', '!', '%', '@', '`'])
        || value == "-"
        || value == "?"
        || value.starts_with("- ")
        || value.starts_with("? ")
        || value.ends_with(':')
        || value.contains(": ")
        || value.contains(":\t")
        || value.contains(['[', ']', '{', '}'])
    {
        return None;
    }
    Some(value.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MetadataPredicate {
    ScalarIn { key: String, values: Vec<String> },
    ListContainsAny { key: String, values: Vec<String> },
}

impl MetadataPredicate {
    pub fn matches(&self, metadata: &QueryMetadata) -> bool {
        match self {
            Self::ScalarIn { key, values } => scalar(metadata, key)
                .is_some_and(|actual| values.iter().any(|value| value == actual)),
            Self::ListContainsAny { key, values } => inline_list(metadata, key)
                .iter()
                .any(|actual| values.contains(actual)),
        }
    }
}

pub fn scalar<'a>(metadata: &'a QueryMetadata, key: &str) -> Option<&'a str> {
    match metadata.fields.get(key) {
        Some(QueryValue::Scalar(value)) => Some(value),
        _ => None,
    }
}

pub fn inline_list(metadata: &QueryMetadata, key: &str) -> Vec<String> {
    match metadata.fields.get(key) {
        Some(QueryValue::InlineList(values)) => values.clone(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn predicates_match_exact_values_and_supported_field_shapes() {
        let status = MetadataPredicate::ScalarIn {
            key: "status".into(),
            values: vec!["ready".into(), "blocked".into()],
        };
        let apps = MetadataPredicate::ListContainsAny {
            key: "apps".into(),
            values: vec!["mind-weaver".into(), "waystone".into()],
        };
        for (fields, expected_status, expected_apps) in [
            (
                "status: 'ready'\napps: [other, \"mind-weaver\"]",
                true,
                true,
            ),
            ("status: blocked\napps: [waystone]", true, true),
            (
                "status: ready-later\napps: [mind-weaver-extra]",
                false,
                false,
            ),
            ("status: [ready, blocked]\napps: mind-weaver", false, false),
            ("status: |\napps: []", false, false),
            ("", false, false),
        ] {
            let metadata = extract_query_metadata(&format!("---\n{fields}\n---\n"));
            assert_eq!(status.matches(&metadata), expected_status, "{fields}");
            assert_eq!(apps.matches(&metadata), expected_apps, "{fields}");
        }
    }

    #[test]
    fn quoted_scalars_keep_their_shape_and_exact_text() {
        for value in ["[ready]", "{ready}", "|", ">-", " ready ", "ready#now", ""] {
            for quote in ['\'', '"'] {
                let metadata = extract_query_metadata(&format!(
                    "---\nstatus: {quote}{value}{quote} # comment\napps: {quote}[mind-weaver]{quote}\n---\n"
                ));
                assert_eq!(scalar(&metadata, "status"), Some(value));
                assert!(
                    MetadataPredicate::ScalarIn {
                        key: "status".into(),
                        values: vec![value.into()],
                    }
                    .matches(&metadata)
                );
                assert_eq!(scalar(&metadata, "apps"), Some("[mind-weaver]"));
                assert!(inline_list(&metadata, "apps").is_empty());
                assert!(
                    !MetadataPredicate::ListContainsAny {
                        key: "apps".into(),
                        values: vec!["mind-weaver".into()],
                    }
                    .matches(&metadata)
                );
            }
        }
    }

    #[test]
    fn inline_lists_support_quoted_items_without_normalizing_text() {
        let metadata = extract_query_metadata(
            "---\napps: ['mind-weaver', \"waystone\", 'with,comma', ' spaced ', '#tag', '[literal]'] # comment\n---\n",
        );
        assert_eq!(
            inline_list(&metadata, "apps"),
            vec![
                "mind-weaver",
                "waystone",
                "with,comma",
                " spaced ",
                "#tag",
                "[literal]",
            ]
        );
        assert_eq!(scalar(&metadata, "apps"), None);
    }

    #[test]
    fn unsupported_or_malformed_values_are_absent() {
        for value in [
            "",
            "# comment",
            "|",
            "|-",
            ">+",
            "{ready: true}",
            "[ready",
            "[ready] trailing",
            "[ready,,blocked]",
            "[ready,]",
            "[[ready]]",
            "[ready, {app: mind-weaver}]",
            "[ready, status: blocked]",
            "[ready, 'unterminated]",
            "[ready, 'blocked' trailing]",
            "[ready, blo'cked']",
            "'unterminated",
            "\"ready\" trailing",
            "'ready''blocked'",
            "\"ready\\\"blocked\"",
            "&anchor ready",
            "*alias",
            "!!str ready",
            "- ready",
            "? ready",
            "ready: blocked",
        ] {
            let metadata = extract_query_metadata(&format!("---\nstatus: {value}\n---\n"));
            assert!(metadata.fields.is_empty(), "{value}");
            assert_eq!(scalar(&metadata, "status"), None, "{value}");
            assert!(inline_list(&metadata, "status").is_empty(), "{value}");
        }
    }

    #[test]
    fn block_contents_and_missing_fields_cannot_match() {
        for fields in [
            "",
            "status: |\n  status: ready\napps:\n  - mind-weaver",
            "status:\n  nested: ready\napps:\n  nested: [mind-weaver]",
            "status: ready\nstatus: {}\napps: [mind-weaver]\napps: |",
        ] {
            let metadata = extract_query_metadata(&format!("---\n{fields}\n---\n"));
            assert!(metadata.fields.is_empty(), "{fields}");
            assert_eq!(scalar(&metadata, "status"), None);
            assert!(inline_list(&metadata, "apps").is_empty());
        }
        assert_eq!(
            extract_query_metadata("status: ready\napps: [mind-weaver]"),
            QueryMetadata::default()
        );
    }

    #[test]
    fn extraction_reuses_engine_keys_and_comments() {
        let metadata = extract_query_metadata(
            "---\n# status: blocked\nstatus: ready#comment\napp-name: [mind-weaver] # comment\ninvalid.key: ready\n---\n",
        );
        assert_eq!(scalar(&metadata, "status"), Some("ready"));
        assert_eq!(inline_list(&metadata, "app-name"), vec!["mind-weaver"]);
        assert_eq!(scalar(&metadata, "invalid.key"), None);
    }
}
