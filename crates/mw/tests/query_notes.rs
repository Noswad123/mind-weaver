use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use mw_db::{NoteDb, RegisteredNoteId};
use mw_notes::parse_note;
use serde_json::{Value, json};
use tempfile::TempDir;

const UPDATED: &str = "2026-01-02T00:00:00Z";

struct Sandbox {
    root: TempDir,
}

fn snapshot(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    for entry in fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(snapshot(&path));
        } else {
            files.insert(path.clone(), fs::read(path).unwrap());
        }
    }
    files
}

impl Sandbox {
    fn new() -> Self {
        let root = TempDir::new().unwrap();
        for dir in ["home", "cwd", "config"] {
            fs::create_dir(root.path().join(dir)).unwrap();
        }
        fs::write(
            root.path().join("config/config.toml"),
            "notes_dir = notes\ndb_path = absent/parents/index.db\nnotes_schema_path = missing-schema.sql\n",
        )
        .unwrap();
        Self { root }
    }

    fn path(&self) -> PathBuf {
        self.root.path().join("cwd/absent/parents/index.db")
    }

    // Only fixture setup opens the index writable. Child processes inherit no user config.
    fn db(&self) -> NoteDb {
        NoteDb::open(self.path(), None).unwrap()
    }

    fn run(&self, args: &[&str]) -> Output {
        let before = snapshot(self.root.path());
        let output = Command::new(env!("CARGO_BIN_EXE_mw"))
            .args(["query", "notes"])
            .args(args)
            .env_clear()
            .env("HOME", self.root.path().join("home"))
            .env("XDG_CONFIG_HOME", self.root.path().join("xdg-config"))
            .env("XDG_DATA_HOME", self.root.path().join("xdg-data"))
            .env("XDG_STATE_HOME", self.root.path().join("xdg-state"))
            .env("MW_CONFIG", self.root.path().join("config/config.toml"))
            .current_dir(self.root.path().join("cwd"))
            .output()
            .unwrap();
        assert_eq!(
            snapshot(self.root.path()),
            before,
            "query mutated files: {args:?}"
        );
        output
    }

    fn json(&self, args: &[&str]) -> Value {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.stderr.is_empty(), "{args:?}: {:?}", out.stderr);
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn reject(&self, args: &[&str]) {
        let out = self.run(args);
        assert!(!out.status.success(), "unexpected success: {args:?}");
        assert!(out.stdout.is_empty(), "{args:?}: {:?}", out.stdout);
        assert!(!out.stderr.is_empty(), "missing diagnostic: {args:?}");
    }
}

fn insert(db: &mut NoteDb, path: &str, metadata: &str) -> i64 {
    let content = format!("---\n{metadata}\n---\n\n# Indexed fixture\n\nIndexed body.\n");
    let note = parse_note(&content, path);
    let id = db.upsert_parsed_note(path, &note).unwrap();
    db.connection()
        .execute(
            "UPDATE notes SET updated_at = ?1 WHERE id = ?2",
            (UPDATED, id),
        )
        .unwrap();
    id
}

fn ids(value: &Value) -> Vec<i64> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|note| note["Id"].as_i64().unwrap())
        .collect()
}

