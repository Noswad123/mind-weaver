use super::*;

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    source: PathBuf,
    dashboard: PathBuf,
}
impl Fixture {
    fn new(tasks: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let source = root.join("tasks.md");
        fs::write(&source,format!("---\nid: source\ndomains: [task]\ntask_active: true\ntask_area: Code\n---\n## Todo\n### Do Now\n{tasks}### Inbox\n\n### Blocked\n")).unwrap();
        Self {
            dashboard: root.join("overview.md"),
            source,
            root,
            _dir: dir,
        }
    }
    fn sync(&self) -> io::Result<SyncStats> {
        project(&self.root, &self.dashboard, true, false)
    }
    fn load(&self) -> Dashboard {
        Dashboard::load(&self.root, &self.dashboard).unwrap()
    }
    fn text(&self) -> String {
        fs::read_to_string(&self.dashboard).unwrap()
    }
    fn sidecar(&self) -> PathBuf {
        sidecar_path(&self.dashboard)
    }
    fn todos(&self) -> Vec<TaskIndexTodo> {
        scan_task_snapshots(&self.root).unwrap().0
    }
    fn edit(&self) {
        fs::write(&self.dashboard, self.text().replacen("- [ ]", "- [x]", 1)).unwrap();
    }
    fn interrupt(&self, stage: &'static str, action: impl FnOnce()) {
        HOOK.with(|h| {
            *h.borrow_mut() = Some(Box::new(move |at| {
                if at == stage {
                    panic!("simulated crash")
                }
            }))
        });
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(action));
        HOOK.with(|h| *h.borrow_mut() = None);
        assert!(result.is_err());
    }
}

fn v1_archive_states() -> (&'static str, String) {
    let pending = include_str!("../archive/v1-ledger.md");
    let receipt = pending
        .lines()
        .find_map(|line| {
            line.strip_prefix("<!-- mw-archive-receipt:v1:")
                .and_then(|s| s.strip_suffix(" -->"))
        })
        .unwrap();
    let json = String::from_utf8(decode(receipt).unwrap()).unwrap();
    let completed = pending.replacen(
        receipt,
        &encode(
            json.replacen("\"phase\":\"archiveCopied\"", "\"phase\":\"completed\"", 1)
                .as_bytes(),
        ),
        1,
    );
    (pending, completed)
}

#[test]
fn conversion_archive_guards_survive_both_intents_and_root_only_recovery() {
    for inside in [false, true] {
        for (stage, remove_adjacent) in [
            ("root-publication-prepared", false),
            ("publication-prepared", false),
            ("publication-prepared", true),
        ] {
            let f = Fixture::new("- [ ] First\n");
            fs::write(&f.dashboard, format!("{HEADER}\n")).unwrap();
            f.sync().unwrap();
            let outside = tempfile::tempdir().unwrap();
            let archive = if inside {
                f.root.join("history.md")
            } else {
                fs::canonicalize(outside.path()).unwrap().join("history.md")
            };
            let (pending, completed) = v1_archive_states();
            fs::write(&archive, pending).unwrap();
            assert!(
                archive::ensure_completed_ledger(&archive)
                    .unwrap_err()
                    .to_string()
                    .contains("incomplete archive")
            );
            fs::write(&archive, &completed).unwrap();
            let paths = if inside {
                Vec::new()
            } else {
                vec![archive.clone()]
            };
            let plan =
                DashboardPlan::plan_with_archive_review(&f.root, &f.dashboard, &paths).unwrap();
            assert_eq!(
                plan.external_archive_observations.get(&archive),
                Some(&revision(completed.as_bytes()))
            );
            if inside {
                assert!(!plan.source_observations.contains_key("history.md"));
            }
            let source = fs::read(&f.source).unwrap();
            let markdown = fs::read(&f.dashboard).unwrap();
            f.interrupt(stage, || {
                commit_dashboard(&f.root, &f.dashboard, &plan).unwrap();
            });
            let root_intent = f.root.join(".mw/publication.json");
            let adjacent = f
                .dashboard
                .with_file_name(".overview.md.mw-publication.json");
            let intent_bytes = fs::read(&root_intent).unwrap();
            let intent: serde_json::Value = serde_json::from_slice(&intent_bytes).unwrap();
            assert_eq!(intent["schemaVersion"], "3");
            assert_eq!(
                intent["readOnlyGuards"],
                serde_json::json!([{"path":archive,"beforeRevision":revision(completed.as_bytes())}])
            );
            assert!(intent.get("archivePath").is_none());
            assert!(
                intent["targets"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|t| t["scope"] != "archive" && t["relativePath"] != "history.md")
            );
            if adjacent.exists() {
                assert_eq!(fs::read(&adjacent).unwrap(), intent_bytes);
            }
            if remove_adjacent {
                fs::remove_file(&adjacent).unwrap();
            }
            let local_before = fs::read(&adjacent).ok();
            fs::write(&archive, pending).unwrap();
            let error = publication::recover_dashboard_publication(&f.root, &f.dashboard)
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("read-only guard changed"),
                "{inside}/{stage}: {error}"
            );
            assert_eq!(fs::read(&f.source).unwrap(), source);
            assert_eq!(fs::read(&f.dashboard).unwrap(), markdown);
            assert!(!f.sidecar().exists());
            assert_eq!(fs::read_to_string(&archive).unwrap(), pending);
            assert_eq!(fs::read(&root_intent).unwrap(), intent_bytes);
            assert_eq!(fs::read(&adjacent).ok(), local_before);
            // Only the caller restores the reviewed guard state. Recovery never completes it.
            fs::write(&archive, &completed).unwrap();
            let modified = fs::metadata(&archive).unwrap().modified().unwrap();
            publication::recover_dashboard_publication(&f.root, &f.dashboard).unwrap();
            assert!(f.sidecar().exists());
            assert!(!f.text().contains(HEADER));
            assert_eq!(fs::read_to_string(&archive).unwrap(), completed);
            assert_eq!(
                fs::metadata(&archive).unwrap().modified().unwrap(),
                modified
            );
            assert!(!root_intent.exists());
            assert!(!adjacent.exists());
        }
    }
}

