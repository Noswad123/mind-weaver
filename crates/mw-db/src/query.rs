use anyhow::{Result, ensure};
use mw_notes::query::{MetadataPredicate, extract_query_metadata, inline_list, scalar};
use rusqlite::params_from_iter;

use crate::{NoteDb, NoteRecord, note_record_from_row};

/// AND across dimensions/predicates; OR within tags or an individual predicate.
#[derive(Debug, Clone)]
pub struct NoteQuery {
    pub domain: Option<String>,
    pub title_contains: Option<String>,
    pub tags_any: Vec<String>,
    pub category: Option<String>,
    pub metadata: Vec<MetadataPredicate>,
    pub limit: i64,
    pub offset: i64,
}

impl Default for NoteQuery {
    fn default() -> Self {
        Self {
            domain: None,
            title_contains: None,
            tags_any: Vec::new(),
            category: None,
            metadata: Vec::new(),
            limit: 50,
            offset: 0,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct QueryNoteRecord {
    #[serde(flatten)]
    pub note: NoteRecord,
    pub status: Option<String>,
    pub apps: Vec<String>,
}

impl NoteDb {
    /// Query the existing indexed snapshot. Never reads live notes or updates the index.
    pub fn query_notes(&self, query: &NoteQuery) -> Result<Vec<QueryNoteRecord>> {
        ensure!(query.limit > 0, "query limit must be positive");
        ensure!(query.offset >= 0, "query offset must not be negative");
        let domain = if query.category.is_some() {
            ensure!(
                query
                    .domain
                    .as_deref()
                    .is_none_or(|d| d.eq_ignore_ascii_case("glossary")),
                "--category is only supported for domain=glossary"
            );
            Some("glossary")
        } else {
            query.domain.as_deref()
        };
        let (sql, values, sql_pagination) = candidate_sql(query, domain);

        // Keep narrow candidate sorting, content reads and hydration in one snapshot.
        // SQL never sorts full Markdown bodies. Without residual predicates it also
        // applies LIMIT/OFFSET directly; otherwise only matching rows count toward
        // the requested page, regardless of how many candidates must be examined.
        let tx = self.conn.unchecked_transaction()?;
        let out = {
            let mut stmt = tx.prepare(&sql)?;
            let mut content_stmt = tx.prepare(
                "SELECT n.id, n.path, COALESCE(n.title,''), COALESCE(n.content,''), COALESCE(n.updated_at,''),
                 COALESCE((SELECT r.note_uid FROM note_ids r WHERE r.note_id = n.id AND r.path = n.path), '')
                 FROM notes n WHERE n.id = ?"
            )?;
            let mut rows = stmt.query(params_from_iter(values))?;
            let mut out = Vec::new();
            let mut skipped = 0;
            while let Some(row) = rows.next()? {
                let path: String = row.get(1)?;
                if query
                    .category
                    .as_deref()
                    .is_some_and(|wanted| !matches_category(&path, wanted))
                {
                    continue;
                }
                let (note, metadata) = content_stmt.query_row([row.get::<_, i64>(0)?], |row| {
                    let mut note = note_record_from_row(row)?;
                    note.uid = row.get(5)?;
                    let metadata = extract_query_metadata(&note.content);
                    Ok((note, metadata))
                })?;
                if !query
                    .metadata
                    .iter()
                    .all(|predicate| predicate.matches(&metadata))
                {
                    continue;
                }
                if !sql_pagination && skipped < query.offset {
                    skipped += 1;
                    continue;
                }
                out.push(QueryNoteRecord {
                    status: scalar(&metadata, "status").map(str::to_string),
                    apps: inline_list(&metadata, "apps"),
                    note: self.hydrate_note_record(note)?,
                });
                if out.len() as i64 >= query.limit {
                    break;
                }
            }
            out
        };
        tx.commit()?;
        Ok(out)
    }
}

fn candidate_sql(query: &NoteQuery, domain: Option<&str>) -> (String, Vec<String>, bool) {
    let mut sql = String::from("SELECT n.id, n.path FROM notes n WHERE 1=1");
    let mut values = Vec::new();
    if let Some(domain) = domain {
        sql.push_str(
            " AND EXISTS (SELECT 1 FROM note_domains d WHERE d.note_id = n.id AND d.domain = ?)",
        );
        values.push(domain.to_string());
    }
    if let Some(search) = &query.title_contains {
        // instr treats %, _ and backslash literally, unlike an unescaped LIKE.
        sql.push_str(" AND instr(LOWER(COALESCE(n.title,'')), LOWER(?)) > 0");
        values.push(search.clone());
    }
    if !query.tags_any.is_empty() {
        let placeholders = vec!["?"; query.tags_any.len()].join(",");
        sql.push_str(&format!(
            " AND n.id IN (SELECT t.note_id FROM tags t WHERE t.tag IN ({placeholders}))"
        ));
        values.extend(query.tags_any.iter().cloned());
    }
    sql.push_str(" ORDER BY n.updated_at DESC, n.id DESC");
    let sql_pagination = query.metadata.is_empty() && query.category.is_none();
    if sql_pagination {
        sql.push_str(" LIMIT ? OFFSET ?");
        values.push(query.limit.to_string());
        values.push(query.offset.to_string());
    }
    (sql, values, sql_pagination)
}

fn matches_category(path: &str, wanted: &str) -> bool {
    let normalized = path.trim().replace('\\', "/");
    let Some((parent, _)) = normalized.rsplit_once('/') else {
        return false;
    };
    parent.rsplit('/').next().is_some_and(|category| {
        !category.is_empty() && category != "." && category.eq_ignore_ascii_case(wanted)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use mw_notes::parse_note;

    #[test]
    fn candidate_plan_sorts_only_keys_and_paginates_sql_without_residual_filters() {
        let db = NoteDb::open(":memory:", None).unwrap();
        let query = NoteQuery {
            tags_any: vec!["absent".into()],
            limit: 1,
            offset: 2,
            ..Default::default()
        };
        let (sql, values, pagination) = candidate_sql(&query, None);
        assert!(pagination);
        let stmt = db.connection().prepare(&sql).unwrap();
        assert_eq!(stmt.column_names(), ["id", "path"]);
        assert!(sql.ends_with("LIMIT ? OFFSET ?"));
        let plan = db
            .connection()
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap()
            .query_map(params_from_iter(values), |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(plan.iter().any(|step| step.contains("SCAN t")), "{plan:?}");
        assert!(
            !plan.iter().any(|step| step.contains("CORRELATED")),
            "{plan:?}"
        );

        let filtered = NoteQuery {
            metadata: vec![MetadataPredicate::ScalarIn {
                key: "status".into(),
                values: vec!["ready".into()],
            }],
            ..query
        };
        let (sql, _, pagination) = candidate_sql(&filtered, None);
        assert!(!pagination);
        assert!(!sql.contains("LIMIT"));
        assert_eq!(
            db.connection().prepare(&sql).unwrap().column_names(),
            ["id", "path"]
        );
    }

    #[test]
    fn query_sees_committed_live_wal_content_and_hydrates_metadata() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("notes.db");
        let mut writer = NoteDb::open(&path, None).unwrap();
        writer
            .connection()
            .execute_batch("PRAGMA journal_mode=WAL;")
            .unwrap();
        writer.upsert_parsed_note("ticket.md", &parse_note(
            "---\ndomains: [ticket]\nstatus: ready\napps: [mind-weaver]\ntags: [test]\n---\n# Test\n",
            "ticket.md",
        )).unwrap();
        let reader = NoteDb::open_read_only(&path).unwrap();
        let results = reader
            .query_notes(&NoteQuery {
                domain: Some("ticket".into()),
                tags_any: vec!["test".into()],
                metadata: vec![MetadataPredicate::ScalarIn {
                    key: "status".into(),
                    values: vec!["ready".into()],
                }],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].status.as_deref(), Some("ready"));
        assert_eq!(results[0].apps, ["mind-weaver"]);
        assert_eq!(results[0].note.tags, ["test"]);
        assert_eq!(results[0].note.domains, ["ticket"]);
        assert!(
            reader
                .connection()
                .execute("DELETE FROM notes", [])
                .is_err()
        );
    }
}
