use std::{collections::BTreeSet, fs, path::Path};

use mw_db::NoteDb;
use mw_notes::tickets::{ArchiveContext, archive_all};

fn write(root: &Path, path: &str, content: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn ticket(id: &str, body: &str) -> String {
    format!(
        "---\nid: {id}\ndomains: [ticket]\nstatus: done\ncompleted_at: 2026-01-02\n---\n# Ticket\n\n{body}\n"
    )
}

fn graph_edges(root: &Path) -> BTreeSet<(String, String, String)> {
    fn ingest(db: &mut NoteDb, root: &Path, dir: &Path) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.file_name().unwrap() == ".mw" {
                continue;
            }
            if path.is_dir() {
                ingest(db, root, &path);
            } else if path.extension().is_some_and(|e| e == "md") {
                let relative = path.strip_prefix(root).unwrap().to_str().unwrap();
                let parsed = mw_notes::parse_note(&fs::read_to_string(&path).unwrap(), relative);
                let id = db.upsert_parsed_note(relative, &parsed).unwrap();
                if let Some(uid) = parsed.meta.get("id") {
                    db.connection().execute(
                        "INSERT INTO note_ids (note_id, note_uid, path, is_hub) VALUES (?1, ?2, ?3, ?4)",
                        (id, uid, relative, path.file_name().unwrap() == "hub.md"),
                    ).unwrap();
                }
            }
        }
    }
    let mut db = NoteDb::open(":memory:", None).unwrap();
    ingest(&mut db, root, root);
    let graph = db.query_graph("", "", 1, 250).unwrap();
    graph
        .edges
        .iter()
        .map(|edge| {
            let path = |id: &str| {
                graph
                    .nodes
                    .iter()
                    .find(|node| node.id == id)
                    .unwrap()
                    .path
                    .clone()
            };
            (path(&edge.source), path(&edge.target), edge.label.clone())
        })
        .collect()
}

#[test]
fn archived_uid_repaired_paths_and_encoded_navigation_keep_graph_edges() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let source = "project/ticket one.md";
    let dependency = "project/雪#?%.md";
    write(root, "project/hub.md", "---\nid: Project\n---\n# Project\n");
    write(
        root,
        source,
        &ticket(
            "ARC-1",
            "[Dependency](ARC-2)\n[Angle](<ARC-2>)\n[Path](%E9%9B%AA%23%3F%25.md)\n[Literal](literal%2520one.md)",
        ),
    );
    write(
        root,
        dependency,
        &ticket("ARC-2", "[Back](ticket%20one.md)"),
    );
    write(
        root,
        "project/literal%20one.md",
        "---\nid: Literal\n---\n# Literal\n",
    );
    write(
        root,
        "project/literal one.md",
        "---\nid: Spaced\n---\n# Spaced\n",
    );
    let before = graph_edges(root);
    assert!(before.contains(&(source.into(), dependency.into(), "Dependency".into())));
    assert!(before.contains(&(source.into(), dependency.into(), "Path".into())));
    assert!(before.contains(&(
        source.into(),
        "project/literal%20one.md".into(),
        "Literal".into()
    )));
    let context = ArchiveContext::new(root, &root.join("dashboard.md")).unwrap();
    let result = archive_all(&context, "archive").unwrap();
    assert_eq!(result.archived.len(), 2);
    let moved = "archive/y2026/completed-tickets/ticket one.md";
    let moved_dependency = "archive/y2026/completed-tickets/雪#?%.md";
    let content = fs::read_to_string(root.join(moved)).unwrap();
    assert!(content.contains("[Dependency](ARC-2)"));
    let after = graph_edges(root);
    for label in ["Dependency", "Angle", "Path"] {
        assert!(
            after.contains(&(moved.into(), moved_dependency.into(), label.into())),
            "{after:#?}"
        );
    }
    assert!(after.contains(&(moved_dependency.into(), moved.into(), "Back".into())));
    assert!(after.contains(&(
        moved.into(),
        "project/literal%20one.md".into(),
        "Literal".into()
    )));
    // Both generated ticket destinations must resolve, including spaces, UTF-8,
    // literal percent, and encoded URI suffix characters in their basenames.
    for target in [moved, moved_dependency] {
        assert!(
            after.iter().any(
                |(from, to, _)| from == "archive/y2026/completed-tickets/hub.md" && to == target
            ),
            "{after:#?}"
        );
    }
}

#[test]
fn markdown_uid_path_shadows_refuse_before_moving_notes() {
    for shadow in [
        "project/ARC-2.md",
        "project/ARC-2/hub.md",
        "archive/y2026/completed-tickets/ARC-2.md",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        write(root, "project/hub.md", "---\nid: Project\n---\n# Project\n");
        let original = ticket("ARC-1", "[Dependency](ARC-2)");
        write(root, "project/ticket.md", &original);
        write(
            root,
            "project/dependency.md",
            "---\nid: ARC-2\n---\n# Dependency\n",
        );
        write(root, shadow, "---\nid: Shadow\n---\n# Shadow\n");
        let context = ArchiveContext::new(root, &root.join("dashboard.md")).unwrap();
        let error = archive_all(&context, "archive").unwrap_err();
        assert!(
            error.to_string().contains("ID/path shadow"),
            "{shadow}: {error}"
        );
        assert_eq!(
            fs::read_to_string(root.join("project/ticket.md")).unwrap(),
            original
        );
        assert!(
            !root
                .join("archive/y2026/completed-tickets/ticket.md")
                .exists()
        );
        assert!(!root.join(".mw").exists());
    }
}