#[test]
fn normal_conversion_rechecks_archive_guards_after_prepublication_hooks() {
    for stage in [
        "before-commit",
        "root-publication-prepared",
        "publication-prepared",
        "publication-before-target",
    ] {
        let f = Fixture::new("- [ ] First\n");
        fs::write(&f.dashboard, format!("{HEADER}\n")).unwrap();
        f.sync().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let archive = fs::canonicalize(outside.path()).unwrap().join("history.md");
        let (pending, completed) = v1_archive_states();
        fs::write(&archive, &completed).unwrap();
        let plan =
            DashboardPlan::plan_with_archive_review(&f.root, &f.dashboard, &[archive.clone()])
                .unwrap();
        let markdown = fs::read(&f.dashboard).unwrap();
        let source = fs::read(&f.source).unwrap();
        let changed = archive.clone();
        HOOK.with(|h| {
            *h.borrow_mut() = Some(Box::new(move |at| {
                if at == stage {
                    fs::write(&changed, pending).unwrap();
                }
            }))
        });
        let result = commit_dashboard(&f.root, &f.dashboard, &plan);
        HOOK.with(|h| *h.borrow_mut() = None);
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("read-only guard changed"),
            "{stage}"
        );
        assert_eq!(fs::read(&f.dashboard).unwrap(), markdown);
        assert_eq!(fs::read(&f.source).unwrap(), source);
        assert!(!f.sidecar().exists());
        assert_eq!(fs::read_to_string(&archive).unwrap(), pending);
    }
}

