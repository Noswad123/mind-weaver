use serde_yaml::Value;
use std::io::{Error, ErrorKind, Result};

#[derive(Default)]
pub(super) struct Metadata {
    pub id: Option<String>,
    pub domains: Vec<String>,
    pub status: Option<String>,
    pub completed_at: Option<String>,
    pub invalid_completed_at: bool,
    pub operational: bool,
}

pub(super) fn invalid(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidData, message.into())
}

pub(super) fn parse(content: &str, include_identity: bool) -> Result<Metadata> {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    let mut lines = content.split_inclusive('\n');
    if lines.next().map(str::trim_end) != Some("---") {
        return Ok(Metadata::default());
    }
    let mut yaml = String::new();
    let mut closed = false;
    for line in lines {
        if line.trim_end() == "---" {
            closed = true;
            break;
        }
        yaml.push_str(line);
    }
    if !closed {
        return Err(invalid("unterminated frontmatter"));
    }
    let value: Value = serde_yaml::from_str(&yaml)
        .map_err(|e| invalid(format!("invalid or duplicate YAML metadata: {e}")))?;
    if value.is_null() {
        return Ok(Metadata::default());
    }
    let map = value
        .as_mapping()
        .ok_or_else(|| invalid("frontmatter must be a mapping"))?;
    for key in map.keys() {
        if key.as_str().is_none_or(|key| key == "<<") {
            return Err(invalid("unsupported metadata key or YAML merge"));
        }
    }
    let scalar = |key: &str| -> Result<Option<String>> {
        map.get(key)
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| invalid(format!("{key} must be an explicit string")))
            })
            .transpose()
    };
    let id = if include_identity {
        scalar("id")?
    } else {
        None
    };
    if id
        .as_ref()
        .is_some_and(|id| id.is_empty() || id.trim() != id || id.chars().any(char::is_control))
    {
        return Err(invalid("invalid explicit note ID"));
    }
    let domains = match map.get("domains") {
        None => Vec::new(),
        Some(Value::String(value)) => crate::parse_list_like_value(value),
        Some(Value::Sequence(values)) => values
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| invalid("domains must contain strings"))
            })
            .collect::<Result<Vec<_>>>()?,
        _ => return Err(invalid("unsupported domains metadata")),
    };
    let operational = domains.iter().any(|domain| {
        ["task", "task-index", "taskIndex"]
            .iter()
            .any(|task| domain.eq_ignore_ascii_case(task))
    }) || map
        .keys()
        .any(|key| key.as_str().is_some_and(|key| key.starts_with("task_")));
    Ok(Metadata {
        id,
        domains,
        status: scalar("status")?,
        completed_at: map
            .get("completed_at")
            .and_then(Value::as_str)
            .map(str::to_owned),
        invalid_completed_at: map
            .get("completed_at")
            .is_some_and(|value| value.as_str().is_none()),
        operational,
    })
}

pub(super) fn terminal_status(value: Option<&str>) -> bool {
    value.is_some_and(|status| {
        ["done", "completed", "closed"]
            .iter()
            .any(|closed| status.trim().eq_ignore_ascii_case(closed))
    })
}

pub(super) fn already_archived(path: &str) -> bool {
    path.split('/').collect::<Vec<_>>().windows(2).any(|parts| {
        parts[0].len() == 5
            && parts[0].starts_with('y')
            && parts[0][1..].bytes().all(|b| b.is_ascii_digit())
            && parts[1] == "completed-tickets"
    })
}

/// Mirror registry identity for link resolution only, never selection authority.
/// Opaque ledgers supply no parsed metadata: read just their registry header ID.
pub(super) fn registry_id(
    path: &str,
    content: &str,
    root_base: &str,
    metadata: Option<&Metadata>,
) -> Result<Option<String>> {
    if crate::registry::is_readme_path(path) {
        return Ok(None);
    }
    let (header_id, _) = crate::read_meta_id_from_content(content);
    let header_id = header_id.trim();
    let id = if !header_id.is_empty() {
        header_id.to_owned()
    } else if crate::is_hub_note_path(path) {
        crate::derive_hub_id_from_path(path, root_base)
    } else {
        let basename = path.rsplit('/').next().unwrap_or(path);
        basename
            .rsplit_once('.')
            .map_or(basename, |(stem, _)| stem)
            .trim()
            .to_owned()
    };
    if let Some(metadata) = metadata {
        let agrees = match &metadata.id {
            Some(explicit) => explicit == &id,
            None => header_id.is_empty(),
        };
        if !agrees {
            return Err(invalid(
                "strict metadata ID disagrees with core registry identity",
            ));
        }
    }
    Ok((!id.is_empty()).then_some(id))
}

/// Archival alone requires this date; ordinary ticket validation remains unchanged.
pub(super) fn archive_date(value: Option<&str>) -> Result<&str> {
    let date = value.ok_or_else(|| invalid("ticket requires explicit completed_at"))?;
    let bytes = date.as_bytes();
    if bytes.len() != 10
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !bytes
            .iter()
            .enumerate()
            .all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit())
    {
        return Err(invalid("completed_at must be exactly YYYY-MM-DD"));
    }
    let year: u32 = date[..4].parse().map_err(|_| invalid("invalid year"))?;
    let month: usize = date[5..7].parse().map_err(|_| invalid("invalid month"))?;
    let day: u32 = date[8..].parse().map_err(|_| invalid("invalid day"))?;
    let leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    let days = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if year == 0 || !(1..=12).contains(&month) || day == 0 || day > days[month - 1] {
        return Err(invalid("completed_at is not a valid Gregorian date"));
    }
    Ok(date)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_dates_without_fallback() {
        for valid in ["2024-02-29", "2000-02-29", "0001-01-01", "9999-12-31"] {
            assert_eq!(archive_date(Some(valid)).unwrap(), valid);
        }
        for invalid in [
            "1900-02-29",
            "2026-02-29",
            "0000-01-01",
            "2026-04-31",
            "2026-1-01",
            "2026-01-01T00:00:00Z",
        ] {
            assert!(archive_date(Some(invalid)).is_err());
        }
        assert!(archive_date(None).is_err());
    }

    #[test]
    fn duplicate_and_non_string_identity_refused() {
        assert!(parse("---\nid: one\nid: two\n---\n", true).is_err());
        assert!(parse("---\nid: 123\n---\n", true).is_err());
        assert!(
            parse("---\ndomains: [ticket]\n---\n", true)
                .unwrap()
                .id
                .is_none()
        );
    }
}