#[test]
fn dimensions_are_anded_statuses_and_apps_are_ored_and_tags_match_any() {
    let s = Sandbox::new();
    let mut db = s.db();
    let ready = insert(
        &mut db,
        "tickets/archive-ready.md",
        "domains: [ticket]\nstatus: ready\napps: [mind-weaver, other]\ntags: [x]",
    );
    let blocked = insert(
        &mut db,
        "tickets/archive-blocked.md",
        "domains: [ticket]\nstatus: blocked\napps: [other, mind-weaver]\ntags: [y]",
    );
    let alternate = insert(
        &mut db,
        "tickets/archive-alternate.md",
        "domains: [ticket]\nstatus: ready\napps: [waystone]\ntags: [y]",
    );
    for (path, meta) in [
        (
            "wrong-domain/archive.md",
            "domains: [project]\nstatus: ready\napps: [mind-weaver]\ntags: [x]",
        ),
        (
            "tickets/archive-status.md",
            "domains: [ticket]\nstatus: done\napps: [mind-weaver]\ntags: [x]",
        ),
        (
            "tickets/archive-status-prefix.md",
            "domains: [ticket]\nstatus: ready-later\napps: [mind-weaver]\ntags: [x]",
        ),
        (
            "tickets/archive-status-list.md",
            "domains: [ticket]\nstatus: [ready, blocked]\napps: [mind-weaver]\ntags: [x]",
        ),
        (
            "tickets/archive-app.md",
            "domains: [ticket]\nstatus: ready\napps: [mind-weaver-extra]\ntags: [x]",
        ),
        (
            "tickets/archive-tags.md",
            "domains: [ticket]\nstatus: ready\napps: [mind-weaver]\ntags: [z]",
        ),
        (
            "tickets/unrelated.md",
            "domains: [ticket]\nstatus: ready\napps: [mind-weaver]\ntags: [x]",
        ),
        (
            "tickets/archive-missing-status.md",
            "domains: [ticket]\napps: [mind-weaver]\ntags: [x]",
        ),
        (
            "tickets/archive-missing-apps.md",
            "domains: [ticket]\nstatus: ready\ntags: [x]",
        ),
        (
            "tickets/archive-missing-tags.md",
            "domains: [ticket]\nstatus: ready\napps: [mind-weaver]",
        ),
        (
            "tickets/archive-missing-domain.md",
            "status: ready\napps: [mind-weaver]\ntags: [x]",
        ),
    ] {
        insert(&mut db, path, meta);
    }
    drop(db);
    let args = [
        "--domain",
        "ticket",
        "--status",
        "ready",
        "--status",
        "blocked",
        "--app",
        "mind-weaver",
        "--search",
        "archive",
        "--tags",
        "x,y",
    ];
    assert_eq!(ids(&s.json(&args)), vec![blocked, ready]);
    let mut repeated_apps = args.to_vec();
    repeated_apps.extend(["--app", "waystone"]);
    assert_eq!(
        ids(&s.json(&repeated_apps)),
        vec![alternate, blocked, ready]
    );
    assert_eq!(ids(&s.json(&["--status", "blocked"])), vec![blocked]);
    assert_eq!(ids(&s.json(&["--app", "waystone"])), vec![alternate]);
    assert_eq!(s.json(&["--status", "absent"]), json!([]));
    assert_eq!(s.json(&["--app", "absent"]), json!([]));
}

#[test]
fn list_json_preserves_pascal_case_record_fields_and_adds_nullable_status_and_apps() {
    let s = Sandbox::new();
    let mut db = s.db();
    let path = "tickets/archive-contract.md";
    let meta =
        "id: contract\ndomains: [ticket]\nstatus: ready\napps: [mind-weaver, waystone]\ntags: [x]";
    let id = insert(&mut db, path, meta);
    db.replace_registry(
        &[RegisteredNoteId {
            note_id: Some(id),
            uid: "contract".into(),
            path: path.into(),
            is_hub: false,
        }],
        &[],
    )
    .unwrap();
    let plain = insert(&mut db, "plain.md", "");
    drop(db);
    let value = s.json(&["--format", "json"]);
    assert_eq!(
        value,
        json!([
            {
                "Id": plain, "Uid": "", "Path": "plain.md", "Title": "plain",
                "Content": "---\n\n---\n\n# Indexed fixture\n\nIndexed body.\n",
                "Tags": [], "Domains": [], "Links": [], "UpdatedAt": UPDATED,
                "Status": null, "Apps": []
            },
            {
                "Id": id, "Uid": "contract", "Path": path, "Title": "archive-contract",
                "Content": format!("---\n{meta}\n---\n\n# Indexed fixture\n\nIndexed body.\n"),
                "Tags": ["x"], "Domains": ["ticket"], "Links": [], "UpdatedAt": UPDATED,
                "Status": "ready", "Apps": ["mind-weaver", "waystone"]
            }
        ])
    );
}