#[test]
fn absent_defaults_to_human_markdown_and_portable_strict_manifest() {
    let f = Fixture::new(
        "- [ ] First\n  <!-- mw-task:v1:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa -->\n- [x] Second\n",
    );
    let source = fs::read(&f.source).unwrap();
    f.sync().unwrap();
    assert!(
        f.text()
            .contains("## Code\n- [ ] First [[source]]\n- [x] Second [[source]]\n")
    );
    assert!(!f.text().contains("<!--"));
    assert!(!f.text().contains("mw-dashboard"));
    assert_eq!(f.sidecar().file_name().unwrap(), ".overview.md.mw.json");
    let manifest: Manifest = serde_json::from_slice(&fs::read(f.sidecar()).unwrap()).unwrap();
    assert_eq!(
        manifest.rows[0].baseline.task_id,
        "task:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    );
    assert_eq!(manifest.rows[0].baseline.source_revision, revision(&source));
    assert_eq!(manifest.rows[0].baseline.source_path, "tasks.md");
    assert_eq!(manifest.notes_dir, f.root);
    assert_eq!(manifest.dashboard_path, f.dashboard);
    assert_eq!(fs::read(&f.source).unwrap(), source);
    assert_eq!(f.load().rows(false).unwrap().len(), 2);
}

#[test]
fn restoring_a_genuine_old_sidecar_cannot_erase_a_reopen_checkbox_intent() {
    let f = Fixture::new("- [ ] First\n");
    f.sync().unwrap();
    let m0 = fs::read(f.sidecar()).unwrap();
    let token0 = generation_field(extract_frontmatter_prefix(&f.text()).unwrap())
        .unwrap()
        .unwrap();
    f.edit();
    f.sync().unwrap();
    let m1 = fs::read(f.sidecar()).unwrap();
    let markdown1 = f.text();
    let token1 = generation_field(extract_frontmatter_prefix(&markdown1).unwrap())
        .unwrap()
        .unwrap();
    assert_ne!(token0, token1);
    fs::write(
        &f.dashboard,
        markdown1.replacen("- [x] First", "- [ ] First", 1),
    )
    .unwrap();
    fs::write(f.sidecar(), &m0).unwrap();
    let source = fs::read(&f.source).unwrap();
    let markdown = f.text();
    let authentic_old: Manifest = serde_json::from_slice(&m0).unwrap();
    assert_eq!(authentic_old.generation().unwrap(), token0);
    assert!(f.sync().unwrap_err().to_string().contains("generation"));
    assert!(project(&f.root, &f.dashboard, false, false).is_err());
    let task = f.todos().remove(0);
    assert!(set_task_done(&f.root, &f.dashboard, &task.id, &task.source_revision, true).is_err());
    let migration =
        migration::plan_task_migration_with_legacy_dashboard(&f.root, &f.dashboard, true).unwrap();
    assert!(!migration.blockers.is_empty());
    assert_eq!(fs::read(&f.source).unwrap(), source);
    assert_eq!(f.text(), markdown);
    assert_eq!(fs::read(f.sidecar()).unwrap(), m0);
    fs::write(f.sidecar(), &m1).unwrap();
    assert_eq!(f.sync().unwrap().source_writebacks, 1);
    assert!(!f.todos()[0].done);
}

#[test]
fn generation_is_reserved_required_and_deterministic_without_noop_churn() {
    let f = Fixture::new("- [ ] First\n");
    f.sync().unwrap();
    let original = f.text();
    let sidecar = fs::read(f.sidecar()).unwrap();
    let markdown_time = fs::metadata(&f.dashboard).unwrap().modified().unwrap();
    let manifest_time = fs::metadata(f.sidecar()).unwrap().modified().unwrap();
    f.sync().unwrap();
    assert_eq!(f.text(), original);
    assert_eq!(fs::read(f.sidecar()).unwrap(), sidecar);
    assert_eq!(
        fs::metadata(&f.dashboard).unwrap().modified().unwrap(),
        markdown_time
    );
    assert_eq!(
        fs::metadata(f.sidecar()).unwrap().modified().unwrap(),
        manifest_time
    );
    let field = original
        .lines()
        .find(|line| line.starts_with(GENERATION))
        .unwrap();
    for replacement in [
        String::new(),
        format!("{GENERATION}: true"),
        format!("{GENERATION}: \"{}\"", "0".repeat(32)),
        format!("{field}\n{field}"),
    ] {
        let changed = original.replace(field, &replacement);
        fs::write(&f.dashboard, &changed).unwrap();
        let source = fs::read(&f.source).unwrap();
        assert!(f.sync().is_err(), "{replacement}");
        assert_eq!(f.text(), changed);
        assert_eq!(fs::read(&f.source).unwrap(), source);
        assert_eq!(fs::read(f.sidecar()).unwrap(), sidecar);
    }
    let changed = original.replacen("\n---\n", "\ncustom: {preserved: [exact, YAML]}\n---\n", 1);
    fs::write(&f.dashboard, &changed).unwrap();
    f.sync().unwrap();
    assert_eq!(f.text(), changed);
    assert_eq!(fs::read(f.sidecar()).unwrap(), sidecar);
}

#[test]
fn reserved_looking_titles_and_source_ids_roundtrip_through_the_real_loader() {
    for (title, id) in [
        ("Explain <!-- mw-dashboard example -->", "source"),
        ("Use mw-dashboard and mw-dashboard-layout tools", "source"),
        ("First", "source <!-- mw-dashboard example -->"),
        ("First", "source <!-- mw-dashboard:v99 -->"),
    ] {
        let f = Fixture::new(&format!("- [ ] {title}\n"));
        let source = fs::read_to_string(&f.source).unwrap().replacen(
            "id: source",
            &format!("id: '{id}'"),
            1,
        );
        fs::write(&f.source, source).unwrap();
        f.sync().unwrap();
        assert!(!f.load().legacy, "{title} / {id}");
        let rows = f.load().rows(false).unwrap();
        assert_eq!(rows[0].0.text, title);
        assert_eq!(rows[0].0.source_id, id);
        let markdown = f.text();
        f.sync().unwrap();
        assert_eq!(f.text(), markdown);
    }
}

#[test]
fn inline_conversion_requires_external_v1_review_and_observes_only_listed_ledgers() {
    let f = Fixture::new("- [ ] First\n");
    fs::write(&f.dashboard, format!("{HEADER}\n")).unwrap();
    f.sync().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let archive_path = outside.path().join("history.md");
    let pending = include_str!("../archive/v1-ledger.md");
    fs::write(&archive_path, pending).unwrap();
    let markdown = f.text();
    // The root-only preview cannot discover this file and explicitly says so.
    let root_only = plan_dashboard(&f.root, &f.dashboard).unwrap();
    assert!(!root_only.external_v1_archives_reviewed);
    assert!(
        root_only
            .external_v1_archive_policy
            .contains("unlisted external archives cannot be discovered")
    );
    assert!(
        commit_dashboard(&f.root, &f.dashboard, &root_only)
            .unwrap_err()
            .to_string()
            .contains("externalV1ArchivesReviewed")
    );
    assert!(
        plan_dashboard_with_archives(&f.root, &f.dashboard, &[archive_path.clone()], true)
            .unwrap_err()
            .to_string()
            .contains("incomplete")
    );
    assert_eq!(f.text(), markdown);
    assert_eq!(fs::read_to_string(&archive_path).unwrap(), pending);
    assert!(!f.sidecar().exists());
    let receipt = pending
        .lines()
        .find_map(|l| {
            l.strip_prefix("<!-- mw-archive-receipt:v1:")
                .and_then(|s| s.strip_suffix(" -->"))
        })
        .unwrap();
    let json = String::from_utf8(decode(receipt).unwrap()).unwrap();
    let completed = pending.replacen(
        receipt,
        &encode(
            json.replacen("\"phase\":\"archiveCopied\"", "\"phase\":\"completed\"", 1)
                .as_bytes(),
        ),
        1,
    );
    fs::write(&archive_path, &completed).unwrap();
    let plan =
        DashboardPlan::plan_with_archive_review(&f.root, &f.dashboard, &[archive_path.clone()])
            .unwrap();
    fs::write(&archive_path, format!("{completed}external edit\n")).unwrap();
    assert!(commit_dashboard(&f.root, &f.dashboard, &plan).is_err());
    assert_eq!(f.text(), markdown);
    fs::write(&archive_path, &completed).unwrap();
    let result = commit_dashboard(&f.root, &f.dashboard, &plan).unwrap();
    assert_eq!(
        fs::read_to_string(result.backup_path.join("dashboard.bak")).unwrap(),
        markdown
    );
    assert_eq!(fs::read_to_string(&archive_path).unwrap(), completed);
    assert!(f.sidecar().exists());
}

#[test]
fn benign_edits_sync_but_stale_revisions_and_substantive_layout_edits_do_not() {
    let f = Fixture::new("- [ ] First\n- [ ] Second\n");
    f.sync().unwrap();
    let original = f.text();
    // Frontmatter needs its own valid YAML lines; blank lines in the body are benign.
    let body_start = extract_frontmatter_prefix(&original)
        .unwrap()
        .unwrap()
        .len();
    let token = generation_field(extract_frontmatter_prefix(&original).unwrap())
        .unwrap()
        .unwrap();
    let edited = format!(
        "---\r\nid: dashboard\r\ncustom: preserved\r\n{GENERATION}: \"{token}\"\r\ndescription: |\r\n  <!-- mw-dashboard:v99 -->\r\n---\r\n{}",
        original[body_start..].replace('\n', "\r\n\r\n")
    )
    .replacen("- [ ] First", "- [X] First", 1);
    fs::write(&f.dashboard, &edited).unwrap();
    assert_eq!(f.sync().unwrap().source_writebacks, 1);
    assert!(f.text().contains("custom: preserved"));
    assert!(
        fs::read_to_string(&f.source)
            .unwrap()
            .contains("- [x] First")
    );
    let current = f.text();
    for changed in [
        current.replace("First [[source]]", "Changed [[source]]"),
        current.replace("## Code", "## Unknown"),
        current.replace(
            "- [x] First [[source]]\n- [ ] Second [[source]]",
            "- [ ] Second [[source]]\n- [x] First [[source]]",
        ),
        format!("{current}extra prose\n"),
    ] {
        fs::write(&f.dashboard, &changed).unwrap();
        let source = fs::read(&f.source).unwrap();
        assert!(f.sync().is_err());
        assert_eq!(fs::read(&f.source).unwrap(), source);
        assert_eq!(f.text(), changed);
    }
    fs::write(
        &f.dashboard,
        current.replacen("- [ ] Second", "- [x] Second", 1),
    )
    .unwrap();
    let source = format!(
        "{}\nexternal source change\n",
        fs::read_to_string(&f.source).unwrap()
    );
    fs::write(&f.source, &source).unwrap();
    assert!(f.sync().unwrap_err().to_string().contains("stale"));
    assert_eq!(fs::read_to_string(&f.source).unwrap(), source);
}

#[test]
fn duplicates_render_but_pending_edits_never_guess_identity() {
    let f = Fixture::new("- [ ] Same\n- [ ] Same\n");
    f.sync().unwrap();
    assert_eq!(f.text().matches("Same [[source]]").count(), 2);
    let source = fs::read(&f.source).unwrap();
    f.edit();
    assert!(
        f.sync()
            .unwrap_err()
            .to_string()
            .contains("ambiguous duplicate")
    );
    assert!(plan_dashboard(&f.root, &f.dashboard).is_err());
    assert_eq!(fs::read(&f.source).unwrap(), source);
}

#[test]
fn all_clean_writers_refuse_missing_corrupt_unknown_or_mismatched_manifest() {
    for damage in [
        "missing",
        "corrupt",
        "version",
        "context",
        "dashboard",
        "unknown",
        "baseline",
        "layout",
    ] {
        let f = Fixture::new("- [ ] First\n");
        f.sync().unwrap();
        let mut json: serde_json::Value =
            serde_json::from_slice(&fs::read(f.sidecar()).unwrap()).unwrap();
        match damage {
            "missing" => fs::remove_file(f.sidecar()).unwrap(),
            "corrupt" => fs::write(f.sidecar(), b"not JSON").unwrap(),
            _ => {
                match damage {
                    "version" => json["schemaVersion"] = "99".into(),
                    "context" => json["notesDir"] = "/unrelated".into(),
                    "dashboard" => json["dashboardPath"] = "/unrelated/overview.md".into(),
                    "unknown" => json["unknown"] = true.into(),
                    "baseline" => json["rows"][0]["baseline"]["done"] = true.into(),
                    "layout" => json["layoutRevision"] = revision(b"other").into(),
                    _ => unreachable!(),
                }
                fs::write(f.sidecar(), serde_json::to_vec(&json).unwrap()).unwrap();
            }
        }
        let source = fs::read(&f.source).unwrap();
        let task = f.todos().remove(0);
        assert!(f.sync().is_err(), "{damage}");
        assert!(project(&f.root, &f.dashboard, false, false).is_err());
        assert!(
            set_task_done(&f.root, &f.dashboard, &task.id, &task.source_revision, true).is_err()
        );
        assert!(
            capture::capture_task(
                &f.root,
                &f.dashboard,
                &f.source,
                "Capture",
                Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
            )
            .is_err()
        );
        assert!(plan_dashboard(&f.root, &f.dashboard).is_err());
        let plan = migration::plan_task_migration(&f.root, &f.dashboard).unwrap();
        assert!(!plan.blockers.is_empty());
        assert!(
            archive::v2::plan_archive_v2(
                &f.root,
                &f.dashboard,
                f.root.join("archive.md"),
                &[task.id],
                &task.source_revision
            )
            .is_err()
        );
        assert_eq!(fs::read(&f.source).unwrap(), source);
    }
}

#[test]
fn explicit_conversion_preserves_v1_until_reviewed_and_refuses_pending_or_stale_plans() {
    let f = Fixture::new("- [ ] First\n");
    fs::write(&f.dashboard, format!("{HEADER}\n")).unwrap();
    f.sync().unwrap();
    assert!(f.text().contains(HEADER));
    assert!(!f.sidecar().exists());
    f.edit();
    assert!(
        plan_dashboard(&f.root, &f.dashboard)
            .unwrap_err()
            .to_string()
            .contains("sync first")
    );
    f.sync().unwrap();
    let original = f.text();
    let source = fs::read(&f.source).unwrap();
    let plan = plan_dashboard_with_archives(&f.root, &f.dashboard, &[], true).unwrap();
    assert_eq!(f.text(), original);
    assert!(!f.sidecar().exists());
    let mut altered = plan.clone();
    altered.markdown.push_str("injected");
    assert!(commit_dashboard(&f.root, &f.dashboard, &altered).is_err());
    let result = commit_dashboard(&f.root, &f.dashboard, &plan).unwrap();
    assert_eq!(
        fs::read_to_string(result.backup_path.join("dashboard.bak")).unwrap(),
        original
    );
    assert!(!f.text().contains("<!--"));
    assert!(f.sidecar().is_file());
    assert_eq!(fs::read(&f.source).unwrap(), source);
    assert!(commit_dashboard(&f.root, &f.dashboard, &plan).is_err());
}

#[test]
fn format_conversion_refuses_to_strand_an_incomplete_v1_archive() {
    let f = Fixture::new("- [ ] First\n");
    fs::write(&f.dashboard, format!("{HEADER}\n")).unwrap();
    f.sync().unwrap();
    fs::write(
        f.root.join("history.md"),
        include_str!("../archive/v1-ledger.md"),
    )
    .unwrap();
    let dashboard = f.text();
    let source = fs::read(&f.source).unwrap();
    assert!(
        plan_dashboard(&f.root, &f.dashboard)
            .unwrap_err()
            .to_string()
            .contains("incomplete archive")
    );
    assert_eq!(f.text(), dashboard);
    assert_eq!(fs::read(&f.source).unwrap(), source);
    assert!(!f.sidecar().exists());
}

#[test]
fn explicit_reset_backs_up_missing_and_orphan_state_without_adopting_checkboxes() {
    let f = Fixture::new("- [ ] First\n");
    f.sync().unwrap();
    f.edit();
    let original = f.text();
    fs::remove_file(f.sidecar()).unwrap();
    assert!(f.sync().is_err());
    project(&f.root, &f.dashboard, false, true).unwrap();
    assert!(f.text().contains("- [ ] First"));
    assert!(
        fs::read_to_string(&f.source)
            .unwrap()
            .contains("- [ ] First")
    );
    let backups: Vec<_> = fs::read_dir(f.root.join(".mw"))
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("dashboard-backup-")
        })
        .collect();
    assert_eq!(backups.len(), 1);
    assert_eq!(
        fs::read_to_string(backups[0].path().join("dashboard.bak")).unwrap(),
        original
    );
    fs::remove_file(&f.dashboard).unwrap();
    assert!(f.sync().is_err());
    project(&f.root, &f.dashboard, false, true).unwrap();
    assert_eq!(f.load().rows(false).unwrap().len(), 1);
}

