use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
};

use serde_json::{Value, json};

const DEFAULT_ROOT: &str = "introspection/life-log";
const NAVIGATION: &str = "<!-- mw-ticket-archive-navigation:v1 -->";

struct Sandbox {
    root: PathBuf,
}

fn snapshot(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    fn visit(root: &Path, dir: &Path, result: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let relative = path.strip_prefix(root).unwrap().to_owned();
            let metadata = fs::symlink_metadata(&path).unwrap();
            if metadata.file_type().is_symlink() {
                result.insert(
                    relative,
                    Some(
                        fs::read_link(path)
                            .unwrap()
                            .as_os_str()
                            .as_encoded_bytes()
                            .to_vec(),
                    ),
                );
            } else if metadata.is_dir() {
                result.insert(relative, None);
                visit(root, &path, result);
            } else {
                result.insert(relative, Some(fs::read(path).unwrap()));
            }
        }
    }
    let mut result = BTreeMap::new();
    visit(root, root, &mut result);
    result
}

fn note_snapshot(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    snapshot(root)
        .into_iter()
        .filter(|(path, _)| !path.starts_with(".mw"))
        .collect()
}

fn successful_output(output: &Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn summary(output: Output) -> Value {
    successful_output(&output);
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        result
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        [
            "archived",
            "index_refresh_required",
            "resumed_operations",
            "skipped",
            "version",
        ]
    );
    assert_eq!(result["version"], 1);
    assert!(result["resumed_operations"].is_u64());
    assert!(result["index_refresh_required"].is_boolean());
    for moved in result["archived"].as_array().unwrap() {
        assert_eq!(
            moved
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            [
                "completed_at",
                "destination",
                "project_hub",
                "source",
                "ticket_id",
            ]
        );
    }
    for skipped in result["skipped"].as_array().unwrap() {
        assert_eq!(
            skipped
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["path", "reason", "ticket_id"]
        );
        assert!(skipped["path"].is_string());
        assert!(skipped["ticket_id"].is_null() || skipped["ticket_id"].is_string());
        assert!(!skipped["reason"].as_str().unwrap().trim().is_empty());
    }
    assert!(!String::from_utf8_lossy(&output.stdout).contains("PRIVATE_TICKET_BODY"));
    result
}

