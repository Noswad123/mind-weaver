use super::*;
struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    note: PathBuf,
    dashboard: PathBuf,
    archive: PathBuf,
}
impl Fixture {
    fn new(tasks: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let note = root.join("tasks.md");
        fs::write(&note, format!("---\nid: source\ndomains: [task]\ntask_active: true\n---\n## Todo\n### Do Now\n{tasks}")).unwrap();
        Self {
            dashboard: root.join("dashboard.md"),
            archive: root.join("archive.md"),
            _dir: dir,
            root,
            note,
        }
    }
    fn todos(&self) -> Vec<TaskIndexTodo> {
        scan_task_snapshots(&self.root).unwrap().0
    }
}
fn hook(f: impl FnMut(&str) + 'static) {
    HOOK.with(|h| *h.borrow_mut() = Some(Box::new(f)));
}
fn clear() {
    HOOK.with(|h| *h.borrow_mut() = None);
}

fn setup() -> (Fixture, ArchivePlanV2) {
    let f = Fixture::new("- [x] Done\n- [ ] Survivor\n");
    project(&f.root, &f.dashboard, true, false).unwrap();
    let task = f.todos().remove(0);
    let p = plan_archive_v2(
        &f.root,
        &f.dashboard,
        &f.archive,
        &[task.id],
        &task.source_revision,
    )
    .unwrap();
    (f, p)
}

#[test]
fn completion_and_projection_recovery_are_reviewed_and_never_reprune() {
    let (f, p) = setup();
    let old_dashboard = fs::read(&f.dashboard).unwrap();
    let old_manifest = fs::read(projection::sidecar_path(&f.dashboard)).unwrap();
    commit_archive_v2(&f.root, &f.dashboard, &p).unwrap();
    let inspect = || {
        inspect_archive_v2(&f.root, &f.dashboard, &f.archive, &p.operation.operation_id).unwrap()
    };
    assert_eq!(inspect().projection_status, "current");
    assert!(
        recover_archive_v2(&f.root, &f.dashboard, &inspect())
            .unwrap()
            .already_complete
    );
    fs::write(&f.dashboard, old_dashboard).unwrap();
    fs::write(projection::sidecar_path(&f.dashboard), old_manifest).unwrap();
    assert_eq!(inspect().next_action, "refreshOnly");
    recover_archive_v2(&f.root, &f.dashboard, &inspect()).unwrap();
    let source = fs::read(&f.note).unwrap();
    fs::remove_file(&f.dashboard).unwrap();
    fs::remove_file(projection::sidecar_path(&f.dashboard)).unwrap();
    assert_eq!(inspect().projection_status, "missing");
    assert!(
        recover_archive_v2(&f.root, &f.dashboard, &inspect())
            .unwrap()
            .projection_updated
    );
    assert_eq!(fs::read(&f.note).unwrap(), source);
    let text = fs::read_to_string(&f.dashboard)
        .unwrap()
        .replace("- [ ]", "- [x]");
    fs::write(&f.dashboard, text).unwrap();
    assert_eq!(inspect().projection_status, "pending");
    assert!(recover_archive_v2(&f.root, &f.dashboard, &inspect()).is_err());
}