#[test]
fn clean_source_first_and_dashboard_first_failures_recover_exact_manifest_bytes() {
    for stage in [
        "publication-prepared",
        "source-committed",
        "dashboard-committed",
        "sidecar-committed",
    ] {
        let f = Fixture::new("- [ ] First\n");
        f.sync().unwrap();
        f.edit();
        f.interrupt(stage, || {
            f.sync().unwrap();
        });
        assert!(f.sync().is_err());
        assert!(
            publication::recover_dashboard_publication(&f.root, &f.dashboard)
                .unwrap()
                .recovered
        );
        assert!(f.text().contains("- [x] First"));
        let rows = f.load().rows(false).unwrap();
        assert!(rows[0].0.done && rows[0].1);
        assert_eq!(
            rows[0].0.source_revision,
            revision(&fs::read(&f.source).unwrap())
        );
    }
}

#[test]
fn external_sidecar_edit_during_recovery_is_never_overwritten() {
    let f = Fixture::new("- [ ] First\n");
    f.sync().unwrap();
    f.edit();
    f.interrupt("dashboard-committed", || {
        f.sync().unwrap();
    });
    fs::write(f.sidecar(), b"external edit").unwrap();
    assert!(publication::recover_dashboard_publication(&f.root, &f.dashboard).is_err());
    assert_eq!(fs::read(f.sidecar()).unwrap(), b"external edit");
}