fn failure(output: Output) {
    assert!(!output.status.success());
    assert!(
        output.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(!output.stderr.is_empty());
}

impl Sandbox {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!(
                "mw-ticket-cli-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
        fs::create_dir(&root).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        }
        for dir in ["home", "notes/project/evidence", "outside"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(
            root.join("outside/notes.db"),
            b"not SQLite: untouched sentinel",
        )
        .unwrap();
        fs::write(root.join("outside/commands.db"), b"commands untouched").unwrap();
        let s = Self { root };
        s.config(None);
        s.note(
            "project/hub.md",
            "---\nid: project-hub\n---\n# Project\n\nAuthored context.\n\n[Ticket](ticket.md)\n",
        );
        s.note("project/evidence/result.txt", "evidence stays here\n");
        s.note(
            "project/ticket.md",
            &Self::ticket("ARC-0001", "2000-02-29", "done"),
        );
        s.note("README.md", "# Reader\n\n[Inbound](project/ticket.md)\n");
        s
    }

    fn config(&self, archive_root: Option<&str>) {
        let archive = archive_root
            .map(|path| format!("ticket_archive_root = {}\n", json!(path)))
            .unwrap_or_default();
        fs::write(self.root.join("config.toml"), format!(
            "notes_dir = {}\ndashboard_path = {}\ndb_path = {}\ncommands_db_path = {}\n{archive}[hive_sync]\nenabled = true\ntoken_command = {}\n",
            json!(self.root.join("notes")), json!(self.root.join("notes/dashboard.md")),
            json!(self.root.join("outside/notes.db")), json!(self.root.join("outside/commands.db")),
            json!(format!("/usr/bin/touch {}", self.root.join("provider-invoked").display()))
        )).unwrap();
    }

    fn ticket(id: &str, date: &str, status: &str) -> String {
        format!(
            "---\nid: {id}\ndomains: [ticket]\nstatus: {status}\napps: [mind-weaver, darkness]\nparent: ARC-0000\ndepends_on: [ARC-0000]\ncompleted_at: {date}\n---\n# Ticket\n\n## Summary\nPRIVATE_TICKET_BODY\n\n## Acceptance Criteria\n- Works.\n\n## Dependencies\nNone.\n\n## Verification\n[Evidence](evidence/result.txt)\n\n## Implementation Notes\n[Project](hub.md)\n\n`[Example](ticket.md)`\n"
        )
    }

    fn note(&self, path: &str, text: &str) {
        let path = self.root.join("notes").join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn read(&self, path: &str) -> String {
        fs::read_to_string(self.root.join("notes").join(path)).unwrap()
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_mw"));
        command
            .args(["tickets", "archive"])
            .args(args)
            .env_clear()
            .env("HOME", self.root.join("home"))
            .env("XDG_CONFIG_HOME", self.root.join("home/config"))
            .env("XDG_DATA_HOME", self.root.join("home/data"))
            .env("XDG_STATE_HOME", self.root.join("home/state"))
            .env("MW_CONFIG", self.root.join("config.toml"))
            .current_dir(&self.root)
            .stdin(Stdio::null());
        command
    }

    fn archive(&self) -> Value {
        summary(self.command(&["--json"]).output().unwrap())
    }

    fn unchanged_notes_failure(&self, args: &[&str]) {
        let before = note_snapshot(&self.root.join("notes"));
        failure(self.command(args).output().unwrap());
        assert_eq!(note_snapshot(&self.root.join("notes")), before);
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        assert_eq!(
            fs::read(self.root.join("outside/notes.db")).unwrap(),
            b"not SQLite: untouched sentinel"
        );
        assert_eq!(
            fs::read(self.root.join("outside/commands.db")).unwrap(),
            b"commands untouched"
        );
        assert!(!self.root.join("provider-invoked").exists());
        fs::remove_dir_all(&self.root).unwrap();
    }
}

#[test]
fn relative_dashboard_paths_protect_the_same_file_as_config_json() {
    for relative_notes_root in [false, true] {
        for environment_override in [false, true] {
            let s = Sandbox::new();
            let config_path = s.root.join("config.toml");
            let mut config = fs::read_to_string(&config_path).unwrap();
            if relative_notes_root {
                config = config.replace(
                    &format!("notes_dir = {}", json!(s.root.join("notes"))),
                    "notes_dir = \"notes\"",
                );
            }
            if !environment_override {
                config = config.replace(
                    &format!(
                        "dashboard_path = {}",
                        json!(s.root.join("notes/dashboard.md"))
                    ),
                    "dashboard_path = \"notes/dashboard.md\"",
                );
            }
            fs::write(config_path, config).unwrap();
            s.note(
                "dashboard.md",
                "# Dashboard\n\n[Ticket](project/ticket.md)\n",
            );
            let before = snapshot(&s.root.join("notes"));
            let mut command = s.command(&["--json"]);
            if environment_override {
                command.env("DASHBOARD_PATH", "notes/dashboard.md");
            }
            let output = command.output().unwrap();
            assert!(
                String::from_utf8_lossy(&output.stderr)
                    .contains("protected dashboard/task note: dashboard.md"),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            failure(output);
            assert_eq!(snapshot(&s.root.join("notes")), before);
        }
    }
}

#[test]
fn relative_external_dashboard_does_not_protect_an_unrelated_vault_note() {
    let s = Sandbox::new();
    let external = s.root.join("outside/dashboard.md");
    fs::write(&external, "# External dashboard\n").unwrap();
    s.note(
        "outside/dashboard.md",
        "# Ordinary note\n\n[Ticket](../project/ticket.md)\n",
    );
    let result = summary(
        s.command(&["--json"])
            .env("DASHBOARD_PATH", "outside/dashboard.md")
            .output()
            .unwrap(),
    );
    assert_eq!(result["archived"].as_array().unwrap().len(), 1);
    assert!(
        s.read("outside/dashboard.md")
            .contains("completed-tickets/ticket.md")
    );
    assert_eq!(
        fs::read_to_string(external).unwrap(),
        "# External dashboard\n"
    );
}

#[test]
fn direct_archive_preserves_all_terminal_statuses_metadata_and_repairs_navigation() {
    let s = Sandbox::new();
    s.note(
        "introspection/life-log/hub.md",
        "---\nid: life-log\n---\n# Life log\n\nAuthored archive context.\n",
    );
    let originals = [
        ("ticket.md", "ARC-0001", "2000-02-29", "' DoNe '", "2000"),
        ("second.md", "ARC-0002", "2001-01-01", "CoMpLeTeD", "2001"),
        ("third.md", "ARC-0003", "2000-12-31", "' CLOSED '", "2000"),
    ];
    for (name, id, date, status, _) in originals {
        let mut content = Sandbox::ticket(id, date, status);
        if name == "ticket.md" {
            content.push_str("\n[Second](second.md)\n");
        }
        if name == "second.md" {
            content.push_str("\n[First](ticket.md)\n");
        }
        s.note(&format!("project/{name}"), &content);
    }
    let result = s.archive();
    assert_eq!(result["archived"].as_array().unwrap().len(), 3);
    assert_eq!(result["resumed_operations"], 0);
    assert_eq!(result["index_refresh_required"], true);
    for (name, id, date, status, year) in originals {
        let destination = format!("{DEFAULT_ROOT}/y{year}/completed-tickets/{name}");
        let archived = s.read(&destination);
        assert_eq!(
            archived.split("---").nth(1),
            Sandbox::ticket(id, date, status).split("---").nth(1)
        );
        assert!(!s.root.join("notes/project").join(name).exists());
        assert!(archived.contains("../../../../project/evidence/result.txt"));
        assert!(archived.contains("../../../../project/hub.md"));
        assert!(archived.contains("`[Example](ticket.md)`"));
        let moved = result["archived"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["ticket_id"] == id)
            .unwrap();
        assert_eq!(moved["completed_at"], date);
        assert_eq!(moved["destination"], destination);
        assert_eq!(moved["project_hub"], "project/hub.md");
    }
    assert!(
        s.read(&format!("{DEFAULT_ROOT}/y2000/completed-tickets/ticket.md"))
            .contains("../../y2001/completed-tickets/second.md")
    );
    assert!(
        s.read(&format!("{DEFAULT_ROOT}/y2001/completed-tickets/second.md"))
            .contains("../../y2000/completed-tickets/ticket.md")
    );
    assert!(
        s.read("README.md")
            .contains(&format!("{DEFAULT_ROOT}/y2000/completed-tickets/ticket.md"))
    );
    let project = s.read("project/hub.md");
    assert!(project.contains("Authored context."));
    assert!(project.contains(&format!("../{DEFAULT_ROOT}/y2000/hub.md")));
    for year in ["2000", "2001"] {
        let hub = s.read(&format!("{DEFAULT_ROOT}/y{year}/hub.md"));
        assert!(hub.contains(NAVIGATION));
        assert!(hub.contains("../../../project/hub.md"));
        assert!(hub.contains("completed-tickets/hub.md"));
        let collection = s.read(&format!("{DEFAULT_ROOT}/y{year}/completed-tickets/hub.md"));
        assert!(collection.contains(NAVIGATION));
        assert!(collection.contains("../hub.md"));
    }
    assert_eq!(
        s.read("project/evidence/result.txt"),
        "evidence stays here\n"
    );
    assert!(
        s.read("introspection/life-log/hub.md")
            .contains("Authored archive context.")
    );
    let before = snapshot(&s.root);
    let repeated = s.archive();
    assert!(repeated["archived"].as_array().unwrap().is_empty());
    assert_eq!(repeated["index_refresh_required"], false);
    assert_eq!(snapshot(&s.root), before);
}

#[test]
fn human_default_is_brief_and_includes_archived_count_and_skip_reasons() {
    let s = Sandbox::new();
    s.note(
        "project/undated.md",
        &Sandbox::ticket("ARC-0002", "2000-01-01", "closed")
            .replace("completed_at: 2000-01-01\n", ""),
    );
    let output = s.command(&[]).output().unwrap();
    successful_output(&output);
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(serde_json::from_str::<Value>(&text).is_err());
    assert!(text.to_lowercase().contains("archiv"));
    assert!(text.contains('1'));
    assert!(text.contains("undated.md") || text.contains("ARC-0002"));
    assert!(text.contains("completed_at") || text.to_lowercase().contains("date"));
    assert!(!text.contains("PRIVATE_TICKET_BODY"));
    assert!(text.len() < 4096);
}

#[test]
fn no_eligible_work_and_date_only_skips_have_no_filesystem_effects() {
    let s = Sandbox::new();
    for status in ["backlog", "ready", "in-progress", "cancelled"] {
        s.note(
            "project/ticket.md",
            &Sandbox::ticket("ARC-0001", "2000-02-29", status),
        );
        let before = snapshot(&s.root);
        let result = s.archive();
        assert!(result["archived"].as_array().unwrap().is_empty());
        assert_eq!(result["index_refresh_required"], false);
        assert_eq!(snapshot(&s.root), before);
    }
    for date in [
        "",
        "2001-02-29",
        "0000-01-01",
        "10000-01-01",
        "2000-02-30",
        "2000-2-29",
        "2000-02-29T00:00:00Z",
        "2000-02-29+01:00",
        "20000229",
    ] {
        let mut content = Sandbox::ticket("ARC-0001", date, "done");
        if date.is_empty() {
            content = content.replace("completed_at: \n", "");
        }
        s.note("project/ticket.md", &content);
        let before = snapshot(&s.root);
        let result = s.archive();
        assert!(result["archived"].as_array().unwrap().is_empty(), "{date}");
        let skip = result["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .find(|skip| skip["path"] == "project/ticket.md")
            .unwrap();
        assert_eq!(skip["ticket_id"], "ARC-0001");
        let reason = skip["reason"].as_str().unwrap().to_lowercase();
        assert!(
            reason.contains("date") || reason.contains("completed_at"),
            "{reason}"
        );
        assert_eq!(result["index_refresh_required"], false);
        assert_eq!(snapshot(&s.root), before, "{date}");
        assert!(!s.root.join("notes/.mw").exists());
        assert!(!s.root.join("notes/introspection").exists());
    }
}

#[test]
fn invalid_or_missing_dates_are_skipped_without_blocking_valid_work() {
    let s = Sandbox::new();
    for (name, id, date) in [
        ("undated", "ARC-0002", ""),
        ("invalid", "ARC-0003", "2001-02-29"),
        ("numeric", "ARC-0004", "20000229"),
    ] {
        let mut content = Sandbox::ticket(id, date, "closed");
        if date.is_empty() {
            content = content.replace("completed_at: \n", "");
        }
        s.note(&format!("project/{name}.md"), &content);
    }
    let before = [
        s.read("project/undated.md"),
        s.read("project/invalid.md"),
        s.read("project/numeric.md"),
    ];
    let result = s.archive();
    assert_eq!(result["archived"].as_array().unwrap().len(), 1);
    for (index, name) in ["undated", "invalid", "numeric"].iter().enumerate() {
        let path = format!("project/{name}.md");
        assert_eq!(s.read(&path), before[index]);
        assert!(
            result["skipped"]
                .as_array()
                .unwrap()
                .iter()
                .any(|skip| skip["path"] == path)
        );
    }
}

#[test]
fn missing_id_mixed_task_and_structural_sources_are_skipped() {
    let s = Sandbox::new();
    s.note(
        "project/no-id.md",
        &Sandbox::ticket("ARC-NONE", "2000-02-29", "done").replace("id: ARC-NONE\n", ""),
    );
    s.note(
        "project/mixed.md",
        &Sandbox::ticket("ARC-MIXED", "2000-02-29", "done")
            .replace("domains: [ticket]", "domains: [ticket, task]"),
    );
    s.note(
        "project/README.md",
        &Sandbox::ticket("ARC-README", "2000-02-29", "done"),
    );
    s.note(
        "project/structural/hub.md",
        &Sandbox::ticket("ARC-HUB", "2000-02-29", "done"),
    );
    let before = [
        s.read("project/no-id.md"),
        s.read("project/mixed.md"),
        s.read("project/README.md"),
        s.read("project/structural/hub.md"),
    ];
    let result = s.archive();
    assert_eq!(result["archived"].as_array().unwrap().len(), 1);
    for (index, path) in [
        "project/no-id.md",
        "project/mixed.md",
        "project/README.md",
        "project/structural/hub.md",
    ]
    .iter()
    .enumerate()
    {
        let skip = result["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .find(|skip| skip["path"] == *path)
            .unwrap();
        if index == 0 {
            assert!(skip["ticket_id"].is_null());
        }
        assert_eq!(s.read(path), before[index]);
    }
}

#[test]
fn root_default_config_environment_and_flag_precedence_create_missing_directories() {
    for (configured, environment, flag, expected) in [
        (None, None, None, DEFAULT_ROOT),
        (Some("configured/deep"), None, None, "configured/deep"),
        (
            Some("configured/deep"),
            Some("environment/deep"),
            None,
            "environment/deep",
        ),
        (
            Some("configured/deep"),
            Some("environment/deep"),
            Some("flag/deep"),
            "flag/deep",
        ),
    ] {
        let s = Sandbox::new();
        s.config(configured);
        let config_before = fs::read(s.root.join("config.toml")).unwrap();
        let args = flag
            .map(|path| vec!["--json", "--archive-root", path])
            .unwrap_or_else(|| vec!["--json"]);
        let mut command = s.command(&args);
        if let Some(path) = environment {
            command.env("MW_TICKET_ARCHIVE_ROOT", path);
        }
        let result = summary(command.output().unwrap());
        assert_eq!(
            result["archived"][0]["destination"],
            format!("{expected}/y2000/completed-tickets/ticket.md")
        );
        assert!(
            s.root
                .join("notes")
                .join(expected)
                .join("y2000/completed-tickets/ticket.md")
                .is_file()
        );
        assert_eq!(fs::read(s.root.join("config.toml")).unwrap(), config_before);
        for unused in ["configured", "environment", "flag"] {
            if !expected.starts_with(unused) {
                assert!(!s.root.join("notes").join(unused).exists());
            }
        }
    }
}

#[test]
fn invalid_file_and_traversal_roots_cannot_mutate_notes() {
    let s = Sandbox::new();
    s.note("blocked", "ordinary file\n");
    for root in [
        "blocked",
        "blocked/child",
        "../outside",
        "project/../../outside",
        "/tmp",
        ".mw/archive",
    ] {
        s.unchanged_notes_failure(&["--archive-root", root, "--json"]);
    }
}

#[cfg(unix)]
#[test]
fn symlink_archive_root_or_prefix_cannot_mutate_notes_or_outside_target() {
    use std::os::unix::fs::symlink;
    let s = Sandbox::new();
    symlink(s.root.join("outside"), s.root.join("notes/alias")).unwrap();
    let outside = snapshot(&s.root.join("outside"));
    for root in ["alias", "alias/child"] {
        s.unchanged_notes_failure(&["--archive-root", root, "--json"]);
        assert_eq!(snapshot(&s.root.join("outside")), outside);
    }
}

#[test]
fn removed_staged_commands_and_selector_flags_fail_before_configuration_or_effects() {
    let s = Sandbox::new();
    fs::write(
        s.root.join("config.toml"),
        "deliberately malformed config\n",
    )
    .unwrap();
    for args in [
        vec!["plan"],
        vec!["commit"],
        vec!["inspect"],
        vec!["recover"],
        vec!["--plan", "-"],
        vec!["--inspection", "-"],
        vec!["--id", "ARC-0001"],
        vec!["--all-done"],
        vec!["--dry-run"],
        vec!["--archive-root"],
    ] {
        let before = snapshot(&s.root);
        let output = s.command(&args).output().unwrap();
        assert!(!String::from_utf8_lossy(&output.stderr).contains("parse config"));
        failure(output);
        assert_eq!(snapshot(&s.root), before);
    }
}

#[test]
fn more_than_thirty_two_eligible_tickets_are_archived_in_internal_batches() {
    let s = Sandbox::new();
    for index in 2..=35 {
        s.note(
            &format!("project/ticket-{index:03}.md"),
            &Sandbox::ticket(&format!("ARC-{index:04}"), "2000-02-29", "done"),
        );
    }
    let result = s.archive();
    assert_eq!(result["archived"].as_array().unwrap().len(), 35);
    for moved in result["archived"].as_array().unwrap() {
        assert!(
            !s.root
                .join("notes")
                .join(moved["source"].as_str().unwrap())
                .exists()
        );
        assert!(
            s.root
                .join("notes")
                .join(moved["destination"].as_str().unwrap())
                .is_file()
        );
    }
    let before = snapshot(&s.root);
    assert!(s.archive()["archived"].as_array().unwrap().is_empty());
    assert_eq!(snapshot(&s.root), before);
}

#[test]
fn collision_in_later_batch_prevents_every_fresh_note_write() {
    let s = Sandbox::new();
    for index in 2..=34 {
        s.note(
            &format!("project/ticket-{index:03}.md"),
            &Sandbox::ticket(&format!("ARC-{index:04}"), "2000-02-29", "done"),
        );
    }
    s.note(
        "project/z-last/hub.md",
        "---\nid: last-project\n---\n# Last project\n",
    );
    s.note(
        "project/z-last/evidence/result.txt",
        "evidence stays here\n",
    );
    s.note(
        "project/z-last/ticket-034.md",
        &Sandbox::ticket("ARC-9999", "2000-02-29", "done"),
    );
    s.unchanged_notes_failure(&["--json"]);
    assert!(s.root.join("notes/project/ticket.md").is_file());
    assert!(!s.root.join("notes/introspection").exists());
}

#[test]
fn unsafe_metadata_duplicate_ids_protected_links_and_existing_destinations_are_fatal() {
    for case in [
        "metadata",
        "duplicate",
        "task",
        "legacy-task",
        "dashboard",
        "destination",
    ] {
        let s = Sandbox::new();
        match case {
            "metadata" => s.note("project/bad.md", "---\nid: first\nid: second\ndomains: [ticket]\nstatus: done\ncompleted_at: 2000-02-29\n---\n# Bad\n"),
            "duplicate" => s.note("project/duplicate.md", &Sandbox::ticket("ARC-0001", "2000-02-29", "done")),
            "task" => s.note("tasks.md", "---\nid: tasks\ndomains: [task]\n---\n# Tasks\n\n[Ticket](project/ticket.md)\n"),
            "legacy-task" => s.note("tasks.md", "---\nid: tasks\ndomains: [task-index]\n---\n# Tasks\n\n[Ticket](project/ticket.md)\n"),
            "dashboard" => s.note("dashboard.md", "# Dashboard\n\n[Ticket](project/ticket.md)\n"),
            "destination" => s.note("introspection/life-log/y2000/completed-tickets/ticket.md", "---\nid: occupied\n---\n# Occupied\n"),
            _ => unreachable!(),
        }
        s.unchanged_notes_failure(&["--json"]);
    }
}

#[test]
fn subsequent_archives_may_change_shared_hubs_without_invalidating_completed_history() {
    let s = Sandbox::new();
    assert_eq!(s.archive()["archived"].as_array().unwrap().len(), 1);
    let old_ticket = s.read("introspection/life-log/y2000/completed-tickets/ticket.md");
    s.note(
        "project/second.md",
        &Sandbox::ticket("ARC-0002", "2000-03-01", "completed"),
    );
    let second = s.archive();
    assert_eq!(second["archived"].as_array().unwrap().len(), 1);
    assert_eq!(second["archived"][0]["ticket_id"], "ARC-0002");
    assert_eq!(
        s.read("introspection/life-log/y2000/completed-tickets/ticket.md"),
        old_ticket
    );
    let before = snapshot(&s.root);
    let repeated = s.archive();
    assert!(repeated["archived"].as_array().unwrap().is_empty());
    assert_eq!(snapshot(&s.root), before);
}

#[test]
fn restored_source_after_completed_archive_is_never_deleted_or_overwritten() {
    let s = Sandbox::new();
    let source = s.read("project/ticket.md");
    assert_eq!(s.archive()["archived"].as_array().unwrap().len(), 1);
    s.note("project/ticket.md", &source);
    s.unchanged_notes_failure(&["--json"]);
    assert_eq!(s.read("project/ticket.md"), source);
}