#[test]
fn recovery_never_adopts_newer_reviewed_files_during_inspection_or_publication_handoff() {
    for stage in [
        "archive-v2-inspection-before-scan",
        "archive-v2-recovery-after-inspect",
        "archive-v2-recovery-before-publication",
        "before-commit",
    ] {
        let targets = if stage == "before-commit" { 3 } else { 4 };
        for target in 0..targets {
            let (f, p) = setup();
            let old_dashboard = fs::read(&f.dashboard).unwrap();
            let manifest_path = projection::sidecar_path(&f.dashboard);
            let old_manifest = fs::read(&manifest_path).unwrap();
            commit_archive_v2(&f.root, &f.dashboard, &p).unwrap();
            fs::write(&f.dashboard, old_dashboard).unwrap();
            fs::write(&manifest_path, old_manifest).unwrap();
            let observed =
                inspect_archive_v2(&f.root, &f.dashboard, &f.archive, &p.operation.operation_id)
                    .unwrap();
            assert_eq!(observed.next_action, "refreshOnly");
            assert!(observed.blocked_reason.is_none());
            let paths = [&f.dashboard, &manifest_path, &f.note, &f.archive];
            let mut expected: Vec<_> = paths.iter().map(|path| fs::read(path).unwrap()).collect();
            match target {
                0 => {
                    expected[target] = String::from_utf8(expected[target].clone())
                        .unwrap()
                        .replace("- [ ] Survivor", "- [x] Survivor")
                        .into_bytes()
                }
                1 => expected[target].push(b'\n'),
                2 => expected[target].extend_from_slice(b"\nexternal edit\n"),
                3 => {
                    let mut text = String::from_utf8(expected[target].clone()).unwrap();
                    let offset = text.find("id: mw-archive-").unwrap() + "id: mw-archive-".len();
                    let replacement = if text.as_bytes()[offset] == b'a' {
                        "b"
                    } else {
                        "a"
                    };
                    text.replace_range(offset..offset + 1, replacement);
                    expected[target] = text.into_bytes();
                }
                _ => unreachable!(),
            }
            assert_ne!(fs::read(paths[target]).unwrap(), expected[target]);
            let changed_path = paths[target].to_path_buf();
            let changed_bytes = expected[target].clone();
            let fired = std::rc::Rc::new(std::cell::Cell::new(false));
            let injected = fired.clone();
            hook(move |at| {
                if at == stage && !injected.replace(true) {
                    fs::write(&changed_path, &changed_bytes).unwrap();
                }
            });
            let result = recover_archive_v2(&f.root, &f.dashboard, &observed);
            clear();
            assert!(
                fired.get(),
                "checkpoint not reached: {stage}, target {target}"
            );
            assert!(
                result.is_err(),
                "newer state adopted: {stage}, target {target}"
            );
            for (path, bytes) in paths.iter().zip(expected) {
                assert_eq!(
                    fs::read(path).unwrap(),
                    bytes,
                    "{} changed after {stage}",
                    path.display()
                );
            }
            assert!(!f.root.join(".mw/publication.json").exists());
            assert!(!f.root.join(".dashboard.md.mw-publication.json").exists());
            if target == 0 {
                let loaded = projection::Dashboard::load(&f.root, &f.dashboard).unwrap();
                assert!(pending(&loaded.rows(false).unwrap()));
            }
        }
    }
}

#[test]
fn copy_only_history_blocks_other_dashboard_consumers_and_reports_journal() {
    for stage in [
        "root-publication-prepared",
        "publication-prepared",
        "archive-copy-published",
        "sidecar-committed",
        "archive-completion-recorded",
    ] {
        let (f, p) = setup();
        hook(move |at| {
            if at == stage {
                panic!("interrupted");
            }
        });
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            commit_archive_v2(&f.root, &f.dashboard, &p)
        }));
        clear();
        assert!(outcome.is_err());
        assert!(archived_stable_ids(&f.root).is_err());
        let alternate = f.root.join("alternate.md");
        assert!(project(&f.root, &alternate, true, false).is_err());
        let capture = capture::capture_task(
            &f.root,
            &alternate,
            &f.note,
            "New task",
            Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
        );
        assert!(capture.unwrap_err().to_string().contains("publication"));
        if f.archive.exists() {
            if stage != "archive-completion-recorded" {
                assert!(validate_ledger(&checked(&f.archive).unwrap()).is_err());
            }
        }
        let migration = migration::plan_task_migration(&f.root, &alternate).unwrap_err();
        assert!(migration.to_string().contains("root publication"));
        if f.archive.exists() {
            let i =
                inspect_archive_v2(&f.root, &f.dashboard, &f.archive, &p.operation.operation_id)
                    .unwrap();
            assert!(i.blocked_reason.unwrap().contains("publication"));
        }
        publication::recover_dashboard_publication(&f.root, &f.dashboard).unwrap();
        ensure_completed_ledger(&f.archive).unwrap();
    }
}