#[test]
fn clean_multi_source_pending_edits_keep_the_bounded_writeback_contract() {
    let f = Fixture::new("- [ ] First\n");
    let other = f.root.join("other.md");
    fs::write(&other,"---\nid: other\ndomains: [task]\ntask_active: true\n---\n## Todo\n### Do Now\n- [ ] Other\n").unwrap();
    f.sync().unwrap();
    fs::write(&f.dashboard, f.text().replace("- [ ]", "- [x]")).unwrap();
    let before = fs::read(&f.source).unwrap();
    let other_before = fs::read(&other).unwrap();
    assert!(f.sync().unwrap_err().to_string().contains("at most one"));
    assert_eq!(fs::read(&f.source).unwrap(), before);
    assert_eq!(fs::read(&other).unwrap(), other_before);
}

#[test]
fn direct_identify_update_and_noop_completion_keep_clean_provenance() {
    let f = Fixture::new("- [ ] First\n");
    let task = f.todos().remove(0);
    let identified =
        identify_task_index_todo(&f.root, &f.dashboard, &task.id, &task.source_revision).unwrap();
    assert!(identified.id.starts_with("task:"));
    let changed = update_task_index_todos(
        &f.root,
        &f.dashboard,
        TodoUpdateParams {
            ids: vec![identified.id],
            expected_revision: identified.source_revision,
            title: Some("Renamed".into()),
            priority: Some("p1".into()),
            ..Default::default()
        },
    )
    .unwrap()
    .remove(0);
    assert_eq!(f.load().rows(false).unwrap()[0].0.task_id, changed.id);
    assert!(f.text().contains("Renamed [[source]]"));
    assert!(!f.text().contains("<!--"));
    let time = fs::metadata(f.sidecar()).unwrap().modified().unwrap();
    set_task_done(
        &f.root,
        &f.dashboard,
        &changed.id,
        &changed.source_revision,
        false,
    )
    .unwrap();
    assert_eq!(fs::metadata(f.sidecar()).unwrap().modified().unwrap(), time);
    f.edit();
    assert!(
        set_task_done(
            &f.root,
            &f.dashboard,
            &changed.id,
            &changed.source_revision,
            false
        )
        .is_err()
    );
}