#[test]
fn unfiltered_listing_preserves_terminal_and_legacy_statuses_without_rewriting() {
    let s = Sandbox::new();
    let mut db = s.db();
    for (i, status) in ["done", "cancelled", "archived", "legacy-custom"]
        .iter()
        .enumerate()
    {
        insert(
            &mut db,
            &format!("{i}.md"),
            &format!("domains: [ticket]\nstatus: {status}"),
        );
    }
    drop(db);
    let value = s.json(&[]);
    let statuses: Vec<_> = value
        .as_array()
        .unwrap()
        .iter()
        .map(|note| note["Status"].as_str().unwrap())
        .collect();
    assert_eq!(statuses, ["legacy-custom", "archived", "cancelled", "done"]);
}

#[test]
fn all_predicates_precede_pagination_across_multiple_candidate_batches() {
    let s = Sandbox::new();
    let db = s.db();
    let tx = db.connection().unchecked_transaction().unwrap();
    let mut matches = Vec::new();
    // One fixture transaction avoids per-note ingest/outbox fsyncs. The newest
    // 128-row batch has no matches; the full fixture spans more than two batches.
    for i in 0..390 {
        let metadata = if i < 250 && i % 3 == 0 {
            "domains: [ticket]\nstatus: ready\napps: [mind-weaver]\ntags: [x]"
        } else {
            "domains: [ticket]\nstatus: blocked\napps: [mind-weaver]\ntags: [x]"
        };
        let id = i64::from(i + 1);
        let path = format!("tickets/archive-{i:03}.md");
        let note = parse_note(&format!("---\n{metadata}\n---\n\nIndexed body.\n"), &path);
        tx.execute(
            "INSERT INTO notes (id, path, title, content, updated_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            (id, &path, &note.title, &note.content, UPDATED),
        )
        .unwrap();
        for domain in &note.domains {
            tx.execute(
                "INSERT INTO note_domains (note_id, domain) VALUES (?1, ?2)",
                (id, domain),
            )
            .unwrap();
        }
        for tag in &note.tags {
            tx.execute("INSERT INTO tags (note_id, tag) VALUES (?1, ?2)", (id, tag))
                .unwrap();
        }
        if i < 250 && i % 3 == 0 {
            matches.push(id);
        }
    }
    // An older id with a newer timestamp must sort ahead of higher ids.
    tx.execute(
        "UPDATE notes SET updated_at = '2026-02-01T00:00:00Z' WHERE id = ?1",
        [matches[0]],
    )
    .unwrap();
    tx.commit().unwrap();
    let newest = matches.remove(0);
    matches.reverse();
    matches.insert(0, newest);
    drop(db);
    let filters = [
        "--domain",
        "ticket",
        "--status",
        "ready",
        "--app",
        "mind-weaver",
        "--search",
        "archive",
        "--tags",
        "x,y",
    ];
    let mut args = filters.to_vec();
    args.extend(["--limit", "5", "--offset", "0"]);
    assert_eq!(ids(&s.json(&args)), matches[..5]);
    let mut args = filters.to_vec();
    args.extend(["--limit", "7", "--offset", "42"]);
    assert_eq!(ids(&s.json(&args)), matches[42..49]);
    assert_eq!(ids(&s.json(&args)), matches[42..49]);
    let mut args = filters.to_vec();
    args.extend(["--limit", "7", "--offset", "999"]);
    assert_eq!(s.json(&args), json!([]));
    let all = s.json(&["--limit", "2", "--offset", "0"]);
    assert_eq!(ids(&all), vec![newest, 390]);
}