#[test]
fn root_intent_recovers_copy_even_when_dashboard_local_journal_is_missing() {
    let (f, p) = setup();
    hook(|at| {
        if at == "archive-copy-published" {
            panic!("interrupt");
        }
    });
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        commit_archive_v2(&f.root, &f.dashboard, &p)
    }));
    clear();
    assert!(outcome.is_err());
    fs::remove_file(f.root.join(".dashboard.md.mw-publication.json")).unwrap();
    assert!(archived_stable_ids(&f.root).is_err());
    publication::recover_dashboard_publication(&f.root, &f.dashboard).unwrap();
    ensure_completed_ledger(&f.archive).unwrap();
    assert!(!f.root.join(".mw/publication.json").exists());
}

#[test]
fn missing_changed_and_restored_sources_are_classified_without_reselection() {
    let (f, p) = setup();
    let pre = fs::read(&f.note).unwrap();
    commit_archive_v2(&f.root, &f.dashboard, &p).unwrap();
    for (bytes, expected) in [
        (Some(pre), "pre"),
        (Some(b"changed".to_vec()), "changed"),
        (None, "missing"),
    ] {
        match bytes {
            Some(bytes) => fs::write(&f.note, bytes).unwrap(),
            None => fs::remove_file(&f.note).unwrap(),
        }
        let i = inspect_archive_v2(&f.root, &f.dashboard, &f.archive, &p.operation.operation_id)
            .unwrap();
        assert_eq!(i.source_state, expected);
        assert!(i.blocked_reason.is_some());
        assert!(recover_archive_v2(&f.root, &f.dashboard, &i).is_err());
    }
}

#[test]
fn completion_boundary_never_authorizes_republication_of_restored_source() {
    let (f, p) = setup();
    let pre = fs::read(&f.note).unwrap();
    hook(|at| {
        if at == "archive-completion-recorded" {
            panic!("interrupt");
        }
    });
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        commit_archive_v2(&f.root, &f.dashboard, &p)
    }));
    clear();
    assert!(outcome.is_err());
    fs::write(&f.note, &pre).unwrap();
    assert!(publication::recover_dashboard_publication(&f.root, &f.dashboard).is_err());
    assert_eq!(fs::read(&f.note).unwrap(), pre);
}

#[test]
fn historical_receipt_bound_post_source_keeps_survivor_without_old_id_resolution() {
    let (f, p) = setup();
    commit_archive_v2(&f.root, &f.dashboard, &p).unwrap();
    let historical = fs::read_to_string(&f.note)
        .unwrap()
        .replace("### Do Now", "### Next");
    fs::write(&f.note, &historical).unwrap();
    let mut history = History::read(&checked(&f.archive).unwrap()).unwrap();
    history.entries[0].plan.operation.post_source_revision = revision(historical.as_bytes());
    fs::write(&f.archive, history.bytes().unwrap()).unwrap();
    fs::remove_file(&f.dashboard).unwrap();
    fs::remove_file(projection::sidecar_path(&f.dashboard)).unwrap();
    let i =
        inspect_archive_v2(&f.root, &f.dashboard, &f.archive, &p.operation.operation_id).unwrap();
    assert_eq!(i.source_state, "post");
    assert!(i.blocked_reason.is_none(), "{:?}", i.blocked_reason);
    recover_archive_v2(&f.root, &f.dashboard, &i).unwrap();
    assert!(
        fs::read_to_string(&f.dashboard)
            .unwrap()
            .contains("Survivor")
    );
    assert_eq!(fs::read_to_string(&f.note).unwrap(), historical);
}