#[test]
fn source_migration_interruption_recovers_sidecar_and_detects_new_external_notes() {
    for new_note in [false, true] {
        let f = Fixture::new("- [ ] First\n");
        f.sync().unwrap();
        fs::write(f.root.join("old.md"),"---\nid: old\ndomains: [task-index]\ntask_active: true\n---\n## Todo\n### Next\n- [ ] Migrated\n").unwrap();
        let plan = migration::plan_task_migration(&f.root, &f.dashboard).unwrap();
        f.interrupt("migration-source-committed", || {
            migration::commit_task_migration(&f.root, &f.dashboard, &plan).unwrap();
        });
        let external = f.root.join("external.md");
        if new_note {
            fs::write(&external, b"external note").unwrap();
        }
        let recovered = publication::recover_dashboard_publication(&f.root, &f.dashboard);
        if new_note {
            assert!(
                recovered
                    .unwrap_err()
                    .to_string()
                    .contains("discovery changed")
            );
            assert_eq!(fs::read(&external).unwrap(), b"external note");
        } else {
            recovered.unwrap();
            assert!(f.text().contains("Migrated [[old]]"));
            assert_eq!(f.load().rows(false).unwrap().len(), 2);
        }
    }
}

#[test]
fn archive_v2_appends_canonical_history_and_refuses_unknown_external_changes() {
    let f = Fixture::new("- [x] One\n- [x] Two\n- [ ] Keep\n");
    f.sync().unwrap();
    let archive = f.root.join("history.md");
    let task = f.todos().remove(0);
    let first = archive::v2::plan_archive_v2(
        &f.root,
        &f.dashboard,
        &archive,
        &[task.id],
        &task.source_revision,
    )
    .unwrap();
    archive::v2::commit_archive_v2(&f.root, &f.dashboard, &first).unwrap();
    let prefix = fs::read(&archive).unwrap();
    let task = f.todos().remove(0);
    let second = archive::v2::plan_archive_v2(
        &f.root,
        &f.dashboard,
        &archive,
        &[task.id],
        &task.source_revision,
    )
    .unwrap();
    f.interrupt("archive-copy-published", || {
        archive::v2::commit_archive_v2(&f.root, &f.dashboard, &second).unwrap();
    });
    assert!(fs::read(&archive).unwrap().starts_with(&prefix));
    let known = fs::read(&archive).unwrap();
    fs::write(
        &archive,
        [known.clone(), b"external edit".to_vec()].concat(),
    )
    .unwrap();
    let source = fs::read(&f.source).unwrap();
    assert!(publication::recover_dashboard_publication(&f.root, &f.dashboard).is_err());
    assert_eq!(fs::read(&f.source).unwrap(), source);
    fs::write(&archive, &known).unwrap();
    publication::recover_dashboard_publication(&f.root, &f.dashboard).unwrap();
    assert_eq!(f.todos().len(), 1);
    let plan = migration::plan_task_migration(&f.root, &f.dashboard).unwrap();
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    // Corrupted canonical payload is never accepted as portable history.
    let text = String::from_utf8(known)
        .unwrap()
        .replace("- [x] One", "- [x] Tampered");
    fs::write(&archive, text).unwrap();
    assert!(archive::archived_stable_ids(&f.root).is_err());
}