#[test]
fn image_assets_and_existing_note_paths_keep_filesystem_destinations() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write(root, "project/hub.md", "---\nid: Project\n---\n# Project\n");
    write(root, "project/result.png", "evidence bytes\n");
    write(
        root,
        "project/uid-owner.md",
        "---\nid: result.png\n---\n# Not the evidence\n",
    );
    write(
        root,
        "project/spec.md",
        "---\nid: spec.md\n---\n# Specification\n",
    );
    write(
        root,
        "project/ticket.md",
        &ticket(
            "ARC-1",
            "![Evidence](result.png)\n![Angle](<result.png>)\n![Reference][e]\n\n[e]: result.png\n\n[Spec](spec.md)",
        ),
    );
    let context = ArchiveContext::new(root, &root.join("dashboard.md")).unwrap();
    archive_all(&context, "archive").unwrap();
    let moved = "archive/y2026/completed-tickets/ticket.md";
    let content = fs::read_to_string(root.join(moved)).unwrap();
    for (start, end) in [("![Evidence](", ")"), ("![Angle](<", ">)"), ("[e]: ", "\n")] {
        let destination = content
            .split_once(start)
            .unwrap()
            .1
            .split_once(end)
            .unwrap()
            .0;
        let actual = root
            .join(Path::new(moved).parent().unwrap())
            .join(destination)
            .canonicalize()
            .unwrap();
        assert_eq!(
            actual,
            root.join("project/result.png").canonicalize().unwrap()
        );
        assert_eq!(fs::read(actual).unwrap(), b"evidence bytes\n");
    }
    let parsed = mw_notes::parse_note(&content, moved);
    let spec = parsed
        .links
        .iter()
        .find(|link| link.label == "Spec")
        .unwrap();
    assert_ne!(
        spec.target, "spec.md",
        "must not switch from path lookup to UID fallback"
    );
    assert_eq!(
        root.join(&spec.resolved_path).canonicalize().unwrap(),
        root.join("project/spec.md").canonicalize().unwrap()
    );
    assert!(graph_edges(root).contains(&(moved.into(), "project/spec.md".into(), "Spec".into())));
}

#[test]
fn absolute_dot_aliases_refuse_before_source_removal_or_any_writes() {
    for (encoded, above_root) in [(false, false), (true, false), (false, true), (true, true)] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        write(root, "project/hub.md", "---\nid: Project\n---\n# Project\n");
        let original = ticket("ARC-1", "Ticket body");
        write(root, "project/ticket.md", &original);
        fs::create_dir(root.join("project/sub")).unwrap();
        let absolute = if above_root {
            Path::new("/../").join(root.strip_prefix("/").unwrap())
        } else {
            root.to_path_buf()
        }
        .join("project/sub/../ticket.md");
        assert_eq!(
            absolute.canonicalize().unwrap(),
            root.join("project/ticket.md").canonicalize().unwrap()
        );
        let destination = if encoded {
            absolute.to_str().unwrap().replace('/', "%2F")
        } else {
            absolute.to_str().unwrap().to_owned()
        };
        let incoming = format!("# Incoming\n\n[Ticket]({destination})\n");
        write(root, "README.md", &incoming);
        let context = ArchiveContext::new(root, &root.join("dashboard.md")).unwrap();
        let error = archive_all(&context, "archive").unwrap_err();
        assert!(
            error.to_string().contains("proven vault mapping"),
            "{error}"
        );
        assert_eq!(
            fs::read_to_string(root.join("project/ticket.md")).unwrap(),
            original
        );
        assert_eq!(
            fs::read_to_string(root.join("README.md")).unwrap(),
            incoming
        );
        assert!(!root.join("archive").exists());
        assert!(!root.join(".mw").exists());
    }
}

#[test]
fn moved_images_unescape_before_one_uri_decode_and_reach_original_assets() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write(root, "project/hub.md", "---\nid: Project\n---\n# Project\n");
    write(root, "project/a b.png", "spaced evidence\n");
    write(root, "project/a%20b.png", "literal percent evidence\n");
    write(
        root,
        "project/ticket.md",
        &ticket(
            "ARC-1",
            r"![Space](a\%20b.png)
![Literal](a\%2520b.png)",
        ),
    );
    let context = ArchiveContext::new(root, &root.join("dashboard.md")).unwrap();
    archive_all(&context, "archive").unwrap();
    let moved = "archive/y2026/completed-tickets/ticket.md";
    let content = fs::read_to_string(root.join(moved)).unwrap();
    for (label, encoded, original, evidence) in [
        ("Space", "a%20b.png", "project/a b.png", "spaced evidence\n"),
        (
            "Literal",
            "a%2520b.png",
            "project/a%20b.png",
            "literal percent evidence\n",
        ),
    ] {
        let start = format!("![{label}](");
        let destination = content
            .split_once(start.as_str())
            .unwrap()
            .1
            .split_once(')')
            .unwrap()
            .0;
        assert_eq!(destination, format!("../../../project/{encoded}"));
        let resolved = mw_notes::resolve_markdown_local_link(destination, moved);
        let actual = root.join(resolved).canonicalize().unwrap();
        assert_eq!(actual, root.join(original).canonicalize().unwrap());
        assert_eq!(fs::read_to_string(actual).unwrap(), evidence);
    }
}