#[test]
fn text_listing_is_a_readable_table_not_json_or_single_note_body() {
    let s = Sandbox::new();
    let mut db = s.db();
    let id = insert(
        &mut db,
        "tickets/archive-text.md",
        "domains: [ticket]\nstatus: ready\napps: [mind-weaver, waystone]",
    );
    drop(db);
    let out = s.run(&[
        "--domain", "ticket", "--status", "ready", "--search", "archive", "--format", "text",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stderr.is_empty());
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(serde_json::from_str::<Value>(&text).is_err());
    let header = text
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap()
        .to_ascii_lowercase();
    for column in ["id", "status", "apps", "title", "path"] {
        assert!(header.contains(column), "missing {column}: {text}");
    }
    let row = text
        .lines()
        .find(|line| line.contains("tickets/archive-text.md"))
        .unwrap();
    let id_text = id.to_string();
    for cell in [
        id_text.as_str(),
        "ready",
        "mind-weaver",
        "waystone",
        "archive-text",
    ] {
        assert!(row.contains(cell), "missing {cell}: {text}");
    }
    assert!(!text.contains("Indexed body."));
    let uppercase = s.run(&[
        "--domain", "ticket", "--status", "ready", "--search", "archive", "--format", "TEXT",
    ]);
    assert!(
        uppercase.status.success(),
        "{}",
        String::from_utf8_lossy(&uppercase.stderr)
    );
    assert!(uppercase.stderr.is_empty());
    assert_eq!(uppercase.stdout, text.as_bytes());
}

#[test]
fn quoted_scalar_metadata_is_not_reinterpreted_as_a_list_or_yaml_syntax() {
    let s = Sandbox::new();
    let mut db = s.db();
    let bracketed = insert(
        &mut db,
        "bracketed.md",
        "status: \"[ready]\"\napps: \"[mind-weaver]\"",
    );
    let greater = insert(
        &mut db,
        "greater.md",
        "status: '>ready'\napps: [mind-weaver]",
    );
    let plain = insert(&mut db, "plain.md", "status: ready\napps: [mind-weaver]");
    drop(db);
    let bracketed_result = s.json(&["--status", "[ready]"]);
    assert_eq!(ids(&bracketed_result), vec![bracketed]);
    assert_eq!(bracketed_result[0]["Status"], "[ready]");
    let greater_result = s.json(&["--status", ">ready"]);
    assert_eq!(ids(&greater_result), vec![greater]);
    assert_eq!(greater_result[0]["Status"], ">ready");
    assert_eq!(ids(&s.json(&["--status", "ready"])), vec![plain]);
    assert_eq!(
        ids(&s.json(&["--app", "mind-weaver"])),
        vec![plain, greater]
    );
    assert_eq!(
        s.json(&["--status", "[ready]", "--app", "mind-weaver"]),
        json!([])
    );
    let listing = s.json(&[]);
    assert_eq!(listing[2]["Status"], "[ready]");
    assert_eq!(listing[1]["Status"], ">ready");
}

#[test]
fn invalid_listing_arguments_reject_without_mutating_an_initialized_index() {
    let s = Sandbox::new();
    drop(s.db());
    for args in [
        vec!["--tags", ","],
        vec!["--tags", " "],
        vec!["--limit", "0"],
        vec!["--offset=-1"],
        vec!["--view", "pretty"],
        vec!["--format", "text", "--view", "commands"],
        vec!["--search", "archive", "--view", "pretty"],
    ] {
        s.reject(&args);
    }
}

#[test]
fn single_note_text_views_remain_case_insensitive_and_json_identity_is_unchanged() {
    let s = Sandbox::new();
    let mut db = s.db();
    let path = "commands.md";
    let content = "---\nid: command-note\ndomains: [cheatsheet]\nstatus: ready\napps: [mind-weaver]\n---\n\n# Overview\n\nPretty-only body.\n\n# Commands\n\n## Inspect index\n- template: mw query notes\n- description: Show indexed notes\n- notes: Read-only operation\n";
    let note = parse_note(content, path);
    let id = db.upsert_parsed_note(path, &note).unwrap();
    db.replace_registry(
        &[RegisteredNoteId {
            note_id: Some(id),
            uid: "command-note".into(),
            path: path.into(),
            is_hub: false,
        }],
        &[],
    )
    .unwrap();
    drop(db);
    let id_text = id.to_string();
    let expected = json!({
        "id": id, "uid": "command-note", "path": path, "title": "commands",
        "tags": [], "domains": ["cheatsheet"], "links": [], "content": content,
        "ast": mw_notes::parse_ast(content)
    });
    let mut expected_by_id = expected.clone();
    expected_by_id.as_object_mut().unwrap().remove("uid");
    assert_eq!(s.json(&["--id", &id_text]), expected_by_id);
    assert_eq!(
        s.json(&["--uid", "command-note", "--format", "json"]),
        expected
    );
    for selector in [["--id", id_text.as_str()], ["--uid", "command-note"]] {
        for view in ["pretty", "commands"] {
            let mut args = vec![selector[0], selector[1], "--format", "text", "--view", view];
            let lower = s.run(&args);
            args[3] = "TEXT";
            let upper = s.run(&args);
            for out in [&lower, &upper] {
                assert!(
                    out.status.success(),
                    "{}",
                    String::from_utf8_lossy(&out.stderr)
                );
                assert!(out.stderr.is_empty());
            }
            assert_eq!(upper.stdout, lower.stdout);
            let text = String::from_utf8(upper.stdout).unwrap();
            assert!(serde_json::from_str::<Value>(&text).is_err());
            assert_eq!(
                text.contains("commands  [command-note]"),
                selector[0] == "--uid"
            );
            assert!(text.contains("mw query notes"));
            assert!(text.contains("Show indexed notes"));
            assert_eq!(text.contains("Pretty-only body."), view == "pretty");
            if view == "pretty" {
                let default_view = s.run(&[selector[0], selector[1], "--format", "TEXT"]);
                assert!(default_view.status.success());
                assert!(default_view.stderr.is_empty());
                assert_eq!(default_view.stdout, text.as_bytes());
            } else {
                assert!(text.contains("notes: Read-only operation"));
                assert!(!text.contains("# Commands"));
            }
        }
    }
}

#[test]
fn title_substring_search_is_case_insensitive_and_sql_pattern_characters_are_literal() {
    let s = Sandbox::new();
    let mut db = s.db();
    let mut expected_ids = Vec::new();
    for (i, title) in [
        "Prefix 100% ARCHIVE suffix",
        "Prefix key_value suffix",
        r"Prefix back\slash suffix",
        "Prefix MixedCase suffix",
        "100X ARCHIVE keyXvalue backslash",
    ]
    .iter()
    .enumerate()
    {
        let id = insert(&mut db, &format!("search-{i}.md"), "");
        db.connection()
            .execute("UPDATE notes SET title = ?1 WHERE id = ?2", (*title, id))
            .unwrap();
        expected_ids.push(id);
    }
    // Neither a matching path nor matching body text is a title match.
    let mut decoy = parse_note(
        "---\n---\n\n100% key_value back\\slash MixedCase\n",
        "MixedCase-100%-key_value.md",
    );
    decoy.title = "unrelated".into();
    db.upsert_parsed_note("MixedCase-100%-key_value.md", &decoy)
        .unwrap();
    drop(db);
    for (search, expected) in [
        ("%", expected_ids[0]),
        ("_", expected_ids[1]),
        ("\\", expected_ids[2]),
        ("mIxEdCaSe", expected_ids[3]),
        ("100% archive", expected_ids[0]),
        (r"BACK\SLASH", expected_ids[2]),
    ] {
        assert_eq!(
            ids(&s.json(&["--search", search])),
            vec![expected],
            "{search:?}"
        );
    }
    assert_eq!(s.json(&["--search", "missing%_\\"]), json!([]));
}

#[test]
fn identities_conflict_with_each_other_all_filters_and_explicit_pagination_only() {
    let s = Sandbox::new();
    let mut db = s.db();
    let id = insert(&mut db, "identity.md", "id: identity");
    db.replace_registry(
        &[RegisteredNoteId {
            note_id: Some(id),
            uid: "identity".into(),
            path: "identity.md".into(),
            is_hub: false,
        }],
        &[],
    )
    .unwrap();
    drop(db);
    let id_text = id.to_string();
    // Defaults must not be treated as explicitly supplied pagination arguments.
    assert!(s.json(&["--id", &id_text]).is_object());
    assert!(s.json(&["--uid", "identity"]).is_object());
    s.reject(&["--id", &id_text, "--uid", "identity"]);
    for selector in [["--id", id_text.as_str()], ["--uid", "identity"]] {
        for filter in [
            ["--domain", "ticket"],
            ["--status", "ready"],
            ["--app", "mind-weaver"],
            ["--search", "identity"],
            ["--tags", "x,y"],
            ["--category", "rust"],
            ["--limit", "50"],
            ["--offset", "0"],
        ] {
            s.reject(&[selector[0], selector[1], filter[0], filter[1]]);
        }
    }
}

#[test]
fn category_implies_glossary_and_composes_with_search_and_other_filters() {
    let s = Sandbox::new();
    let mut db = s.db();
    let target = insert(
        &mut db,
        "glossary/rust/archive-term.md",
        "domains: [glossary]\nstatus: ready\napps: [mind-weaver]\ntags: [x]",
    );
    for (path, metadata) in [
        ("tickets/rust/archive-ticket.md", "domains: [ticket]"),
        ("glossary/go/archive-term.md", "domains: [glossary]"),
        ("glossary/rust/other.md", "domains: [glossary]"),
        (
            "glossary/rust/archive-blocked.md",
            "domains: [glossary]\nstatus: blocked",
        ),
    ] {
        insert(&mut db, path, metadata);
    }
    drop(db);
    let category = s.json(&["--category", "rust"]);
    let paths: Vec<_> = category
        .as_array()
        .unwrap()
        .iter()
        .map(|note| note["Path"].as_str().unwrap())
        .collect();
    assert_eq!(
        paths,
        [
            "glossary/rust/archive-blocked.md",
            "glossary/rust/other.md",
            "glossary/rust/archive-term.md"
        ]
    );
    let searched = s.json(&["--category", "rust", "--search", "archive"]);
    let paths: Vec<_> = searched
        .as_array()
        .unwrap()
        .iter()
        .map(|note| note["Path"].as_str().unwrap())
        .collect();
    assert_eq!(
        paths,
        [
            "glossary/rust/archive-blocked.md",
            "glossary/rust/archive-term.md"
        ]
    );
    assert_eq!(
        ids(&s.json(&[
            "--category",
            "rust",
            "--search",
            "archive",
            "--status",
            "ready",
            "--app",
            "mind-weaver",
            "--tags",
            "x,y"
        ])),
        vec![target]
    );
    assert_eq!(
        ids(&s.json(&[
            "--domain",
            "glossary",
            "--category",
            "rust",
            "--search",
            "archive",
            "--status",
            "ready"
        ])),
        vec![target]
    );
    s.reject(&["--domain", "ticket", "--category", "rust"]);
    s.reject(&[
        "--domain",
        "ticket",
        "--category",
        "rust",
        "--search",
        "archive",
    ]);
}

#[test]
fn every_query_mode_leaves_missing_database_and_parents_absent() {
    let s = Sandbox::new();
    for args in [
        vec![],
        vec!["--id", "1"],
        vec!["--uid", "missing"],
        vec!["--search", "archive"],
        vec!["--tags", "x,y"],
        vec!["--domain", "ticket"],
        vec!["--status", "ready"],
        vec!["--app", "mind-weaver"],
        vec!["--category", "rust"],
        vec!["--format", "text"],
    ] {
        s.reject(&args);
        assert!(!s.root.path().join("cwd/absent").exists(), "{args:?}");
        assert!(!s.root.path().join("cwd/notes").exists(), "{args:?}");
    }
}

#[test]
fn reads_preserve_schema_and_index_bytes_without_schema_repair() {
    let s = Sandbox::new();
    let mut db = s.db();
    let id = insert(
        &mut db,
        "glossary/rust/archive.md",
        "domains: [glossary]\nstatus: ready\napps: [mind-weaver]\ntags: [x]",
    );
    db.replace_registry(
        &[RegisteredNoteId {
            note_id: Some(id),
            uid: "readonly".into(),
            path: "glossary/rust/archive.md".into(),
            is_hub: false,
        }],
        &[],
    )
    .unwrap();
    // A writable initializer would recreate this unrelated view while applying schema.sql.
    db.connection()
        .execute_batch("DROP VIEW group_subgroups;")
        .unwrap();
    drop(db);
    let before = fs::read(s.path()).unwrap();
    for args in [
        vec![],
        vec!["--id", "1"],
        vec!["--uid", "readonly"],
        vec!["--search", "archive"],
        vec!["--tags", "x"],
        vec!["--domain", "glossary"],
        vec!["--status", "ready"],
        vec!["--app", "mind-weaver"],
        vec!["--category", "rust"],
    ] {
        s.json(&args);
        assert_eq!(fs::read(s.path()).unwrap(), before, "{args:?}");
    }
    let db = NoteDb::open_read_only(s.path()).unwrap();
    let views: i64 = db
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM sqlite_schema WHERE name = 'group_subgroups'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(views, 0);
}

#[test]
fn stale_index_is_authoritative_and_live_files_are_not_refreshed_or_registered() {
    let s = Sandbox::new();
    let mut db = s.db();
    let id = insert(
        &mut db,
        "tickets/archive-stale.md",
        "domains: [ticket]\nstatus: ready\napps: [mind-weaver]\ntags: [x]",
    );
    drop(db);
    let notes = s.root.path().join("cwd/notes/tickets");
    fs::create_dir_all(&notes).unwrap();
    fs::write(
        notes.join("archive-stale.md"),
        "---\ndomains: [ticket]\nstatus: done\napps: [other]\ntags: [y]\n---\nLIVE FILE BODY\n",
    )
    .unwrap();
    fs::write(notes.join("archive-unindexed.md"), "---\ndomains: [ticket]\nstatus: ready\napps: [mind-weaver]\ntags: [x]\n---\nUNINDEXED BODY\n").unwrap();
    let args = [
        "--domain",
        "ticket",
        "--status",
        "ready",
        "--app",
        "mind-weaver",
        "--tags",
        "x",
        "--search",
        "archive",
    ];
    let value = s.json(&args);
    assert_eq!(ids(&value), vec![id]);
    assert!(
        value[0]["Content"]
            .as_str()
            .unwrap()
            .contains("Indexed body.")
    );
    assert!(!value.to_string().contains("LIVE FILE BODY"));
    assert_eq!(s.json(&["--status", "done"]), json!([]));
    fs::remove_file(notes.join("archive-stale.md")).unwrap();
    assert_eq!(s.json(&args), value);
}

#[test]
fn empty_initialized_index_returns_a_json_array() {
    let s = Sandbox::new();
    drop(s.db());
    assert_eq!(s.json(&[]), json!([]));
    assert_eq!(
        s.json(&["--format", "json", "--search", "archive"]),
        json!([])
    );
}
