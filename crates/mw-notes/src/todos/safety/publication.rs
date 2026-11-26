//! Durable, bounded publication intent. Recovery only completes exact known states.
//! Locks coordinate engine processes; recheck/rename is not external-editor CAS.
use super::*;
use serde::{Deserialize, Serialize};

const MAX_BYTES: usize = 96 * 1024 * 1024;
const MAX_TARGETS: usize = 16_384;
const MAX_JOURNAL: usize = MAX_BYTES * 4 + 1024 * 1024;

pub(super) fn canonical_destination(path: &Path) -> io::Result<PathBuf> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = path
        .file_name()
        .ok_or_else(|| invalid("publication filename required"))?;
    let result = fs::canonicalize(parent)?.join(name);
    match fs::symlink_metadata(&result) {
        Ok(meta) => {
            if !meta.is_file() || meta.file_type().is_symlink() {
                return Err(invalid(format!(
                    "refusing non-regular or symlink file: {}",
                    result.display()
                )));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if meta.nlink() != 1 {
                    return Err(invalid(format!(
                        "hardlinked file refused: {}",
                        result.display()
                    )));
                }
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    Ok(result)
}

fn adjacent(dashboard: &Path, suffix: &str) -> PathBuf {
    dashboard.with_file_name(format!(
        ".{}.mw-{suffix}",
        dashboard.file_name().unwrap().to_string_lossy()
    ))
}

pub(super) struct DashboardLock(PathBuf);
impl DashboardLock {
    pub(super) fn acquire(dashboard: &Path) -> io::Result<Self> {
        let dashboard = canonical_destination(dashboard)?;
        let path = adjacent(&dashboard, "publication.lock");
        let mut file = fs::OpenOptions::new().write(true).create_new(true).open(&path)
            .map_err(|e| invalid(format!("cannot acquire dashboard lock {}: {e}; inspect lock PID before manually removing a stale lock", path.display())))?;
        let guard = Self(path);
        writeln!(file, "pid={}", std::process::id())?;
        file.sync_all()?;
        Ok(guard)
    }
}
impl Drop for DashboardLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Target {
    // Source paths are relative to the bound canonical root; dashboard has no path.
    scope: String,
    relative_path: String,
    before: Option<Vec<u8>>,
    after: Vec<u8>,
    before_revision: String,
    after_revision: String,
}

/// A revision precondition, never a writable target or a source of replacement bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct ReadOnlyGuard {
    pub path: PathBuf,
    pub before_revision: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Journal {
    schema_version: String,
    kind: String,
    notes_dir: PathBuf,
    dashboard_path: PathBuf,
    targets: Vec<Target>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    discovery: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    archive_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    read_only_guards: Vec<ReadOnlyGuard>,
}

fn state(bytes: Option<&[u8]>) -> String {
    bytes.map(revision).unwrap_or_else(|| "absent".into())
}

fn journal_path(dashboard: &Path) -> PathBuf {
    adjacent(dashboard, "publication.json")
}

fn root_journal_path(root: &Path) -> PathBuf {
    root.join(".mw/publication.json")
}

pub(super) fn ensure_root_idle(root: &Path) -> io::Result<()> {
    match fs::symlink_metadata(root_journal_path(root)) {
        Ok(_) => Err(invalid(
            "unfinished root publication; use the original configured dashboard with todos dashboard recover --json",
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn read_journal(path: &Path) -> io::Result<Snapshot> {
    use std::io::Read;
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(Snapshot {
                path: path.to_path_buf(),
                bytes: None,
            });
        }
        Err(e) => return Err(e),
        Ok(meta) if !meta.is_file() || meta.file_type().is_symlink() => {
            return Err(invalid("publication journal must be a regular file"));
        }
        Ok(meta) if meta.len() > MAX_JOURNAL as u64 => {
            return Err(invalid("oversized publication journal"));
        }
        Ok(meta) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if meta.nlink() != 1 {
                    return Err(invalid("hardlinked publication journal refused"));
                }
            }
        }
    }
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(MAX_JOURNAL as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_JOURNAL {
        return Err(invalid("oversized publication journal"));
    }
    Ok(Snapshot {
        path: path.to_path_buf(),
        bytes: Some(bytes),
    })
}

pub(super) fn ensure_idle(dashboard: &Path) -> io::Result<()> {
    let dashboard = canonical_destination(dashboard)?;
    match fs::symlink_metadata(journal_path(&dashboard)) {
        Ok(_) => {
            return Err(invalid(
                "unfinished dashboard publication; do not retry mutation; use todos dashboard recover --json",
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    Ok(())
}

fn target_path(journal: &Journal, target: &Target) -> io::Result<PathBuf> {
    match target.scope.as_str() {
        "dashboard" if target.relative_path.is_empty() => {
            if canonical_destination(&journal.dashboard_path)? != journal.dashboard_path {
                return Err(invalid("publication dashboard directory identity changed"));
            }
            Ok(journal.dashboard_path.clone())
        }
        "manifest" if target.relative_path.is_empty() => {
            canonical_destination(&projection::sidecar_path(&journal.dashboard_path))
        }
        "archive" if target.relative_path.is_empty() => {
            let path = journal
                .archive_path
                .as_ref()
                .ok_or_else(|| invalid("publication archive context missing"))?;
            if !path.is_absolute()
                || path.components().any(|c| {
                    !matches!(
                        c,
                        std::path::Component::Normal(_) | std::path::Component::RootDir
                    )
                })
                || !path
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("md"))
                || path.strip_prefix(&journal.notes_dir).is_ok_and(|p| {
                    p.components()
                        .any(|c| c.as_os_str() == ".mw" || c.as_os_str() == ".git")
                })
            {
                return Err(invalid("invalid publication archive scope"));
            }
            if canonical_destination(path)? != *path {
                return Err(invalid("publication archive directory identity changed"));
            }
            Ok(path.clone())
        }
        "source"
            if !target.relative_path.is_empty()
                && Path::new(&target.relative_path)
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_)))
                && Path::new(&target.relative_path)
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("md"))
                && !Path::new(&target.relative_path)
                    .components()
                    .any(|c| c.as_os_str() == ".git" || c.as_os_str() == ".mw") =>
        {
            let path = journal.notes_dir.join(&target.relative_path);
            if canonical_destination(&path)? != path {
                return Err(invalid("publication source directory alias refused"));
            }
            if path == journal.dashboard_path
                || path == projection::sidecar_path(&journal.dashboard_path)
            {
                return Err(invalid("publication source aliases dashboard"));
            }
            Ok(path)
        }
        _ => Err(invalid("invalid publication target scope")),
    }
}

fn validate(journal: &Journal, root: &Path, dashboard: &Path) -> io::Result<()> {
    if !matches!(journal.schema_version.as_str(), "1" | "2" | "3")
        || journal.kind != "dashboard-publication"
        || journal.notes_dir != fs::canonicalize(root)?
        || journal.dashboard_path != canonical_destination(dashboard)?
        || journal.targets.is_empty()
        || journal.targets.len() > MAX_TARGETS
    {
        return Err(invalid(
            "unsupported or mismatched publication journal context; relocation is not automatic",
        ));
    }
    if (journal.schema_version == "3") != !journal.read_only_guards.is_empty()
        || journal.read_only_guards.len() > MAX_TARGETS
    {
        return Err(invalid("invalid publication version/read-only guard set"));
    }
    if journal.schema_version == "1"
        && (journal.discovery.is_some()
            || journal.archive_path.is_some()
            || journal
                .targets
                .iter()
                .any(|t| !matches!(t.scope.as_str(), "source" | "dashboard")))
    {
        return Err(invalid(
            "V1 publication cannot authorize manifest/archive scopes",
        ));
    }
    if journal.archive_path.is_some() != journal.targets.iter().any(|t| t.scope == "archive") {
        return Err(invalid("publication archive context/scope mismatch"));
    }
    if let Some(paths) = &journal.discovery {
        if paths.len() > 16_384
            || paths.iter().any(|p| {
                p.len() > 4096
                    || p.is_empty()
                    || !Path::new(p)
                        .components()
                        .all(|c| matches!(c, std::path::Component::Normal(_)))
            })
            || paths.windows(2).any(|w| w[0] >= w[1])
        {
            return Err(invalid("invalid publication discovery observations"));
        }
    }
    let mut seen = BTreeSet::new();
    let mut total = 0usize;
    for target in &journal.targets {
        if !seen.insert(target_path(journal, target)?)
            || state(target.before.as_deref()) != target.before_revision
            || revision(&target.after) != target.after_revision
        {
            return Err(invalid(
                "invalid publication bytes, digest, or repeated target",
            ));
        }
        total = total
            .saturating_add(target.before.as_ref().map_or(0, Vec::len))
            .saturating_add(target.after.len());
        if total > MAX_BYTES {
            return Err(invalid("publication exceeds 96 MiB byte limit"));
        }
    }
    for guard in &journal.read_only_guards {
        if !guard.path.is_absolute()
            || guard.path.to_str().is_none_or(|p| p.len() > 4096)
            || guard.path.components().any(|c| {
                !matches!(
                    c,
                    std::path::Component::Normal(_) | std::path::Component::RootDir
                )
            })
            || !guard
                .before_revision
                .strip_prefix("sha256:")
                .is_some_and(|hash| valid_hex(hash, 64))
            || !seen.insert(guard.path.clone())
        {
            return Err(invalid(
                "invalid, duplicate, or writable publication read-only guard",
            ));
        }
    }
    let scopes: Vec<_> = journal.targets.iter().map(|t| t.scope.as_str()).collect();
    let dashboard_index = scopes
        .iter()
        .position(|s| *s == "dashboard")
        .ok_or_else(|| invalid("publication dashboard missing"))?;
    if scopes.iter().filter(|s| **s == "dashboard").count() != 1
        || scopes[..dashboard_index]
            .iter()
            .any(|s| !matches!(*s, "source" | "archive"))
        || !(scopes[dashboard_index..] == ["dashboard"]
            || scopes[dashboard_index..] == ["dashboard", "manifest"])
        || scopes.iter().filter(|s| **s == "archive").count() > 1
        || scopes
            .iter()
            .position(|s| *s == "archive")
            .is_some_and(|i| i != 0)
    {
        return Err(invalid("invalid publication scope ordering"));
    }
    if let Some(manifest) = journal.targets.iter().find(|t| t.scope == "manifest") {
        let dashboard = journal
            .targets
            .iter()
            .find(|t| t.scope == "dashboard")
            .unwrap();
        projection::validate_bundle(
            &journal.notes_dir,
            &journal.dashboard_path,
            &dashboard.after,
            &manifest.after,
        )?;
    }
    if let Some(archive) = journal.targets.iter().find(|t| t.scope == "archive") {
        let plan = archive::v2::validate_publication(
            &Snapshot {
                path: target_path(journal, archive)?,
                bytes: archive.before.clone(),
            },
            &archive.after,
        )?;
        let operation = &plan.operation;
        let source = journal
            .targets
            .iter()
            .find(|t| t.scope == "source" && t.relative_path == operation.source_path)
            .ok_or_else(|| invalid("V2 archive publication source missing"))?;
        let dashboard = journal
            .targets
            .iter()
            .find(|t| t.scope == "dashboard")
            .unwrap();
        let manifest = journal
            .targets
            .iter()
            .find(|t| t.scope == "manifest")
            .ok_or_else(|| invalid("V2 archive publication manifest missing"))?;
        if Path::new(&operation.notes_dir) != journal.notes_dir
            || Path::new(&operation.dashboard_path) != journal.dashboard_path
            || source.before_revision != operation.source_revision
            || source.after_revision != operation.post_source_revision
            || dashboard.before_revision != operation.dashboard_revision
            || dashboard.after_revision != plan.post_dashboard_revision
            || manifest.before_revision != plan.manifest_revision
            || manifest.after_revision != plan.post_manifest_revision
        {
            return Err(invalid(
                "V2 archive publication scope/context/revision mismatch",
            ));
        }
    }
    Ok(())
}

fn discovery(journal: &Journal) -> io::Result<Vec<String>> {
    let targets: BTreeSet<_> = journal
        .targets
        .iter()
        .map(|t| target_path(journal, t))
        .collect::<io::Result<_>>()?;
    let mut paths: Vec<_> = walk_markdown_files(&journal.notes_dir)?
        .into_iter()
        .filter(|p| !targets.contains(p))
        .map(|p| {
            p.strip_prefix(&journal.notes_dir)
                .unwrap()
                .to_str()
                .map(str::to_string)
                .ok_or_else(|| invalid("discovery path is not UTF-8"))
        })
        .collect::<io::Result<_>>()?;
    paths.sort();
    Ok(paths)
}

fn check_discovery(journal: &Journal) -> io::Result<()> {
    if !journal.targets.iter().any(|t| t.scope == "manifest") {
        match fs::symlink_metadata(projection::sidecar_path(&journal.dashboard_path)) {
            Ok(_) => {
                return Err(invalid(
                    "unexpected manifest appeared during legacy publication; preserve external state",
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    if let Some(expected) = &journal.discovery {
        if discovery(journal)? != *expected {
            return Err(invalid(
                "Markdown discovery changed during publication; preserve journal and review external changes",
            ));
        }
    }
    Ok(())
}

fn check_read_only_guards(journal: &Journal) -> io::Result<()> {
    use std::io::Read;
    for guard in &journal.read_only_guards {
        if canonical_destination(&guard.path)? != guard.path {
            return Err(invalid(
                "publication read-only guard directory identity changed",
            ));
        }
        let mut file = fs::File::open(&guard.path)?.take(MAX_BYTES as u64 + 1);
        let mut hash = Sha256::new();
        let mut buffer = [0; 8192];
        let mut length = 0usize;
        loop {
            let count = file.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            length += count;
            if length > MAX_BYTES {
                return Err(invalid("publication read-only guard exceeds 96 MiB limit"));
            }
            hash.update(&buffer[..count]);
        }
        if format!("sha256:{:x}", hash.finalize()) != guard.before_revision {
            return Err(invalid(format!(
                "publication read-only guard changed: {}; preserve intents and external state",
                guard.path.display()
            )));
        }
    }
    Ok(())
}

fn sync_parent(path: &Path) -> io::Result<()> {
    fs::File::open(
        path.parent()
            .ok_or_else(|| invalid("missing publication parent"))?,
    )?
    .sync_all()
}

/// Shared exact-byte rename primitive. Frozen V1 archive receipts retain their
/// transaction policy, but never bypass the same path/recheck/durability rules.
pub(super) fn persist_prepared(
    snapshot: &Snapshot,
    temp: tempfile::NamedTempFile,
    bytes: &[u8],
) -> io::Result<Snapshot> {
    canonical_destination(&snapshot.path)?;
    snapshot.recheck()?;
    temp.persist(&snapshot.path).map_err(|e| e.error)?;
    sync_parent(&snapshot.path)?;
    let after = Snapshot {
        path: snapshot.path.clone(),
        bytes: Some(bytes.to_vec()),
    };
    after.recheck()?;
    Ok(after)
}

fn finish(journal: &Journal, path: &Path, recovering: bool) -> io::Result<()> {
    let root_path = root_journal_path(&journal.notes_dir);
    let root_intent = read_journal(&root_path)?;
    if let Some(bytes) = &root_intent.bytes {
        let intent: Journal = serde_json::from_slice(bytes)
            .map_err(|e| invalid(format!("invalid root publication intent: {e}")))?;
        if intent != *journal {
            return Err(invalid(
                "root and dashboard publication intents differ; preserve evidence",
            ));
        }
    }
    let intent = read_journal(path)?;
    let decoded: Journal = serde_json::from_slice(intent.bytes.as_deref().unwrap_or_default())
        .map_err(|e| invalid(format!("publication journal changed: {e}")))?;
    if decoded != *journal {
        return Err(invalid("publication journal changed before publication"));
    }
    check_discovery(journal)?;
    check_read_only_guards(journal)?;
    // Check every target before the first write. Never partially recover an unknown state.
    let mut before_seen = false;
    let mut observed = Vec::new();
    let mut prepared = Vec::new();
    let mut completion_seen = false;
    let mut unfinished_seen = false;
    for target in &journal.targets {
        let snapshot = Snapshot::read(&target_path(journal, target)?)?;
        let completed = if target.scope == "archive" {
            Some(archive::v2::completed_publication(
                &target.after,
                &snapshot.path,
            )?)
        } else {
            None
        };
        completion_seen |= completed.is_some() && snapshot.bytes.as_ref() == completed.as_ref();
        unfinished_seen |= snapshot.bytes.as_deref() != Some(target.after.as_slice())
            && !(completed.is_some() && snapshot.bytes.as_ref() == completed.as_ref());
        if snapshot.bytes != target.before
            && snapshot.bytes.as_deref() != Some(target.after.as_slice())
            && !(completed.is_some() && snapshot.bytes.as_ref() == completed.as_ref())
        {
            return Err(invalid(format!(
                "publication recovery blocked by external changes: {}; preserve evidence",
                snapshot.path.display()
            )));
        }
        if target.before.as_deref() != Some(target.after.as_slice()) {
            let is_after = snapshot.bytes.as_deref() == Some(target.after.as_slice())
                || (completed.is_some() && snapshot.bytes.as_ref() == completed.as_ref());
            if is_after && before_seen {
                return Err(invalid(
                    "publication targets are not an exact ordered before/after prefix; preserve evidence",
                ));
            }
            before_seen |= !is_after;
        }
        prepared.push(
            if snapshot.bytes.as_deref() == Some(target.after.as_slice())
                || (completed.is_some() && snapshot.bytes.as_ref() == completed.as_ref())
            {
                None
            } else {
                Some(snapshot.prepare(&target.after)?)
            },
        );
        observed.push(snapshot);
    }
    if completion_seen && unfinished_seen {
        return Err(invalid(
            "completed archive has restored or missing publication targets; preserve evidence, never re-prune",
        ));
    }
    for (index, (target, temp)) in journal.targets.iter().zip(prepared).enumerate() {
        if temp.is_none() && target.scope == "source" {
            continue;
        }
        if temp.is_some() {
            checkpoint("publication-before-target");
        }
        check_discovery(journal)?;
        check_read_only_guards(journal)?;
        root_intent.recheck()?;
        // Do not adopt a different known state during this invocation. In particular,
        // restoring a committed source to its pre-state must not publish the dashboard.
        for (other, snapshot) in journal.targets.iter().zip(&observed) {
            target_path(journal, other)?;
            snapshot.recheck()?;
        }
        let Some(temp) = temp else {
            if target.scope == "dashboard" {
                checkpoint("dashboard-committed");
                check_read_only_guards(journal)?;
            }
            continue;
        };
        check_read_only_guards(journal)?;
        let snapshot = &mut observed[index];
        *snapshot = persist_prepared(snapshot, temp, &target.after)?;
        checkpoint(if target.scope == "source" {
            "source-committed"
        } else if target.scope == "manifest" {
            "sidecar-committed"
        } else if target.scope == "archive" {
            "archive-copy-published"
        } else {
            "dashboard-committed"
        });
        if target.scope == "source" {
            checkpoint("migration-source-committed");
        }
        if recovering {
            checkpoint("publication-recovery-target-committed");
        }
        check_read_only_guards(journal)?;
    }
    check_discovery(journal)?;
    check_read_only_guards(journal)?;
    if read_journal(path)?.bytes != intent.bytes {
        return Err(invalid("publication journal changed during publication"));
    }
    for target in &journal.targets {
        let path = target_path(journal, target)?;
        let bytes = Snapshot::read(&path)?.bytes;
        let completed = if target.scope == "archive" {
            Some(archive::v2::completed_publication(&target.after, &path)?)
        } else {
            None
        };
        if bytes.as_deref() != Some(target.after.as_slice())
            && !(completed.is_some() && bytes.as_ref() == completed.as_ref())
        {
            return Err(invalid(
                "published target changed externally; journal retained",
            ));
        }
    }
    root_intent.recheck()?;
    for target in journal.targets.iter().filter(|t| t.scope == "archive") {
        check_read_only_guards(journal)?;
        archive::v2::complete_publication(
            &Snapshot {
                path: target_path(journal, target)?,
                bytes: target.before.clone(),
            },
            &target.after,
        )?;
        checkpoint("archive-completion-recorded");
        check_read_only_guards(journal)?;
    }
    root_intent.recheck()?;
    for target in &journal.targets {
        let target_path = target_path(journal, target)?;
        let expected = if target.scope == "archive" {
            archive::v2::completed_publication(&target.after, &target_path)?
        } else {
            target.after.clone()
        };
        if Snapshot::read(&target_path)?.bytes.as_deref() != Some(expected.as_slice()) {
            return Err(invalid(
                "published target changed during completion; journal retained",
            ));
        }
    }
    check_read_only_guards(journal)?;
    fs::remove_file(path)?;
    sync_parent(path)?;
    if root_intent.bytes.is_some() && path != root_path {
        fs::remove_file(&root_path)?;
        sync_parent(&root_path)?;
    }
    Ok(())
}

/// Caller holds the notes-root and dashboard locks. Source targets precede the projection.
#[cfg(test)]
pub(super) fn publish(
    root: &Path,
    dashboard: &Snapshot,
    sources: &[(&Snapshot, &[u8])],
    projection: &[u8],
) -> io::Result<()> {
    publish_projection(root, dashboard, sources, projection, None, None)
}

pub(super) fn publish_projection(
    root: &Path,
    dashboard: &Snapshot,
    sources: &[(&Snapshot, &[u8])],
    projection: &[u8],
    manifest: Option<(&Snapshot, &[u8])>,
    archive: Option<(&Snapshot, &[u8])>,
) -> io::Result<()> {
    publish_projection_with_guards(root, dashboard, sources, projection, manifest, archive, &[])
}

pub(super) fn publish_projection_with_guards(
    root: &Path,
    dashboard: &Snapshot,
    sources: &[(&Snapshot, &[u8])],
    projection: &[u8],
    manifest: Option<(&Snapshot, &[u8])>,
    archive: Option<(&Snapshot, &[u8])>,
    read_only_guards: &[ReadOnlyGuard],
) -> io::Result<()> {
    ensure_idle(&dashboard.path)?;
    let root = fs::canonicalize(root)?;
    ensure_root_idle(&root)?;
    let dashboard_path = canonical_destination(&dashboard.path)?;
    let mut targets = Vec::new();
    let mut replacements = Vec::new();
    if let Some((s, b)) = archive {
        replacements.push(("archive", s, b));
    }
    replacements.extend(sources.iter().map(|(s, b)| ("source", *s, *b)));
    replacements.push(("dashboard", dashboard, projection));
    if let Some((s, b)) = manifest {
        if canonical_destination(&s.path)? != projection::sidecar_path(&dashboard_path) {
            return Err(invalid(
                "manifest target does not match configured dashboard",
            ));
        }
        replacements.push(("manifest", s, b));
    }
    for (scope, snapshot, bytes) in &replacements {
        let relative_path = if matches!(*scope, "dashboard" | "manifest" | "archive") {
            String::new()
        } else {
            canonical_destination(&snapshot.path)?
                .strip_prefix(&root)
                .map_err(|_| invalid("publication source outside canonical notes root"))?
                .to_str()
                .ok_or_else(|| invalid("publication source path is not UTF-8"))?
                .to_string()
        };
        targets.push(Target {
            scope: (*scope).into(),
            relative_path,
            before: snapshot.bytes.clone(),
            after: bytes.to_vec(),
            before_revision: state(snapshot.bytes.as_deref()),
            after_revision: revision(bytes),
        });
    }
    let mut journal = Journal {
        schema_version: if read_only_guards.is_empty() {
            "2"
        } else {
            "3"
        }
        .into(),
        kind: "dashboard-publication".into(),
        notes_dir: root.clone(),
        dashboard_path: dashboard_path.clone(),
        targets,
        discovery: None,
        archive_path: archive
            .map(|(s, _)| canonical_destination(&s.path))
            .transpose()?,
        read_only_guards: read_only_guards.to_vec(),
    };
    journal.discovery = Some(discovery(&journal)?);
    validate(&journal, &root, &dashboard_path)?;
    checkpoint("before-commit");
    check_read_only_guards(&journal)?;
    dashboard.recheck()?;
    for (snapshot, _) in sources {
        snapshot.recheck()?;
    }
    for (_, snapshot, _) in &replacements {
        snapshot.recheck()?;
    }
    let path = journal_path(&dashboard_path);
    let snapshot = read_journal(&path)?;
    let bytes = serde_json::to_vec(&journal).map_err(|e| invalid(e.to_string()))?;
    if bytes.len() > MAX_JOURNAL {
        return Err(invalid("serialized publication journal exceeds size limit"));
    }
    let temp = snapshot.prepare(&bytes)?;
    let root_path = root_journal_path(&root);
    let root_snapshot = Snapshot::read(&root_path)?;
    let root_temp = root_snapshot.prepare(&bytes)?;
    root_temp
        .persist_noclobber(&root_path)
        .map_err(|e| e.error)?;
    sync_parent(&root_path)?;
    fs::File::open(&root)?.sync_all()?;
    checkpoint("root-publication-prepared");
    check_read_only_guards(&journal)?;
    snapshot.recheck()?;
    temp.persist_noclobber(&path).map_err(|e| e.error)?;
    sync_parent(&path)?;
    checkpoint("publication-prepared");
    finish(&journal, &path, false).map_err(|e| {
        let source_committed = journal.targets.iter().any(|t| t.scope == "source" && t.before.as_deref() != Some(t.after.as_slice()) && target_path(&journal, t).and_then(|p| Snapshot::read(&p)).is_ok_and(|s| s.bytes.as_deref() == Some(t.after.as_slice())));
        let status = if source_committed { "source committed; dashboard projection NOT updated or final publication unconfirmed" } else { "publication incomplete; source commit not confirmed" };
        invalid(format!("{status}: {e}; journal retained; inspect then use todos dashboard recover --json; no blind retry"))
    })
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DashboardRecoveryResult {
    pub schema_version: String,
    pub recovered: bool,
    pub target_count: usize,
}

/// Explicit roll-forward only. Context is configured, never adopted from journal paths.
pub fn recover_dashboard_publication(
    root: impl AsRef<Path>,
    dashboard: impl AsRef<Path>,
) -> io::Result<DashboardRecoveryResult> {
    recover_dashboard_publication_with_archive(root, dashboard, None)
}

pub fn recover_dashboard_publication_with_archive(
    root: impl AsRef<Path>,
    dashboard: impl AsRef<Path>,
    archive: Option<&Path>,
) -> io::Result<DashboardRecoveryResult> {
    let root = fs::canonicalize(root)?;
    let dashboard = canonical_destination(dashboard.as_ref())?;
    let _root_lock = Lock::acquire(&root)?;
    let _dashboard_lock = DashboardLock::acquire(&dashboard)?;
    let root_intent = read_journal(&root_journal_path(&root))?;
    if let Some(bytes) = &root_intent.bytes {
        let intent: Journal = serde_json::from_slice(bytes)
            .map_err(|e| invalid(format!("invalid root publication intent: {e}")))?;
        if intent.dashboard_path != dashboard {
            return Err(invalid(format!(
                "unfinished root publication belongs to {}; recover using that configured dashboard",
                intent.dashboard_path.display()
            )));
        }
    }
    let mut path = journal_path(&dashboard);
    let mut snapshot = read_journal(&path)?;
    if snapshot.bytes.is_none() && root_intent.bytes.is_some() {
        path = root_journal_path(&root);
        snapshot = root_intent;
    }
    let Some(bytes) = &snapshot.bytes else {
        return Ok(DashboardRecoveryResult {
            schema_version: "1".into(),
            recovered: false,
            target_count: 0,
        });
    };
    let journal: Journal = serde_json::from_slice(bytes)
        .map_err(|e| invalid(format!("invalid publication journal: {e}")))?;
    match (&journal.archive_path, archive) {
        (Some(expected), Some(configured)) if canonical_destination(configured)? != *expected => {
            return Err(invalid(
                "recovery --archive-path does not match the reviewed publication",
            ));
        }
        (Some(expected), None) if !expected.starts_with(&root) => {
            return Err(invalid(
                "external archive recovery requires explicit --archive-path matching the reviewed plan; no external path is authorized by the journal alone",
            ));
        }
        (None, Some(_)) => {
            return Err(invalid(
                "publication has no archive scope; --archive-path is not applicable",
            ));
        }
        _ => {}
    }
    validate(&journal, &root, &dashboard)?;
    let _archive_lock = journal
        .archive_path
        .as_deref()
        .map(archive::DestinationLock::acquire)
        .transpose()?;
    if read_journal(&path)?.bytes != snapshot.bytes {
        return Err(invalid("publication journal changed before recovery"));
    }
    finish(&journal, &path, true)?;
    Ok(DashboardRecoveryResult {
        schema_version: "1".into(),
        recovered: true,
        target_count: journal.targets.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        _dir: tempfile::TempDir,
        root: PathBuf,
        source: Snapshot,
        dashboard: Snapshot,
    }
    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = fs::canonicalize(dir.path()).unwrap();
            let source = root.join("tasks.md");
            fs::write(&source, b"before source").unwrap();
            let dashboard = Snapshot::read(&root.join("dashboard.md")).unwrap();
            Self {
                source: Snapshot::read(&source).unwrap(),
                dashboard,
                root,
                _dir: dir,
            }
        }
        fn publish(&self) -> io::Result<()> {
            let _root = Lock::acquire(&self.root)?;
            let _dashboard = DashboardLock::acquire(&self.dashboard.path)?;
            publish(
                &self.root,
                &self.dashboard,
                &[(&self.source, b"after source")],
                b"after dashboard",
            )
        }
        fn publish_guarded(&self, guards: &[ReadOnlyGuard]) -> io::Result<()> {
            let _root = Lock::acquire(&self.root)?;
            let _dashboard = DashboardLock::acquire(&self.dashboard.path)?;
            publish_projection_with_guards(
                &self.root,
                &self.dashboard,
                &[(&self.source, b"after source")],
                b"after dashboard",
                None,
                None,
                guards,
            )
        }
        fn interrupt_guarded(&self, guards: &[ReadOnlyGuard]) {
            HOOK.with(|h| {
                *h.borrow_mut() = Some(Box::new(|at| {
                    if at == "publication-prepared" {
                        panic!("simulated interruption");
                    }
                }))
            });
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.publish_guarded(guards)
            }));
            HOOK.with(|h| *h.borrow_mut() = None);
            assert!(result.is_err());
        }
        fn interrupt(&self, stage: &'static str) {
            HOOK.with(|h| {
                *h.borrow_mut() = Some(Box::new(move |at| {
                    if at == stage {
                        panic!("simulated interruption");
                    }
                }))
            });
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.publish()));
            HOOK.with(|h| *h.borrow_mut() = None);
            assert!(result.is_err());
            assert!(journal_path(&self.dashboard.path).is_file());
        }
        fn recover(&self) -> io::Result<DashboardRecoveryResult> {
            recover_dashboard_publication(&self.root, &self.dashboard.path)
        }
    }

    #[test]
    fn durable_intent_precedes_sources_and_recovers_each_publication_boundary() {
        for stage in [
            "publication-prepared",
            "source-committed",
            "dashboard-committed",
        ] {
            let f = Fixture::new();
            f.interrupt(stage);
            if stage == "publication-prepared" {
                assert_eq!(fs::read(&f.source.path).unwrap(), b"before source");
            }
            assert!(ensure_idle(&f.dashboard.path).is_err());
            let result = f.recover().unwrap();
            assert!(result.recovered);
            assert_eq!(result.target_count, 2);
            assert_eq!(fs::read(&f.source.path).unwrap(), b"after source");
            assert_eq!(fs::read(&f.dashboard.path).unwrap(), b"after dashboard");
            assert!(!journal_path(&f.dashboard.path).exists());
            assert!(!f.recover().unwrap().recovered);
        }
    }

    #[test]
    fn external_changes_block_recovery_before_any_further_write() {
        for source in [false, true] {
            let f = Fixture::new();
            f.interrupt("source-committed");
            let changed = if source {
                &f.source.path
            } else {
                &f.dashboard.path
            };
            fs::write(changed, b"external editor").unwrap();
            let source_before = fs::read(&f.source.path).unwrap();
            let dashboard_before = fs::read(&f.dashboard.path).ok();
            assert!(
                f.recover()
                    .unwrap_err()
                    .to_string()
                    .contains("external changes")
            );
            assert_eq!(fs::read(&f.source.path).unwrap(), source_before);
            assert_eq!(fs::read(&f.dashboard.path).ok(), dashboard_before);
            assert!(journal_path(&f.dashboard.path).exists());
        }
    }

    #[test]
    fn read_only_guards_are_bounded_disjoint_preconditions_not_write_targets() {
        let f = Fixture::new();
        let path = f.root.join("guard.md");
        fs::write(&path, b"reviewed bytes").unwrap();
        let guard = ReadOnlyGuard {
            path: path.clone(),
            before_revision: revision(b"reviewed bytes"),
        };
        let mut invalid_hash = guard.clone();
        invalid_hash.before_revision = "absent".into();
        let mut relative = guard.clone();
        relative.path = "guard.md".into();
        let mut traversal = guard.clone();
        traversal.path = f.root.join("child/../guard.md");
        let mut long_path = guard.clone();
        long_path.path = f.root.join("a".repeat(4097));
        let overlapping = ReadOnlyGuard {
            path: f.source.path.clone(),
            before_revision: revision(b"before source"),
        };
        for guards in [
            vec![invalid_hash],
            vec![relative],
            vec![traversal],
            vec![long_path],
            vec![overlapping],
            vec![guard.clone(), guard.clone()],
            vec![guard.clone(); MAX_TARGETS + 1],
        ] {
            assert!(f.publish_guarded(&guards).is_err());
            assert_eq!(fs::read(&f.source.path).unwrap(), b"before source");
            assert!(!f.dashboard.path.exists());
            assert!(!root_journal_path(&f.root).exists());
            assert!(!journal_path(&f.dashboard.path).exists());
        }
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        f.publish_guarded(&[guard]).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"reviewed bytes");
        assert_eq!(fs::metadata(path).unwrap().modified().unwrap(), modified);
    }

    #[test]
    fn guarded_intents_reject_removed_downgraded_and_malformed_guard_records() {
        for damage in [
            "removed",
            "empty",
            "v2",
            "v1",
            "unknown",
            "duplicate",
            "relative",
            "hash",
        ] {
            let f = Fixture::new();
            let path = f.root.join("guard.md");
            fs::write(&path, b"reviewed bytes").unwrap();
            let guard = ReadOnlyGuard {
                path,
                before_revision: revision(b"reviewed bytes"),
            };
            f.interrupt_guarded(&[guard]);
            let local = journal_path(&f.dashboard.path);
            let root = root_journal_path(&f.root);
            let mut json: serde_json::Value =
                serde_json::from_slice(&fs::read(&local).unwrap()).unwrap();
            assert_eq!(json["schemaVersion"], "3");
            match damage {
                "removed" => {
                    json.as_object_mut().unwrap().remove("readOnlyGuards");
                }
                "empty" => json["readOnlyGuards"] = serde_json::json!([]),
                "v2" => json["schemaVersion"] = "2".into(),
                "v1" => json["schemaVersion"] = "1".into(),
                "unknown" => json["readOnlyGuards"][0]["after"] = "not permitted".into(),
                "duplicate" => {
                    let entry = json["readOnlyGuards"][0].clone();
                    json["readOnlyGuards"].as_array_mut().unwrap().push(entry);
                }
                "relative" => json["readOnlyGuards"][0]["path"] = "guard.md".into(),
                "hash" => json["readOnlyGuards"][0]["beforeRevision"] = "not a revision".into(),
                _ => unreachable!(),
            }
            let bytes = serde_json::to_vec(&json).unwrap();
            // Change both replicas so a mismatch between them cannot mask validation.
            fs::write(&local, &bytes).unwrap();
            fs::write(&root, &bytes).unwrap();
            assert!(f.recover().is_err(), "{damage}");
            assert_eq!(fs::read(&f.source.path).unwrap(), b"before source");
            assert!(!f.dashboard.path.exists());
            assert_eq!(fs::read(local).unwrap(), bytes);
            assert_eq!(fs::read(root).unwrap(), bytes);
        }
    }

    #[test]
    fn recovery_rechecks_read_only_guards_after_pre_target_hooks() {
        let f = Fixture::new();
        let path = f.root.join("guard.md");
        fs::write(&path, b"reviewed bytes").unwrap();
        let guard = ReadOnlyGuard {
            path: path.clone(),
            before_revision: revision(b"reviewed bytes"),
        };
        f.interrupt_guarded(&[guard]);
        let changed = path.clone();
        HOOK.with(|h| {
            *h.borrow_mut() = Some(Box::new(move |at| {
                if at == "publication-before-target" {
                    fs::write(&changed, b"external edit").unwrap();
                }
            }))
        });
        let result = f.recover();
        HOOK.with(|h| *h.borrow_mut() = None);
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("read-only guard changed")
        );
        assert_eq!(fs::read(&f.source.path).unwrap(), b"before source");
        assert!(!f.dashboard.path.exists());
        assert_eq!(fs::read(&path).unwrap(), b"external edit");
        assert!(root_journal_path(&f.root).exists());
        assert!(journal_path(&f.dashboard.path).exists());
        fs::write(&path, b"reviewed bytes").unwrap();
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        f.recover().unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"reviewed bytes");
        assert_eq!(fs::metadata(path).unwrap().modified().unwrap(), modified);
    }

    #[test]
    fn no_op_source_observations_are_still_rechecked_after_pre_target_hooks() {
        let f = Fixture::new();
        let path = f.root.join("guard.md");
        fs::write(&path, b"reviewed bytes").unwrap();
        let guard = ReadOnlyGuard {
            path: path.clone(),
            before_revision: revision(b"reviewed bytes"),
        };
        let changed = f.source.path.clone();
        HOOK.with(|h| {
            *h.borrow_mut() = Some(Box::new(move |at| {
                if at == "publication-before-target" {
                    fs::write(&changed, b"external source edit").unwrap();
                }
            }))
        });
        let result = {
            let _root = Lock::acquire(&f.root).unwrap();
            let _dashboard = DashboardLock::acquire(&f.dashboard.path).unwrap();
            publish_projection_with_guards(
                &f.root,
                &f.dashboard,
                &[(&f.source, b"before source")],
                b"after dashboard",
                None,
                None,
                &[guard],
            )
        };
        HOOK.with(|h| *h.borrow_mut() = None);
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("file changed before commit")
        );
        assert_eq!(fs::read(&f.source.path).unwrap(), b"external source edit");
        assert!(!f.dashboard.path.exists());
        assert_eq!(fs::read(path).unwrap(), b"reviewed bytes");
        assert!(root_journal_path(&f.root).exists());
        assert!(journal_path(&f.dashboard.path).exists());
    }

    #[test]
    fn prerequisite_v1_journals_remain_recoverable_without_new_target_permissions() {
        let f = Fixture::new();
        f.interrupt("source-committed");
        let path = journal_path(&f.dashboard.path);
        let mut json: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        json["schemaVersion"] = "1".into();
        json.as_object_mut().unwrap().remove("discovery");
        fs::write(&path, serde_json::to_vec(&json).unwrap()).unwrap();
        // Historical V1 publications predate root-scoped intent.
        fs::remove_file(root_journal_path(&f.root)).unwrap();
        assert!(f.recover().unwrap().recovered);
        assert_eq!(fs::read(&f.dashboard.path).unwrap(), b"after dashboard");
        assert!(!projection::sidecar_path(&f.dashboard.path).exists());
    }

    #[test]
    fn manifest_appearance_is_external_state_not_permission_to_convert_a_legacy_journal() {
        let f = Fixture::new();
        f.interrupt("source-committed");
        let sidecar = projection::sidecar_path(&f.dashboard.path);
        fs::write(&sidecar, b"external manifest").unwrap();
        assert!(
            f.recover()
                .unwrap_err()
                .to_string()
                .contains("unexpected manifest")
        );
        assert!(!f.dashboard.path.exists());
        assert_eq!(fs::read(sidecar).unwrap(), b"external manifest");
    }

    #[test]
    fn source_restored_during_publication_is_not_silently_adopted() {
        let f = Fixture::new();
        let source = f.source.path.clone();
        HOOK.with(|h| {
            *h.borrow_mut() = Some(Box::new(move |at| {
                if at == "source-committed" {
                    fs::write(&source, b"before source").unwrap();
                }
            }))
        });
        let result = f.publish();
        HOOK.with(|h| *h.borrow_mut() = None);
        assert!(result.is_err());
        assert!(!f.dashboard.path.exists());
        assert_eq!(fs::read(&f.source.path).unwrap(), b"before source");
        assert!(journal_path(&f.dashboard.path).exists());
    }

    #[test]
    fn unknown_version_scope_path_and_context_are_never_adopted() {
        for change in [
            "version",
            "scope",
            "traversal",
            "root",
            "dashboard",
            "digest",
            "unknown",
        ] {
            let f = Fixture::new();
            f.interrupt("publication-prepared");
            let path = journal_path(&f.dashboard.path);
            let mut json: serde_json::Value =
                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            match change {
                "version" => json["schemaVersion"] = "9".into(),
                "scope" => json["targets"][0]["scope"] = "arbitrary".into(),
                "traversal" => json["targets"][0]["relativePath"] = "../outside.md".into(),
                "root" => json["notesDir"] = "/unrelated".into(),
                "dashboard" => json["dashboardPath"] = "/unrelated/dashboard.md".into(),
                "digest" => json["targets"][0]["afterRevision"] = revision(b"other").into(),
                "unknown" => json["surprise"] = true.into(),
                _ => unreachable!(),
            }
            fs::write(&path, serde_json::to_vec(&json).unwrap()).unwrap();
            assert!(f.recover().is_err(), "{change}");
            assert_eq!(fs::read(&f.source.path).unwrap(), b"before source");
            assert!(!f.dashboard.path.exists());
        }
    }

    #[test]
    fn rejects_impossible_nonprefix_states_and_missing_published_source() {
        let f = Fixture::new();
        f.interrupt("publication-prepared");
        fs::write(&f.dashboard.path, b"after dashboard").unwrap();
        assert!(f.recover().unwrap_err().to_string().contains("ordered"));
        assert_eq!(fs::read(&f.source.path).unwrap(), b"before source");
        fs::remove_file(&f.dashboard.path).unwrap();
        fs::remove_file(&f.source.path).unwrap();
        assert!(f.recover().is_err());
        assert!(!f.source.path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn dashboard_aliases_share_lock_and_hardlinks_or_symlinks_are_refused() {
        use std::os::unix::fs::symlink;
        let f = Fixture::new();
        symlink(&f.root, f.root.join("alias")).unwrap();
        let _guard = DashboardLock::acquire(&f.dashboard.path).unwrap();
        assert!(DashboardLock::acquire(&f.root.join("alias/dashboard.md")).is_err());
        fs::write(&f.dashboard.path, b"dashboard").unwrap();
        let other = f.root.join("other.md");
        fs::hard_link(&f.dashboard.path, &other).unwrap();
        assert!(canonical_destination(&f.dashboard.path).is_err());
        fs::remove_file(&other).unwrap();
        symlink(&f.dashboard.path, &other).unwrap();
        assert!(canonical_destination(&other).is_err());
    }

    #[test]
    fn external_dashboard_lock_and_journal_bind_to_the_configured_root() {
        let f = Fixture::new();
        let outside = tempfile::tempdir().unwrap();
        let dashboard = Snapshot::read(&outside.path().join("overview.md")).unwrap();
        let f = Fixture { dashboard, ..f };
        f.interrupt("source-committed");
        let wrong_root = tempfile::tempdir().unwrap();
        assert!(recover_dashboard_publication(wrong_root.path(), &f.dashboard.path).is_err());
        assert!(!f.dashboard.path.exists());
        assert!(f.recover().unwrap().recovered);
    }
}