#[test]
fn external_archive_recovery_requires_explicit_scope_and_its_destination_lock() {
    let f = Fixture::new("- [x] Finished\n- [ ] Keep\n");
    f.sync().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let archive = fs::canonicalize(outside.path()).unwrap().join("history.md");
    let task = f.todos().remove(0);
    let plan = archive::v2::plan_archive_v2(
        &f.root,
        &f.dashboard,
        &archive,
        &[task.id],
        &task.source_revision,
    )
    .unwrap();
    f.interrupt("archive-copy-published", || {
        archive::v2::commit_archive_v2(&f.root, &f.dashboard, &plan).unwrap();
    });
    let source = fs::read(&f.source).unwrap();
    assert!(
        publication::recover_dashboard_publication(&f.root, &f.dashboard)
            .unwrap_err()
            .to_string()
            .contains("--archive-path")
    );
    assert!(
        publication::recover_dashboard_publication_with_archive(
            &f.root,
            &f.dashboard,
            Some(&outside.path().join("wrong.md"))
        )
        .is_err()
    );
    let lock = archive::DestinationLock::acquire(&archive).unwrap();
    assert!(
        publication::recover_dashboard_publication_with_archive(
            &f.root,
            &f.dashboard,
            Some(&archive)
        )
        .is_err()
    );
    assert_eq!(fs::read(&f.source).unwrap(), source);
    drop(lock);
    publication::recover_dashboard_publication_with_archive(&f.root, &f.dashboard, Some(&archive))
        .unwrap();
    assert_eq!(f.todos().len(), 1);
    assert_eq!(f.load().rows(false).unwrap().len(), 1);
    archive::v2::inspect_archive_v2(
        &f.root,
        &f.dashboard,
        &archive,
        &plan.operation.operation_id,
    )
    .unwrap();
}

#[test]
fn capture_noops_and_source_migration_both_publish_clean_bundles() {
    let f = Fixture::new("- [ ] First\n");
    let id = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    capture::capture_task(&f.root, &f.dashboard, &f.source, "Captured", Some(id)).unwrap();
    let before = fs::read(f.sidecar()).unwrap();
    let time = fs::metadata(f.sidecar()).unwrap().modified().unwrap();
    let retry =
        capture::capture_task(&f.root, &f.dashboard, &f.source, "Captured", Some(id)).unwrap();
    assert!(retry.already_captured && !retry.projection_updated);
    assert_eq!(fs::metadata(f.sidecar()).unwrap().modified().unwrap(), time);
    assert_eq!(fs::read(f.sidecar()).unwrap(), before);
    fs::write(f.root.join("old.md"),"---\nid: old\ndomains: [task-index]\ntask_active: true\n---\n## Todo\n### Next\n- [ ] Migrated\n### Inbox\n### Waiting\n").unwrap();
    let plan = migration::plan_task_migration(&f.root, &f.dashboard).unwrap();
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    migration::commit_task_migration(&f.root, &f.dashboard, &plan).unwrap();
    assert!(f.text().contains("Migrated [[old]]"));
    assert!(!f.text().contains("<!--"));
    assert_eq!(f.load().rows(false).unwrap().len(), 2);
}

#[test]
fn archive_v2_is_copy_first_recoverable_and_keeps_v1_permissions_frozen() {
    for stage in [
        None,
        Some("archive-copy-published"),
        Some("source-committed"),
        Some("dashboard-committed"),
        Some("sidecar-committed"),
    ] {
        let f = Fixture::new(
            "- [x] Finished\n  <!-- mw-task:v1:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa -->\n  child text\n- [ ] Keep\n",
        );
        f.sync().unwrap();
        let task = f.todos().remove(0);
        let archive = f.root.join("history.md");
        assert!(
            archive::plan_archive(
                &f.root,
                &f.dashboard,
                &archive,
                &[task.id.clone()],
                &task.source_revision
            )
            .is_err()
        );
        let plan = archive::v2::plan_archive_v2(
            &f.root,
            &f.dashboard,
            &archive,
            &[task.id],
            &task.source_revision,
        )
        .unwrap();
        assert_eq!(plan.schema_version, "2");
        assert!(!archive.exists());
        if let Some(stage) = stage {
            f.interrupt(stage, || {
                archive::v2::commit_archive_v2(&f.root, &f.dashboard, &plan).unwrap();
            });
            assert!(archive.is_file());
            publication::recover_dashboard_publication(&f.root, &f.dashboard).unwrap();
        } else {
            archive::v2::commit_archive_v2(&f.root, &f.dashboard, &plan).unwrap();
        }
        assert!(!fs::read_to_string(&f.source).unwrap().contains("Finished"));
        assert!(
            fs::read_to_string(&archive)
                .unwrap()
                .contains("  child text")
        );
        assert_eq!(f.load().rows(false).unwrap().len(), 1);
        let inspection = archive::v2::inspect_archive_v2(
            &f.root,
            &f.dashboard,
            &archive,
            &plan.operation.operation_id,
        )
        .unwrap();
        assert!(
            !archive::v2::recover_archive_v2(&f.root, &f.dashboard, &inspection)
                .unwrap()
                .source_pruned
        );
        assert!(
            archive::archived_stable_ids(&f.root)
                .unwrap()
                .contains("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
    }
}

#[cfg(unix)]
#[test]
fn external_dashboard_parent_aliases_bind_canonically_and_manifest_aliases_fail() {
    use std::os::unix::fs::symlink;
    let mut f = Fixture::new("- [ ] First\n");
    let outside = tempfile::tempdir().unwrap();
    f.dashboard = fs::canonicalize(outside.path()).unwrap().join("outside.md");
    f.sync().unwrap();
    symlink(outside.path(), f.root.join("alias")).unwrap();
    project(&f.root, &f.root.join("alias/outside.md"), true, false).unwrap();
    let other = Fixture::new("- [ ] Other\n");
    assert!(project(&other.root, &f.dashboard, true, false).is_err());
    let manifest = fs::read(f.sidecar()).unwrap();
    fs::remove_file(f.sidecar()).unwrap();
    let target = f.root.join("manifest.json");
    fs::write(&target, manifest).unwrap();
    symlink(&target, f.sidecar()).unwrap();
    assert!(f.sync().is_err());
    fs::remove_file(f.sidecar()).unwrap();
    fs::hard_link(&target, f.sidecar()).unwrap();
    assert!(f.sync().is_err());
}
