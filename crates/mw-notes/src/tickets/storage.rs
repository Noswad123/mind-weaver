//! Checked, copy-first publication. This requires a quiet/cooperating vault, not
//! arbitrary-editor atomicity. Unix metadata and directory fsync are required.
use super::types::*;
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

mod all;
pub use all::archive_all;

const MAX_NOTES: usize = 10_000;
const MAX_CHANGES: usize = 256;
const MAX_ENTRIES: usize = 100_000;
const OWNER_PREFIX: &str = "mw-ticket-archive-lock:v1:";

#[cfg(unix)]
fn metadata_mode(metadata: &fs::Metadata) -> io::Result<u32> {
    use std::os::unix::fs::MetadataExt;
    if metadata.is_file() && metadata.nlink() != 1 {
        return Err(invalid("hardlinked files are not supported"));
    }
    Ok(metadata.mode() & 0o7777)
}

#[cfg(not(unix))]
fn metadata_mode(_: &fs::Metadata) -> io::Result<u32> {
    Err(invalid(
        "ticket archive requires Unix metadata checks; platform unsupported",
    ))
}

#[cfg(unix)]
fn set_mode(file: &File, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn set_mode(_: &File, _: u32) -> io::Result<()> {
    Err(invalid(
        "ticket archive permissions unsupported on this platform",
    ))
}

fn checked_metadata(path: &Path) -> io::Result<fs::Metadata> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || (!metadata.is_dir() && !metadata.is_file()) {
        return Err(invalid(format!(
            "unsafe filesystem entry: {}",
            path.display()
        )));
    }
    metadata_mode(&metadata)?;
    Ok(metadata)
}

fn root(context: &ArchiveContext) -> io::Result<PathBuf> {
    let path = PathBuf::from(&context.notes_root);
    if !checked_metadata(&path)?.is_dir() || path.canonicalize()? != path {
        return Err(invalid(
            "configured root is not a canonical ordinary directory",
        ));
    }
    let mut previous: Option<&str> = None;
    for protected in &context.protected_paths {
        relative_path(protected)?;
        if previous.is_some_and(|p| p >= protected.as_str()) {
            return Err(invalid("protected paths must be sorted and unique"));
        }
        previous = Some(protected);
    }
    Ok(path)
}

fn checked_path(root: &Path, relative: &str) -> io::Result<PathBuf> {
    let relative = relative_path(relative)?;
    let mut path = root.to_path_buf();
    let mut components = relative.components().peekable();
    while let Some(component) = components.next() {
        path.push(component);
        match checked_metadata(&path) {
            Ok(metadata) => {
                if components.peek().is_some() && !metadata.is_dir() {
                    return Err(invalid("non-directory ancestor"));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(path)
}

fn read_bounded(path: &Path, limit: usize) -> io::Result<Vec<u8>> {
    let before = checked_metadata(path)?;
    if !before.is_file() || before.len() > limit as u64 {
        return Err(invalid("not an ordinary bounded file"));
    }
    let mut file = File::open(path)?;
    let opened = file.metadata()?;
    if !same_file(&before, &opened) {
        return Err(invalid("file changed while opening"));
    }
    let mut bytes = Vec::new();
    (&mut file).take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit
        || !same_file(&opened, &file.metadata()?)
        || !same_file(&opened, &checked_metadata(path)?)
    {
        return Err(invalid("file changed or exceeded read limit"));
    }
    Ok(bytes)
}

#[cfg(unix)]
fn same_file(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    a.dev() == b.dev()
        && a.ino() == b.ino()
        && a.len() == b.len()
        && a.mode() == b.mode()
        && a.nlink() == 1
        && b.nlink() == 1
        && a.mtime() == b.mtime()
        && a.mtime_nsec() == b.mtime_nsec()
        && a.ctime() == b.ctime()
        && a.ctime_nsec() == b.ctime_nsec()
}

#[cfg(not(unix))]
fn same_file(_: &fs::Metadata, _: &fs::Metadata) -> bool {
    false
}

fn image(path: &Path) -> io::Result<Option<FileImage>> {
    let metadata = match checked_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mode = metadata_mode(&metadata)?;
    let content = String::from_utf8(read_bounded(path, MAX_FILE_BYTES)?)
        .map_err(|_| invalid("non-UTF8 note"))?;
    if mode != metadata_mode(&checked_metadata(path)?)? {
        return Err(invalid("note mode changed during read"));
    }
    Ok(Some(FileImage { content, mode }))
}

/// The scanner is deliberately conservative: symlinks, hardlinks, special files,
/// and non-UTF8 names anywhere in the scanned namespace block archival.
pub(crate) fn scan(context: &ArchiveContext) -> io::Result<VaultSnapshot> {
    Ok(scan_counted(context)?.0)
}

fn scan_counted(context: &ArchiveContext) -> io::Result<(VaultSnapshot, usize)> {
    let root = root(context)?;
    let mut snapshot = VaultSnapshot::default();
    let mut pending = vec![String::new()];
    let mut total = 0usize;
    let mut entries = 0usize;
    while let Some(relative) = pending.pop() {
        let directory = root.join(&relative);
        if !checked_metadata(&directory)?.is_dir() {
            return Err(invalid("scan ancestor changed"));
        }
        let mut children = Vec::new();
        for child in fs::read_dir(directory)? {
            entries += 1;
            if entries > MAX_ENTRIES {
                return Err(invalid("vault entry limit exceeded"));
            }
            children.push(child?);
        }
        children.sort_by_key(|entry| entry.file_name());
        for entry in children {
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| invalid("non-UTF8 vault filename"))?;
            if name == ".git" || name == ".mw" {
                continue;
            }
            let path = if relative.is_empty() {
                name
            } else {
                format!("{relative}/{name}")
            };
            relative_path(&path)?;
            let absolute = checked_path(&root, &path)?;
            let metadata = checked_metadata(&absolute)?;
            if metadata.is_dir() {
                snapshot.directories.insert(path.clone());
                pending.push(path);
            } else if absolute
                .extension()
                .is_some_and(|s| s.eq_ignore_ascii_case("md"))
            {
                let content =
                    image(&absolute)?.ok_or_else(|| invalid("note disappeared during scan"))?;
                total = total
                    .checked_add(content.content.len())
                    .ok_or_else(|| invalid("source size overflow"))?;
                if total > MAX_SOURCE_BYTES || snapshot.notes.len() >= MAX_NOTES {
                    return Err(invalid("vault Markdown scan limit exceeded"));
                }
                snapshot.notes.insert(path, content);
            }
        }
    }
    Ok((snapshot, entries))
}

fn entry_headroom(context: &ArchiveContext, plan: &ArchivePlan, entries: usize) -> io::Result<()> {
    let root = root(context)?;
    staging_filesystem(context, plan)?;
    let mut additional = usize::from(!root.join(".mw").try_exists()?);
    for directory in &plan.directories {
        let path = checked_path(&root, directory)?;
        match checked_metadata(&path) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return Err(invalid(format!(
                    "archive directory prefix is a file: {directory}"
                )));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => additional += 1,
            Err(error) => return Err(error),
        }
    }
    for change in &plan.changes {
        if change.after.is_some() {
            let current = image(&checked_path(&root, &change.path)?)?;
            // Private journal stages are outside the scanned namespace.
            additional += usize::from(current.is_none());
        }
    }
    if entries
        .checked_add(additional)
        .is_none_or(|peak| peak > MAX_ENTRIES)
    {
        return Err(invalid(
            "vault entry limit lacks transaction staging/publication headroom",
        ));
    }
    Ok(())
}

fn staging_filesystem(context: &ArchiveContext, plan: &ArchivePlan) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let root = root(context)?;
        let existing_ancestor = |mut path: PathBuf| -> io::Result<fs::Metadata> {
            loop {
                match checked_metadata(&path) {
                    Ok(metadata) if metadata.is_dir() => return Ok(metadata),
                    Ok(_) => return Err(invalid("staging ancestor is not a directory")),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        if !path.pop() {
                            return Err(invalid("missing staging ancestor"));
                        }
                    }
                    Err(error) => return Err(error),
                }
            }
        };
        let device = existing_ancestor(root.join(".mw/ticket-archive"))?.dev();
        for change in publication_order(plan) {
            let path = checked_path(&root, &change.path)?;
            if existing_ancestor(
                path.parent()
                    .ok_or_else(|| invalid("no output parent"))?
                    .into(),
            )?
            .dev()
                != device
            {
                return Err(invalid(
                    "archive outputs and private journal must share a filesystem",
                ));
            }
        }
        Ok(())
    }
    #[cfg(not(unix))]
    Err(invalid("archive staging requires Unix filesystem checks"))
}

fn random_operation() -> io::Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|e| io::Error::other(e.to_string()))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

#[cfg(test)]
fn plan_archive(context: &ArchiveContext, request: &ArchiveRequest) -> io::Result<ArchivePlan> {
    let (snapshot, entries) = scan_counted(context)?;
    let plan = super::plan::build(context, request, &random_operation()?, &snapshot)?;
    validate_plan(context, &plan)?;
    entry_headroom(context, &plan, entries)?;
    Ok(plan)
}

fn validate_plan(context: &ArchiveContext, plan: &ArchivePlan) -> io::Result<()> {
    root(context)?;
    validate_plan_data(context, plan)
}

// Historical completion proof must not touch a recorded root that may no longer
// exist, or bind old receipts to today's dashboard configuration.
fn validate_plan_data(context: &ArchiveContext, plan: &ArchivePlan) -> io::Result<()> {
    if plan.version != VERSION || !valid_operation(&plan.operation_id) || &plan.context != context {
        return Err(invalid(
            "archive plan version, operation or configured context mismatch",
        ));
    }
    relative_path(&plan.request.archive_root)?;
    if plan.request.ticket_ids.is_empty()
        || plan.request.ticket_ids.len() > 32
        || plan.changes.len() > MAX_CHANGES
    {
        return Err(invalid("archive selection/change limit exceeded"));
    }
    let mut unsigned = plan.clone();
    unsigned.plan_digest.clear();
    let bytes = serde_json::to_vec(&unsigned)?;
    if bytes.len() > MAX_PLAN_BYTES || plan.plan_digest != digest(&bytes) {
        return Err(invalid("invalid or oversized plan digest"));
    }
    if serde_json::to_vec(plan)?.len() > MAX_PLAN_BYTES {
        return Err(invalid("serialized archive plan exceeds limit"));
    }
    let mut paths = BTreeSet::new();
    for change in &plan.changes {
        relative_path(&change.path)?;
        if !change.path.to_ascii_lowercase().ends_with(".md")
            || !paths.insert(&change.path)
            || change.before == change.after
            || context.protected_paths.contains(&change.path)
        {
            return Err(invalid(
                "invalid, duplicate, unchanged or protected change path",
            ));
        }
        for image in change.before.iter().chain(change.after.iter()) {
            if image.content.len() > MAX_FILE_BYTES || image.mode & !0o777 != 0 {
                return Err(invalid(
                    "unsafe image size or mode (special permission bits unsupported)",
                ));
            }
        }
    }
    paths.clear();
    for directory in &plan.directories {
        relative_path(directory)?;
        if !paths.insert(directory) {
            return Err(invalid("duplicate planned directory"));
        }
    }
    inspection_headroom(plan)?;
    Ok(())
}

const MAX_DIAGNOSTIC_BYTES: usize = 1024;

fn inspection_headroom(plan: &ArchivePlan) -> io::Result<()> {
    let mut longest = None;
    let mut longest_bytes = 0;
    for change in &plan.changes {
        let bytes = serde_json::to_vec(&change.path)?.len();
        if bytes > longest_bytes {
            longest_bytes = bytes;
            longest = Some(change.path.clone());
        }
    }
    let journal = ArchiveJournal {
        version: VERSION,
        operation_id: plan.operation_id.clone(),
        phase: "publishing".into(),
        published: publication_order(plan)
            .iter()
            .map(|c| c.path.clone())
            .collect(),
        pruned: prune_order(plan).iter().map(|c| c.path.clone()).collect(),
        pruning: longest,
        completed: false,
    };
    if serde_json::to_vec(&journal)?.len() > MAX_PLAN_BYTES {
        return Err(invalid("plan lacks bounded journal progress headroom"));
    }
    // This deliberately overestimates every possible valid inspection: maximal
    // progress lists, all path conflicts, and one bounded reconstruction error.
    let mut conflicts: Vec<_> = plan
        .changes
        .iter()
        .map(|c| format!("{}: unexpected or reverted participant image", c.path))
        .collect();
    conflicts.push("x".repeat(MAX_DIAGNOSTIC_BYTES * 6)); // JSON escaping can expand each byte sixfold.
    let envelope = ArchiveInspection {
        version: VERSION,
        operation_id: plan.operation_id.clone(),
        plan: plan.clone(),
        journal,
        states: plan
            .changes
            .iter()
            .map(|c| ArchiveFileState {
                path: c.path.clone(),
                state: "unknown".into(),
            })
            .collect(),
        conflicts,
        recovery_allowed: false,
        completed: false,
        inspection_digest: "x".repeat(71),
    };
    if serde_json::to_vec(&envelope)?
        .len()
        .checked_add(1024)
        .is_none_or(|size| size > MAX_INSPECTION_BYTES)
    {
        return Err(invalid(
            "plan lacks compact inspection/result serialization headroom",
        ));
    }
    Ok(())
}

fn sync_directory(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

fn private_directory(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(_) => {
            let metadata = checked_metadata(path)?;
            if !metadata.is_dir() || metadata_mode(&metadata)? != 0o700 {
                return Err(invalid("archive private directory must have mode 0700"));
            }
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                fs::DirBuilder::new().mode(0o700).create(path)?;
            }
            #[cfg(not(unix))]
            return Err(invalid("private directories unsupported on this platform"));
            sync_directory(
                path.parent()
                    .ok_or_else(|| invalid("directory has no parent"))?,
            )
        }
        Err(error) => Err(error),
    }
}

fn open_private_new(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).read(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    if metadata_mode(&file.metadata()?)? != 0o600 {
        return Err(invalid("private file permissions mismatch"));
    }
    Ok(file)
}

fn private_read(path: &Path, limit: usize) -> io::Result<Vec<u8>> {
    if metadata_mode(&checked_metadata(path)?)? != 0o600 {
        return Err(invalid("archive private file must have mode 0600"));
    }
    read_bounded(path, limit)
}

struct Locks {
    _exclusive: File,
    compatibility: PathBuf,
    marker: String,
}

fn ticket_marker(bytes: &[u8]) -> bool {
    std::str::from_utf8(bytes)
        .ok()
        .and_then(|value| value.strip_prefix(OWNER_PREFIX))
        .and_then(|value| value.strip_suffix('\n'))
        .is_some_and(|value| {
            value
                .split_once(':')
                .is_some_and(|(op, nonce)| valid_operation(op) && valid_operation(nonce))
        })
}

impl Drop for Locks {
    fn drop(&mut self) {
        // Never delete a todo-capture marker or a marker another process replaced.
        if read_bounded(&self.compatibility, 256).is_ok_and(|bytes| bytes == self.marker.as_bytes())
        {
            let _ = fs::remove_file(&self.compatibility);
            if let Some(parent) = self.compatibility.parent() {
                let _ = sync_directory(parent);
            }
        }
    }
}

fn acquire(context: &ArchiveContext, operation: &str) -> io::Result<Locks> {
    let root = root(context)?;
    let mw = root.join(".mw");
    match fs::symlink_metadata(&mw) {
        Ok(_) => {
            if !checked_metadata(&mw)?.is_dir() {
                return Err(invalid(".mw is not an ordinary directory"));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => private_directory(&mw)?,
        Err(error) => return Err(error),
    }
    let path = mw.join("ticket-archive.lock");
    let exclusive = match open_private_new(&path) {
        Ok(file) => {
            file.sync_all()?;
            sync_directory(&mw)?;
            file
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            private_read(&path, 256)?;
            OpenOptions::new().read(true).write(true).open(&path)?
        }
        Err(error) => return Err(error),
    };
    exclusive
        .try_lock()
        .map_err(|e| io::Error::other(format!("ticket archive lock unavailable: {e}")))?;
    if !same_file(&exclusive.metadata()?, &checked_metadata(&path)?) {
        return Err(invalid("ticket archive lock identity changed"));
    }
    let compatibility = mw.join("todos.lock");
    if compatibility.try_exists()? {
        let bytes = read_bounded(&compatibility, 256)?;
        if !ticket_marker(&bytes) {
            return Err(invalid(
                "todo mutation lock is held; never remove an ordinary todo lock",
            ));
        }
        // Exclusive OS lock proves this strict ticket-owned marker is stale.
        fs::remove_file(&compatibility)?;
        sync_directory(&mw)?;
    }
    let marker = format!("{OWNER_PREFIX}{operation}:{}\n", random_operation()?);
    // Guard before any possible publication, including persist's error paths.
    // Never expose an empty or partially written todos.lock to todo writers.
    let locks = Locks {
        _exclusive: exclusive,
        compatibility,
        marker,
    };
    checkpoint("lock_before_setup")?;
    let mut stage = tempfile::Builder::new()
        .prefix(".ticket-lock-")
        .suffix(".bin")
        .tempfile_in(&mw)?;
    checkpoint("lock_after_stage_create")?;
    set_mode(stage.as_file(), 0o600)?;
    stage.write_all(locks.marker.as_bytes())?;
    stage.as_file().sync_all()?;
    checkpoint("lock_before_publish")?;
    let _published = stage
        .persist_noclobber(&locks.compatibility)
        .map_err(|error| error.error)?;
    checkpoint("lock_after_publish")?;
    sync_directory(&mw)?;
    Ok(locks)
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u32,
    plan: ArchivePlan,
}

fn journal_path(context: &ArchiveContext, operation: &str) -> io::Result<PathBuf> {
    if !valid_operation(operation) {
        return Err(invalid("invalid operation ID"));
    }
    Ok(root(context)?.join(".mw/ticket-archive").join(operation))
}

fn validate_private_ancestors(context: &ArchiveContext, operation: &str) -> io::Result<PathBuf> {
    let root = root(context)?;
    let mw = root.join(".mw");
    if !checked_metadata(&mw)?.is_dir() {
        return Err(invalid("unsafe .mw directory"));
    }
    let parent = mw.join("ticket-archive");
    let path = journal_path(context, operation)?;
    for directory in [&parent, &path] {
        let metadata = checked_metadata(directory)?;
        if !metadata.is_dir() || metadata_mode(&metadata)? != 0o700 {
            return Err(invalid("unsafe private journal directory"));
        }
    }
    Ok(path)
}

fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = open_private_new(path)?;
    checkpoint("private_after_create")?;
    let split = bytes.len() / 2;
    file.write_all(&bytes[..split])?;
    checkpoint("private_after_partial_write")?;
    file.write_all(&bytes[split..])?;
    file.sync_all()
}

fn step_receipt(plan: &ArchivePlan, step: &str) -> Vec<u8> {
    format!(
        "mw-ticket-archive-step:v1\n{}\n{}\n{step}\n",
        plan.operation_id, plan.plan_digest
    )
    .into_bytes()
}

fn save_progress(directory: &Path, journal: &ArchiveJournal) -> io::Result<()> {
    let mut stage = tempfile::Builder::new()
        .prefix(".progress-")
        .suffix(".bin")
        .tempfile_in(directory)?;
    set_mode(stage.as_file(), 0o600)?;
    serde_json::to_writer(&mut stage, journal)?;
    stage.as_file().sync_all()?;
    stage
        .persist(directory.join("progress.json"))
        .map_err(|e| e.error)?;
    sync_directory(directory)
}

fn initialize(context: &ArchiveContext, plan: &ArchivePlan) -> io::Result<ArchiveJournal> {
    checkpoint("before_journal")?;
    let parent = root(context)?.join(".mw/ticket-archive");
    private_directory(&parent)?;
    let directory = journal_path(context, &plan.operation_id)?;
    // Never reuse an incomplete or existing operation namespace.
    if directory.try_exists()? {
        return Err(invalid(
            "operation journal already exists; rerun mw tickets archive to handle unfinished work",
        ));
    }
    // One reserved, unpublished slot, reused only under the exclusive lock.
    // A process can die at any byte of setup without creating history authority.
    let preparation = root(context)?.join(".mw/ticket-archive-preparing");
    private_directory(&preparation)?;
    let mut abandoned = Vec::new();
    for (count, entry) in fs::read_dir(&preparation)?.enumerate() {
        if count >= MAX_CHANGES * 2 + 2 {
            return Err(invalid("too many unpublished journal entries"));
        }
        let entry = entry?;
        let name = entry.file_name();
        let name = name
            .to_str()
            .ok_or_else(|| invalid("unknown preparation entry"))?;
        let image_name = (0..MAX_CHANGES).any(|index| {
            name == format!("{index:03}-before.bin") || name == format!("{index:03}-after.bin")
        });
        if !image_name && !matches!(name, "manifest.json" | "progress.json") {
            return Err(invalid("unknown unpublished journal entry"));
        }
        private_read(&entry.path(), MAX_PLAN_BYTES + 1024)?;
        abandoned.push(entry.path());
    }
    for path in abandoned {
        fs::remove_file(path)?;
    }
    sync_directory(&preparation)?;
    checkpoint("init_after_directory")?;
    for (index, change) in plan.changes.iter().enumerate() {
        for (side, image) in [("before", &change.before), ("after", &change.after)] {
            if let Some(image) = image {
                write_private(
                    &preparation.join(format!("{index:03}-{side}.bin")),
                    image.content.as_bytes(),
                )?;
                checkpoint("init_after_image")?;
            }
        }
    }
    write_private(
        &preparation.join("manifest.json"),
        &serde_json::to_vec(&Manifest {
            version: VERSION,
            plan: plan.clone(),
        })?,
    )?;
    checkpoint("init_after_manifest")?;
    let journal = ArchiveJournal {
        version: VERSION,
        operation_id: plan.operation_id.clone(),
        phase: "publishing".into(),
        published: Vec::new(),
        pruned: Vec::new(),
        pruning: None,
        completed: false,
    };
    write_private(
        &preparation.join("progress.json"),
        &serde_json::to_vec(&journal)?,
    )?;
    checkpoint("init_after_progress")?;
    sync_directory(&preparation)?;
    checkpoint("init_before_publish")?;
    if fs::symlink_metadata(&directory).is_ok() {
        return Err(invalid("operation journal appeared during preparation"));
    }
    fs::rename(&preparation, &directory)?;
    // Rename crosses two directories; persist both sides before any note write.
    sync_directory(&parent)?;
    sync_directory(&root(context)?.join(".mw"))?;
    checkpoint("init_after_publish")?;
    checkpoint("after_journal")?;
    Ok(journal)
}

fn load(context: &ArchiveContext, operation: &str) -> io::Result<(ArchivePlan, ArchiveJournal)> {
    load_with_binding(context, operation, true)
}

fn load_with_binding(
    context: &ArchiveContext,
    operation: &str,
    bind_current: bool,
) -> io::Result<(ArchivePlan, ArchiveJournal)> {
    let directory = validate_private_ancestors(context, operation)?;
    let manifest: Manifest = serde_json::from_slice(&private_read(
        &directory.join("manifest.json"),
        MAX_PLAN_BYTES + 1024,
    )?)?;
    if manifest.version != VERSION || manifest.plan.operation_id != operation {
        return Err(invalid("invalid journal manifest identity"));
    }
    let plan = manifest.plan;
    validate_plan_data(if bind_current { context } else { &plan.context }, &plan)?;
    let mut allowed = BTreeSet::from(["manifest.json".to_string(), "progress.json".to_string()]);
    for (index, change) in plan.changes.iter().enumerate() {
        for (side, image) in [("before", &change.before), ("after", &change.after)] {
            if let Some(image) = image {
                let name = format!("{index:03}-{side}.bin");
                if private_read(&directory.join(&name), MAX_FILE_BYTES)? != image.content.as_bytes()
                {
                    return Err(invalid(
                        "immutable journal image does not match canonical plan",
                    ));
                }
                allowed.insert(name);
            }
        }
    }
    let mut journal: ArchiveJournal = serde_json::from_slice(&private_read(
        &directory.join("progress.json"),
        MAX_PLAN_BYTES,
    )?)?;
    validate_progress(&plan, &journal)?;
    let mut intents = Vec::new();
    for change in prune_order(&plan) {
        let index = plan
            .changes
            .iter()
            .position(|c| c.path == change.path)
            .ok_or_else(|| invalid("missing prune change"))?;
        let name = format!("{index:03}-prune-intent.bin");
        if fs::symlink_metadata(directory.join(&name)).is_ok() {
            if private_read(&directory.join(&name), 16 * 1024)?
                != step_receipt(&plan, &format!("prune:{}", change.path))
            {
                return Err(invalid("immutable prune-intent receipt mismatch"));
            }
            allowed.insert(name);
            intents.push(change.path.clone());
        }
    }
    let prune_paths: Vec<_> = prune_order(&plan).iter().map(|c| c.path.clone()).collect();
    if !prune_paths.starts_with(&intents)
        || !intents.starts_with(&journal.pruned)
        || journal
            .pruning
            .as_ref()
            .is_some_and(|p| intents.get(journal.pruned.len()) != Some(p))
    {
        return Err(invalid("prune receipts and recorded progress disagree"));
    }
    let completion_present = fs::symlink_metadata(directory.join("completed.bin")).is_ok();
    if completion_present {
        if private_read(&directory.join("completed.bin"), 4096)? != step_receipt(&plan, "completed")
        {
            return Err(invalid("immutable completion receipt mismatch"));
        }
        allowed.insert("completed.bin".into());
        if intents != prune_paths {
            return Err(invalid(
                "completion receipt lacks all immutable prune receipts",
            ));
        }
        // Immutable completion can precede the progress rename, or survive replay
        // of an older progress file. It grants no writes: all final participants
        // must still verify in current_states before a completed no-op is allowed.
        journal.published = publication_order(&plan)
            .iter()
            .map(|c| c.path.clone())
            .collect();
        journal.pruned = prune_paths;
        journal.pruning = None;
        journal.phase = "completed".into();
        journal.completed = true;
    } else {
        if journal.completed {
            return Err(invalid(
                "completed progress lacks immutable completion receipt",
            ));
        }
        if intents.len() > journal.pruned.len() + 1
            || (!intents.is_empty() && journal.phase != "pruning")
        {
            return Err(invalid(
                "immutable prune evidence is not the next forward step",
            ));
        }
        if let Some(next) = intents.get(journal.pruned.len()) {
            journal.pruning = Some(next.clone());
        }
    }
    for (count, entry) in fs::read_dir(&directory)?.enumerate() {
        if count > MAX_CHANGES * 3 + 32 {
            return Err(invalid("too many journal entries"));
        }
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| invalid("unknown journal filename"))?;
        if name == "outputs" {
            validate_outputs(&entry.path(), &plan)?;
            continue;
        }
        // A crash can leave a progress tempfile; it is never write authority.
        if !allowed.contains(&name) && !(name.starts_with(".progress-") && name.ends_with(".bin")) {
            return Err(invalid("unknown journal entry"));
        }
        private_read(&entry.path(), MAX_PLAN_BYTES + 1024)?;
    }
    validate_progress(&plan, &journal)?;
    Ok((plan, journal))
}

fn publication_order(plan: &ArchivePlan) -> Vec<&FileChange> {
    let mut changes: Vec<_> = plan.changes.iter().filter(|c| c.after.is_some()).collect();
    // All creates precede replacements; selected destinations precede new hubs.
    changes.sort_by_key(|c| {
        (
            c.before.is_some(),
            !plan.moves.iter().any(|m| m.destination == c.path),
            c.path.as_str(),
        )
    });
    changes
}

fn prune_order(plan: &ArchivePlan) -> Vec<&FileChange> {
    let mut changes: Vec<_> = plan.changes.iter().filter(|c| c.after.is_none()).collect();
    changes.sort_by_key(|c| &c.path);
    changes
}

fn validate_progress(plan: &ArchivePlan, journal: &ArchiveJournal) -> io::Result<()> {
    let publish: Vec<_> = publication_order(plan)
        .iter()
        .map(|c| c.path.clone())
        .collect();
    let prune: Vec<_> = prune_order(plan).iter().map(|c| c.path.clone()).collect();
    if journal.version != VERSION
        || journal.operation_id != plan.operation_id
        || !publish.starts_with(&journal.published)
        || !prune.starts_with(&journal.pruned)
        || (!journal.pruned.is_empty() && journal.published != publish)
        || !matches!(
            journal.phase.as_str(),
            "publishing" | "pruning" | "completed"
        )
        || (journal.phase == "publishing" && !journal.pruned.is_empty())
        || (journal.phase != "publishing" && journal.published != publish)
        || (journal.completed != (journal.phase == "completed"))
        || (journal.completed && journal.pruned != prune)
        || journal.pruning.as_ref().is_some_and(|path| {
            journal.phase != "pruning" || prune.get(journal.pruned.len()) != Some(path)
        })
    {
        return Err(invalid("invalid authoritative journal progress"));
    }
    Ok(())
}

fn current_states(
    context: &ArchiveContext,
    plan: &ArchivePlan,
    journal: &ArchiveJournal,
) -> io::Result<(Vec<ArchiveFileState>, Vec<String>)> {
    let root = root(context)?;
    let mut states = Vec::new();
    let mut conflicts = Vec::new();
    let publish_order = publication_order(plan);
    let next_publish = publish_order.get(journal.published.len()).map(|c| &c.path);
    let prune_order = prune_order(plan);
    let next_prune = prune_order.get(journal.pruned.len()).map(|c| &c.path);
    for change in &plan.changes {
        let current = image(&checked_path(&root, &change.path)?)?;
        let state = if current == change.after {
            if current.is_none() { "missing" } else { "post" }
        } else if current == change.before {
            if current.is_none() { "missing" } else { "pre" }
        } else if current.is_none() {
            "missing"
        } else {
            "unknown"
        };
        let finished = journal.completed
            || journal.published.contains(&change.path)
            || journal.pruned.contains(&change.path);
        let may_have_published =
            journal.phase == "publishing" && next_publish == Some(&change.path);
        let may_have_pruned = journal.phase == "pruning"
            && next_prune == Some(&change.path)
            && journal.pruning.as_ref() == Some(&change.path);
        let known = if finished {
            current == change.after
        } else if journal.pruning.as_ref() == Some(&change.path) {
            // Intent is persisted before unlink. Presence now cannot distinguish
            // an interrupted unlink from a restored source: never prune again.
            current.is_none()
        } else {
            current == change.before
                || ((may_have_published || may_have_pruned) && current == change.after)
        };
        if !known {
            conflicts.push(format!(
                "{}: unexpected or reverted participant image",
                change.path
            ));
        }
        states.push(ArchiveFileState {
            path: change.path.clone(),
            state: state.into(),
        });
    }
    Ok((states, conflicts))
}

fn reconstruct(context: &ArchiveContext, plan: &ArchivePlan) -> io::Result<()> {
    let mut snapshot = scan(context)?;
    for change in &plan.changes {
        match &change.before {
            Some(before) => {
                snapshot.notes.insert(change.path.clone(), before.clone());
            }
            None => {
                snapshot.notes.remove(&change.path);
            }
        }
    }
    for directory in &plan.directories {
        snapshot.directories.remove(directory);
    }
    let rebuilt = super::plan::build(context, &plan.request, &plan.operation_id, &snapshot)?;
    if &rebuilt != plan {
        return Err(invalid(
            "original snapshot no longer rederives the canonical journal plan (including inbound inventory)",
        ));
    }
    Ok(())
}

fn inspect_archive(context: &ArchiveContext, operation_id: &str) -> io::Result<ArchiveInspection> {
    let (plan, journal) = load(context, operation_id)?;
    let (states, mut conflicts) = current_states(context, &plan, &journal)?;
    if !journal.completed
        && conflicts.is_empty()
        && let Err(error) = reconstruct(context, &plan)
    {
        let mut diagnostic = error.to_string();
        if diagnostic.len() > MAX_DIAGNOSTIC_BYTES {
            let mut boundary = MAX_DIAGNOSTIC_BYTES;
            while !diagnostic.is_char_boundary(boundary) {
                boundary -= 1;
            }
            diagnostic.truncate(boundary);
        }
        conflicts.push(diagnostic);
    }
    let mut inspection = ArchiveInspection {
        version: VERSION,
        operation_id: operation_id.into(),
        plan,
        completed: journal.completed,
        journal,
        states,
        recovery_allowed: conflicts.is_empty(),
        conflicts,
        inspection_digest: String::new(),
    };
    inspection.inspection_digest = digest(&serde_json::to_vec(&inspection)?);
    if serde_json::to_vec(&inspection)?.len() > MAX_INSPECTION_BYTES {
        return Err(invalid("compact inspection exceeds serialization limit"));
    }
    Ok(inspection)
}

fn make_directories(context: &ArchiveContext, plan: &ArchivePlan) -> io::Result<()> {
    let root = root(context)?;
    let mut directories = plan.directories.clone();
    directories.sort_by_key(|p| (p.matches('/').count(), p.clone()));
    for relative in directories {
        let path = checked_path(&root, &relative)?;
        match fs::symlink_metadata(&path) {
            Ok(_) => {
                if !checked_metadata(&path)?.is_dir() {
                    return Err(invalid("planned directory collision"));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&path)?;
                sync_directory(
                    path.parent()
                        .ok_or_else(|| invalid("no directory parent"))?,
                )?;
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn stage_outputs(
    context: &ArchiveContext,
    plan: &ArchivePlan,
) -> io::Result<Vec<(String, tempfile::NamedTempFile)>> {
    let root = root(context)?;
    let directory = validate_private_ancestors(context, &plan.operation_id)?.join("outputs");
    private_directory(&directory)?;
    validate_outputs(&directory, plan)?;
    let mut staged = Vec::new();
    for change in publication_order(plan) {
        let path = checked_path(&root, &change.path)?;
        if image(&path)? == change.after {
            continue;
        }
        let after = change
            .after
            .as_ref()
            .ok_or_else(|| invalid("missing output"))?;
        let index = plan
            .changes
            .iter()
            .position(|c| c.path == change.path)
            .ok_or_else(|| invalid("missing output change"))?;
        let stage_path = directory.join(format!("{index:03}.bin"));
        // Only this exact plan-owned private slot can be rebuilt. Never claim
        // anonymous same-parent prefix matches or use partial bytes as authority.
        if fs::symlink_metadata(&stage_path).is_ok() {
            fs::remove_file(&stage_path)?;
        }
        let file = open_private_new(&stage_path)?;
        let mut stage = tempfile::NamedTempFile::from_parts(
            file,
            tempfile::TempPath::try_from_path(stage_path)?,
        );
        checkpoint("stage_after_create")?;
        let split = after.content.len() / 2;
        stage.write_all(&after.content.as_bytes()[..split])?;
        checkpoint("stage_after_partial_write")?;
        stage.write_all(&after.content.as_bytes()[split..])?;
        set_mode(stage.as_file(), after.mode)?;
        stage.as_file().sync_all()?;
        checkpoint("stage_after_sync")?;
        staged.push((change.path.clone(), stage));
    }
    sync_directory(&directory)?;
    checkpoint("stage_after_all")?;
    Ok(staged)
}

fn validate_outputs(directory: &Path, plan: &ArchivePlan) -> io::Result<()> {
    let metadata = checked_metadata(directory)?;
    if !metadata.is_dir() || metadata_mode(&metadata)? != 0o700 {
        return Err(invalid("unsafe private output staging directory"));
    }
    for (count, entry) in fs::read_dir(directory)?.enumerate() {
        if count >= MAX_CHANGES {
            return Err(invalid("too many private output stages"));
        }
        let entry = entry?;
        let name = entry.file_name();
        let after = plan
            .changes
            .iter()
            .enumerate()
            .find_map(|(index, change)| {
                (name == std::ffi::OsStr::new(&format!("{index:03}.bin")))
                    .then_some(change.after.as_ref())
                    .flatten()
            })
            .ok_or_else(|| invalid("unknown private output stage"))?;
        let metadata = checked_metadata(&entry.path())?;
        let mode = metadata_mode(&metadata)?;
        if !metadata.is_file()
            || metadata.len() > after.content.len() as u64
            || (mode != 0o600 && mode != after.mode)
        {
            return Err(invalid("unsafe or oversized private output stage"));
        }
    }
    Ok(())
}

fn ensure_pending_valid(
    context: &ArchiveContext,
    plan: &ArchivePlan,
    journal: &ArchiveJournal,
) -> io::Result<()> {
    let (_, conflicts) = current_states(context, plan, journal)?;
    if !conflicts.is_empty() {
        return Err(invalid(conflicts.join("; ")));
    }
    reconstruct(context, plan)
}

fn execute(
    context: &ArchiveContext,
    plan: &ArchivePlan,
    mut journal: ArchiveJournal,
) -> io::Result<ArchiveResult> {
    let root = root(context)?;
    let directory = validate_private_ancestors(context, &plan.operation_id)?;
    ensure_pending_valid(context, plan, &journal)?;
    let (_, entries) = scan_counted(context)?;
    entry_headroom(context, plan, entries)?;
    make_directories(context, plan)?;
    let mut staged = stage_outputs(context, plan)?;
    ensure_pending_valid(context, plan, &journal)?;
    for change in publication_order(plan) {
        if journal.published.contains(&change.path) {
            continue;
        }
        ensure_pending_valid(context, plan, &journal)?;
        let path = checked_path(&root, &change.path)?;
        let existing = image(&path)?;
        if existing != change.after {
            if existing != change.before {
                return Err(invalid("publication target changed"));
            }
            let position = staged
                .iter()
                .position(|(p, _)| p == &change.path)
                .ok_or_else(|| invalid("missing staged output"))?;
            let (_, stage) = staged.remove(position);
            checkpoint(if change.before.is_none() {
                "before_destination_publish"
            } else {
                "before_link_replace"
            })?;
            ensure_pending_valid(context, plan, &journal)?;
            // The final check is not a CAS against arbitrary external editors.
            if image(&checked_path(&root, &change.path)?)? != change.before {
                return Err(invalid("publication target changed after staging"));
            }
            if change.before.is_none() {
                stage.persist_noclobber(&path).map_err(|e| e.error)?;
            } else {
                stage.persist(&path).map_err(|e| e.error)?;
            }
            sync_directory(path.parent().ok_or_else(|| invalid("no output parent"))?)?;
            sync_directory(&directory.join("outputs"))?;
            checkpoint(if change.before.is_none() {
                "after_destination_publish"
            } else {
                "after_link_replace"
            })?;
        }
        journal.published.push(change.path.clone());
        save_progress(&directory, &journal)?;
    }
    journal.phase = "pruning".into();
    save_progress(&directory, &journal)?;
    for change in prune_order(plan) {
        if journal.pruned.contains(&change.path) {
            continue;
        }
        // Every output and the complete inbound inventory is rechecked before
        // each destructive step; no rollback ever overwrites an editor's image.
        ensure_pending_valid(context, plan, &journal)?;
        let path = checked_path(&root, &change.path)?;
        if image(&path)?.is_some() {
            checkpoint("before_source_prune")?;
            ensure_pending_valid(context, plan, &journal)?;
            if image(&checked_path(&root, &change.path)?)? != change.before {
                return Err(invalid("source changed before prune"));
            }
            journal.pruning = Some(change.path.clone());
            let index = plan
                .changes
                .iter()
                .position(|c| c.path == change.path)
                .ok_or_else(|| invalid("source missing from plan"))?;
            write_private(
                &directory.join(format!("{index:03}-prune-intent.bin")),
                &step_receipt(plan, &format!("prune:{}", change.path)),
            )?;
            sync_directory(&directory)?;
            checkpoint("after_prune_receipt_before_progress")?;
            save_progress(&directory, &journal)?;
            checkpoint("after_prune_intent")?;
            let mut before_unlink = journal.clone();
            before_unlink.pruning = None;
            ensure_pending_valid(context, plan, &before_unlink)?;
            if image(&checked_path(&root, &change.path)?)? != change.before {
                return Err(invalid("source changed after durable prune intent"));
            }
            fs::remove_file(&path)?;
            sync_directory(path.parent().ok_or_else(|| invalid("no source parent"))?)?;
            checkpoint("after_source_prune")?;
        }
        journal.pruned.push(change.path.clone());
        journal.pruning = None;
        save_progress(&directory, &journal)?;
    }
    ensure_pending_valid(context, plan, &journal)?;
    checkpoint("before_complete")?;
    write_private(
        &directory.join("completed.bin"),
        &step_receipt(plan, "completed"),
    )?;
    sync_directory(&directory)?;
    checkpoint("after_completed_receipt_before_progress")?;
    journal.phase = "completed".into();
    journal.completed = true;
    save_progress(&directory, &journal)?;
    sync_directory(&directory)?;
    sync_directory(
        directory
            .parent()
            .ok_or_else(|| invalid("no journal parent"))?,
    )?;
    checkpoint("after_complete")?;
    result(inspect_archive(context, &plan.operation_id)?)
}

fn result(inspection: ArchiveInspection) -> io::Result<ArchiveResult> {
    if !inspection.completed || !inspection.recovery_allowed {
        return Err(invalid("final participant verification failed"));
    }
    let result = ArchiveResult {
        version: VERSION,
        operation_id: inspection.operation_id.clone(),
        completed: true,
        index_refresh_required: true,
        inspection,
    };
    if serde_json::to_vec(&result)?.len() > MAX_INSPECTION_BYTES {
        return Err(invalid(
            "compact archive result exceeds serialization limit",
        ));
    }
    Ok(result)
}

fn operation_error(context: &ArchiveContext, operation: &str, error: io::Error) -> io::Error {
    let phase = validate_private_ancestors(context, operation)
        .and_then(|directory| private_read(&directory.join("progress.json"), MAX_PLAN_BYTES))
        .and_then(|bytes| serde_json::from_slice::<ArchiveJournal>(&bytes).map_err(io::Error::from))
        .ok()
        .filter(|journal| {
            matches!(
                journal.phase.as_str(),
                "publishing" | "pruning" | "completed"
            )
        })
        .map_or_else(
            || "validation/journal-setup".to_owned(),
            |journal| journal.phase,
        );
    io::Error::new(
        error.kind(),
        format!(
            "ticket archive operation {operation} stopped in phase {phase}: {error}; resolve the reported file conflict and rerun mw tickets archive (no rollback performed)"
        ),
    )
}

#[cfg(test)]
fn commit_archive(context: &ArchiveContext, plan: &ArchivePlan) -> io::Result<ArchiveResult> {
    if !valid_operation(&plan.operation_id) {
        return Err(invalid("invalid archive operation ID"));
    }
    validate_plan(context, plan)
        .map_err(|error| operation_error(context, &plan.operation_id, error))?;
    // A verified completed receipt grants no write authority and needs no locks.
    // In particular it must never prune a source that subsequently reappears.
    if journal_path(context, &plan.operation_id)?.try_exists()? {
        let inspection = inspect_archive(context, &plan.operation_id)
            .map_err(|error| operation_error(context, &plan.operation_id, error))?;
        if &inspection.plan != plan {
            return Err(operation_error(
                context,
                &plan.operation_id,
                invalid("existing operation has a different plan"),
            ));
        }
        if inspection.completed {
            return result(inspection)
                .map_err(|error| operation_error(context, &plan.operation_id, error));
        }
    } else {
        let (_, entries) = scan_counted(context)?;
        entry_headroom(context, plan, entries)?;
    }
    let outcome = (|| {
        let _locks = acquire(context, &plan.operation_id)?;
        if journal_path(context, &plan.operation_id)?.try_exists()? {
            let inspection = inspect_archive(context, &plan.operation_id)?;
            if &inspection.plan != plan {
                return Err(invalid("existing operation has a different plan"));
            }
            if inspection.completed {
                return result(inspection);
            }
            return Err(invalid(
                "unfinished operation must be resumed by rerunning mw tickets archive",
            ));
        }
        let (snapshot, entries) = scan_counted(context)?;
        let rebuilt = super::plan::build(context, &plan.request, &plan.operation_id, &snapshot)?;
        if &rebuilt != plan {
            return Err(invalid(
                "vault no longer matches the checked batch; rerun mw tickets archive",
            ));
        }
        entry_headroom(context, plan, entries)?;
        let journal = initialize(context, plan)?;
        execute(context, plan, journal)
    })();
    outcome.map_err(|error| operation_error(context, &plan.operation_id, error))
}

#[cfg(test)]
fn recover_archive(
    context: &ArchiveContext,
    inspection: &ArchiveInspection,
) -> io::Result<ArchiveResult> {
    if inspection.version != VERSION || !valid_operation(&inspection.operation_id) {
        return Err(invalid("invalid inspection identity"));
    }
    if inspection.completed {
        let fresh = inspect_archive(context, &inspection.operation_id)
            .map_err(|error| operation_error(context, &inspection.operation_id, error))?;
        if &fresh != inspection {
            return Err(operation_error(
                context,
                &inspection.operation_id,
                invalid("completed inspection no longer exactly matches"),
            ));
        }
        return result(fresh)
            .map_err(|error| operation_error(context, &inspection.operation_id, error));
    }
    let outcome = (|| {
        let _locks = acquire(context, &inspection.operation_id)?;
        let fresh = inspect_archive(context, &inspection.operation_id)?;
        if &fresh != inspection {
            return Err(invalid(
                "unfinished operation changed; rerun mw tickets archive",
            ));
        }
        if !fresh.recovery_allowed {
            return Err(invalid("inspection has conflicts; no writes allowed"));
        }
        if fresh.completed {
            return result(fresh);
        }
        execute(context, &fresh.plan, fresh.journal)
    })();
    outcome.map_err(|error| operation_error(context, &inspection.operation_id, error))
}

#[cfg(test)]
type EditorHook = Box<dyn FnMut(&str)>;

#[cfg(test)]
thread_local! {
    static FAULT: std::cell::RefCell<Option<&'static str>> = const { std::cell::RefCell::new(None) };
    static EDITOR: std::cell::RefCell<Option<EditorHook>> = const { std::cell::RefCell::new(None) };
}

fn checkpoint(stage: &str) -> io::Result<()> {
    #[cfg(test)]
    EDITOR.with(|editor| {
        if let Some(editor) = editor.borrow_mut().as_mut() {
            editor(stage);
        }
    });
    #[cfg(test)]
    if FAULT.with(|fault| {
        let mut fault = fault.borrow_mut();
        if *fault == Some(stage) {
            *fault = None;
            true
        } else {
            false
        }
    }) {
        return Err(io::Error::other(format!("injected fault: {stage}")));
    }
    let _ = stage;
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    struct Fixture {
        _temp: tempfile::TempDir,
        root: PathBuf,
        ctx: ArchiveContext,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().expect("tempdir");
            let root = temp.path().join("vault");
            fs::create_dir(&root).expect("root");
            fs::create_dir(root.join("project")).expect("project");
            fs::create_dir(root.join("archive")).expect("archive");
            fs::write(
                root.join("project/hub.md"),
                "---\nid: project\n---\n\n# Project\n",
            )
            .expect("hub");
            fs::write(root.join("project/ticket.md"), "---\nid: ARC-0001\ndomains: [ticket]\nstatus: done\ncompleted_at: 2024-02-29\n---\n\n# Ticket\n\n[evidence](evidence.txt)\n").expect("ticket");
            fs::write(root.join("project/evidence.txt"), "asset remains").expect("asset");
            fs::write(root.join("README.md"), "[ticket](project/ticket.md)\n").expect("readme");
            fs::set_permissions(
                root.join("project/ticket.md"),
                fs::Permissions::from_mode(0o640),
            )
            .expect("mode");
            let ctx = ArchiveContext::new(&root, &root.join("dashboard.md")).expect("context");
            Self {
                _temp: temp,
                root,
                ctx,
            }
        }

        fn plan(&self) -> ArchivePlan {
            plan_archive(
                &self.ctx,
                &ArchiveRequest {
                    ticket_ids: vec!["ARC-0001".into()],
                    archive_root: "archive".into(),
                },
            )
            .expect("plan")
        }

        fn fail(&self, stage: &'static str) -> ArchivePlan {
            let plan = self.plan();
            FAULT.with(|fault| *fault.borrow_mut() = Some(stage));
            let error = commit_archive(&self.ctx, &plan).expect_err("injected fault");
            assert!(error.to_string().contains(&plan.operation_id), "{error}");
            plan
        }

        fn notes(&self) -> VaultSnapshot {
            scan(&self.ctx).expect("scan")
        }
    }

    #[test]
    fn plan_is_read_only_and_context_is_bound() {
        let fixture = Fixture::new();
        let before = fixture.notes();
        let plan = fixture.plan();
        assert_eq!(fixture.notes(), before);
        assert!(!fixture.root.join(".mw").exists());
        let other = Fixture::new();
        assert!(commit_archive(&other.ctx, &plan).is_err());
        assert!(!other.root.join(".mw").exists());
        assert_eq!(plan.moves.len(), 1);
        assert_eq!(
            plan.moves[0].destination,
            "archive/y2024/completed-tickets/ticket.md"
        );
    }

    #[test]
    fn copy_first_faults_resume_without_lost_source_or_duplicate_copy() {
        for stage in [
            "after_journal",
            "before_destination_publish",
            "after_destination_publish",
            "before_link_replace",
            "after_link_replace",
            "before_source_prune",
            "after_source_prune",
            "before_complete",
            "after_completed_receipt_before_progress",
            "after_complete",
        ] {
            let fixture = Fixture::new();
            let plan = fixture.fail(stage);
            let source = fixture.root.join("project/ticket.md");
            let destination = fixture.root.join(&plan.moves[0].destination);
            assert!(
                source.exists() || destination.exists(),
                "lost source at {stage}"
            );
            let inspection = inspect_archive(&fixture.ctx, &plan.operation_id).expect(stage);
            assert!(
                inspection.recovery_allowed,
                "{stage}: {:?}",
                inspection.conflicts
            );
            let result = recover_archive(&fixture.ctx, &inspection).expect(stage);
            assert!(result.completed);
            assert!(!source.exists());
            assert!(destination.exists());
            assert_eq!(
                metadata_mode(&checked_metadata(&destination).expect("meta")).expect("mode"),
                0o640
            );
            assert_eq!(
                fs::read_to_string(fixture.root.join("project/evidence.txt")).expect("evidence"),
                "asset remains"
            );
            assert_eq!(
                fixture
                    .notes()
                    .notes
                    .values()
                    .filter(|image| image.content.contains("id: ARC-0001\n"))
                    .count(),
                1,
                "{stage}"
            );
            assert!(!fixture.root.join(".mw/todos.lock").exists());
        }
    }

    #[test]
    fn fault_before_journal_leaves_notes_intact_and_can_commit_again() {
        let fixture = Fixture::new();
        let before = fixture.notes();
        let plan = fixture.fail("before_journal");
        assert_eq!(fixture.notes(), before);
        assert!(
            !journal_path(&fixture.ctx, &plan.operation_id)
                .expect("journal path")
                .exists()
        );
        commit_archive(&fixture.ctx, &plan).expect("fresh retry");
    }

    #[test]
    fn tampered_plan_after_image_is_never_write_authority_even_with_new_digest() {
        let fixture = Fixture::new();
        let before = fixture.notes();
        let mut plan = fixture.plan();
        plan.changes
            .iter_mut()
            .find_map(|change| change.after.as_mut())
            .expect("after")
            .content
            .push_str("\nINJECTED\n");
        plan.plan_digest.clear();
        plan.plan_digest = digest(&serde_json::to_vec(&plan).expect("serialize"));
        assert!(commit_archive(&fixture.ctx, &plan).is_err());
        assert_eq!(fixture.notes(), before);
        assert!(!fixture.root.join(".mw/ticket-archive").exists());
    }

    #[test]
    fn new_incoming_note_and_changed_inventory_reject_stale_commit() {
        for new_file in [true, false] {
            let fixture = Fixture::new();
            let plan = fixture.plan();
            let path = if new_file { "incoming.md" } else { "README.md" };
            fs::write(
                fixture.root.join(path),
                "[new inbound](project/ticket.md)\n",
            )
            .expect("edit");
            let before = fixture.notes();
            assert!(commit_archive(&fixture.ctx, &plan).is_err());
            assert_eq!(fixture.notes(), before);
        }
    }

    #[test]
    fn pending_unknown_editor_image_and_new_incoming_block_all_further_writes() {
        for participant in [true, false] {
            let fixture = Fixture::new();
            let plan = fixture.fail("after_destination_publish");
            let path = if participant { "README.md" } else { "new.md" };
            fs::write(
                fixture.root.join(path),
                "editor's [ticket](project/ticket.md)\n",
            )
            .expect("edit");
            let before = fixture.notes();
            let inspection = inspect_archive(&fixture.ctx, &plan.operation_id).expect("inspect");
            assert!(!inspection.recovery_allowed);
            assert!(recover_archive(&fixture.ctx, &inspection).is_err());
            assert_eq!(fixture.notes(), before);
        }
    }

    #[test]
    fn frozen_inspection_must_match_exactly() {
        let fixture = Fixture::new();
        let plan = fixture.fail("after_journal");
        let mut inspection = inspect_archive(&fixture.ctx, &plan.operation_id).expect("inspect");
        inspection.inspection_digest.push('0');
        let before = fixture.notes();
        assert!(recover_archive(&fixture.ctx, &inspection).is_err());
        assert_eq!(fixture.notes(), before);
    }

    #[test]
    fn editor_at_prune_boundary_blocks_before_source_removal() {
        let fixture = Fixture::new();
        let plan = fixture.plan();
        let destination = fixture.root.join(&plan.moves[0].destination);
        EDITOR.with(|editor| {
            *editor.borrow_mut() = Some(Box::new(move |stage| {
                if stage == "before_source_prune" {
                    fs::write(&destination, "external editor content").expect("editor");
                }
            }))
        });
        let result = commit_archive(&fixture.ctx, &plan);
        EDITOR.with(|editor| *editor.borrow_mut() = None);
        assert!(result.is_err());
        assert!(fixture.root.join("project/ticket.md").exists());
        assert!(
            !inspect_archive(&fixture.ctx, &plan.operation_id)
                .expect("inspect")
                .recovery_allowed
        );
    }

    #[test]
    fn new_inbound_at_replace_boundary_prevents_that_replacement() {
        let fixture = Fixture::new();
        let plan = fixture.plan();
        let incoming = fixture.root.join("new.md");
        let before_readme = fs::read(fixture.root.join("README.md")).expect("readme");
        EDITOR.with(|editor| {
            *editor.borrow_mut() = Some(Box::new(move |stage| {
                if stage == "before_link_replace" {
                    fs::write(&incoming, "[new](project/ticket.md)").expect("editor");
                }
            }))
        });
        let result = commit_archive(&fixture.ctx, &plan);
        EDITOR.with(|editor| *editor.borrow_mut() = None);
        assert!(result.is_err());
        assert_eq!(
            fs::read(fixture.root.join("README.md")).expect("readme"),
            before_readme
        );
        assert!(fixture.root.join("project/ticket.md").exists());
    }

    #[test]
    fn corrupt_or_missing_immutable_images_refuse_read_only_inspection() {
        for missing in [true, false] {
            let fixture = Fixture::new();
            let plan = fixture.fail("after_journal");
            let directory = journal_path(&fixture.ctx, &plan.operation_id).expect("directory");
            let backup = fs::read_dir(&directory)
                .expect("read dir")
                .map(|e| e.expect("entry").path())
                .find(|p| p.extension().is_some_and(|s| s == "bin"))
                .expect("backup");
            if missing {
                fs::remove_file(&backup).expect("remove");
            } else {
                fs::write(&backup, b"tamper").expect("tamper");
            }
            let before = fixture.notes();
            assert!(inspect_archive(&fixture.ctx, &plan.operation_id).is_err());
            assert_eq!(fixture.notes(), before);
        }
    }

    #[test]
    fn coherently_tampered_journal_is_not_an_arbitrary_write_api() {
        let fixture = Fixture::new();
        let mut plan = fixture.fail("after_journal");
        let directory = journal_path(&fixture.ctx, &plan.operation_id).expect("directory");
        let (index, change) = plan
            .changes
            .iter_mut()
            .enumerate()
            .find(|(_, change)| change.before.is_none())
            .expect("create");
        change.after.as_mut().expect("after").content = "ATTACKER CHOSEN POSTIMAGE\n".into();
        fs::write(
            directory.join(format!("{index:03}-after.bin")),
            change.after.as_ref().expect("after").content.as_bytes(),
        )
        .expect("tamper backup");
        plan.plan_digest.clear();
        plan.plan_digest = digest(&serde_json::to_vec(&plan).expect("serialize"));
        fs::write(
            directory.join("manifest.json"),
            serde_json::to_vec(&Manifest {
                version: VERSION,
                plan: plan.clone(),
            })
            .expect("json"),
        )
        .expect("tamper manifest");
        let before = fixture.notes();
        let inspection = inspect_archive(&fixture.ctx, &plan.operation_id)
            .expect("structurally valid inspection");
        assert!(!inspection.recovery_allowed);
        assert!(recover_archive(&fixture.ctx, &inspection).is_err());
        assert_eq!(fixture.notes(), before);
    }

    #[test]
    fn invalid_progress_and_manifest_context_refuse_recovery() {
        for bad_progress in [true, false] {
            let fixture = Fixture::new();
            let plan = fixture.fail("after_journal");
            let directory = journal_path(&fixture.ctx, &plan.operation_id).expect("directory");
            if bad_progress {
                let (_, mut progress) = load(&fixture.ctx, &plan.operation_id).expect("load");
                progress.pruned.push("project/ticket.md".into());
                save_progress(&directory, &progress).expect("tamper");
            } else {
                let mut manifest: Manifest = serde_json::from_slice(
                    &fs::read(directory.join("manifest.json")).expect("read"),
                )
                .expect("manifest");
                manifest.plan.context.protected_paths.clear();
                fs::write(
                    directory.join("manifest.json"),
                    serde_json::to_vec(&manifest).expect("json"),
                )
                .expect("tamper");
            }
            let before = fixture.notes();
            assert!(inspect_archive(&fixture.ctx, &plan.operation_id).is_err());
            assert_eq!(fixture.notes(), before);
        }
    }

    #[test]
    fn completed_receipt_never_reprunes_a_restored_source() {
        let fixture = Fixture::new();
        let plan = fixture.plan();
        let result = commit_archive(&fixture.ctx, &plan).expect("commit");
        let before = plan
            .changes
            .iter()
            .find(|change| change.path == "project/ticket.md")
            .expect("source")
            .before
            .as_ref()
            .expect("before");
        fs::write(fixture.root.join("project/ticket.md"), &before.content).expect("restore");
        fs::set_permissions(
            fixture.root.join("project/ticket.md"),
            fs::Permissions::from_mode(before.mode),
        )
        .expect("mode");
        let restored = fixture.notes();
        let inspection = inspect_archive(&fixture.ctx, &plan.operation_id).expect("inspect");
        assert!(inspection.completed);
        assert!(!inspection.recovery_allowed);
        assert!(commit_archive(&fixture.ctx, &plan).is_err());
        assert!(recover_archive(&fixture.ctx, &result.inspection).is_err());
        assert!(recover_archive(&fixture.ctx, &inspection).is_err());
        assert_eq!(fixture.notes(), restored);
    }

    #[test]
    fn multi_year_batch_stages_all_destinations_before_any_prune() {
        let fixture = Fixture::new();
        fs::write(fixture.root.join("project/second.md"), "---\nid: ARC-0002\ndomains: [ticket]\nstatus: done\ncompleted_at: 2025-01-01\n---\n\n[first](ticket.md)\n").expect("second");
        let plan = plan_archive(
            &fixture.ctx,
            &ArchiveRequest {
                ticket_ids: vec!["ARC-0001".into(), "ARC-0002".into()],
                archive_root: "archive".into(),
            },
        )
        .expect("batch");
        let destinations: Vec<_> = plan
            .moves
            .iter()
            .map(|movement| fixture.root.join(&movement.destination))
            .collect();
        EDITOR.with(|editor| {
            *editor.borrow_mut() = Some(Box::new(move |stage| {
                if stage == "before_source_prune" {
                    assert!(
                        destinations.iter().all(|p| p.exists()),
                        "all destinations must exist before any prune"
                    );
                }
            }))
        });
        let result = commit_archive(&fixture.ctx, &plan);
        EDITOR.with(|editor| *editor.borrow_mut() = None);
        result.expect("commit batch");
        assert!(!fixture.root.join("project/ticket.md").exists());
        assert!(!fixture.root.join("project/second.md").exists());
        assert!(
            fixture
                .root
                .join("archive/y2024/completed-tickets/ticket.md")
                .exists()
        );
        assert!(
            fixture
                .root
                .join("archive/y2025/completed-tickets/second.md")
                .exists()
        );
    }

    #[test]
    fn journal_is_private_and_inspection_does_not_mutate_receipt() {
        let fixture = Fixture::new();
        fs::set_permissions(
            fixture.root.join("archive"),
            fs::Permissions::from_mode(0o750),
        )
        .expect("existing parent mode");
        let plan = fixture.fail("after_journal");
        let directory = journal_path(&fixture.ctx, &plan.operation_id).expect("directory");
        assert_eq!(
            metadata_mode(&fs::metadata(&directory).expect("directory mode")).expect("mode"),
            0o700
        );
        let before: Vec<_> = fs::read_dir(&directory)
            .expect("entries")
            .map(|entry| {
                let entry = entry.expect("entry");
                let metadata = checked_metadata(&entry.path()).expect("metadata");
                assert_eq!(metadata_mode(&metadata).expect("mode"), 0o600);
                (
                    entry.path(),
                    metadata.modified().expect("modified"),
                    fs::read(entry.path()).expect("read"),
                )
            })
            .collect();
        let inspection = inspect_archive(&fixture.ctx, &plan.operation_id).expect("inspect");
        for (path, modified, bytes) in before {
            assert_eq!(
                fs::metadata(&path)
                    .expect("meta")
                    .modified()
                    .expect("mtime"),
                modified
            );
            assert_eq!(fs::read(path).expect("bytes"), bytes);
        }
        recover_archive(&fixture.ctx, &inspection).expect("resume");
        assert_eq!(
            metadata_mode(&fs::metadata(fixture.root.join("archive")).expect("parent"))
                .expect("mode"),
            0o750
        );
    }

    #[test]
    fn recorded_pruned_source_restoration_blocks_pending_recovery() {
        let fixture = Fixture::new();
        let plan = fixture.fail("before_complete");
        let source = plan
            .changes
            .iter()
            .find(|c| c.path == "project/ticket.md")
            .expect("source")
            .before
            .as_ref()
            .expect("before");
        fs::write(fixture.root.join("project/ticket.md"), &source.content)
            .expect("restored source");
        fs::set_permissions(
            fixture.root.join("project/ticket.md"),
            fs::Permissions::from_mode(source.mode),
        )
        .expect("mode");
        let before = fixture.notes();
        let inspection = inspect_archive(&fixture.ctx, &plan.operation_id).expect("inspect");
        assert!(!inspection.completed);
        assert!(!inspection.recovery_allowed);
        assert!(recover_archive(&fixture.ctx, &inspection).is_err());
        assert_eq!(fixture.notes(), before);
    }

    #[test]
    fn ambiguous_prune_intent_never_retries_removal_of_a_present_source() {
        for stage in ["after_prune_intent", "after_source_prune"] {
            let fixture = Fixture::new();
            let plan = fixture.fail(stage);
            let source = plan
                .changes
                .iter()
                .find(|c| c.path == "project/ticket.md")
                .expect("source")
                .before
                .as_ref()
                .expect("before");
            if stage == "after_source_prune" {
                fs::write(fixture.root.join("project/ticket.md"), &source.content)
                    .expect("restore");
                fs::set_permissions(
                    fixture.root.join("project/ticket.md"),
                    fs::Permissions::from_mode(source.mode),
                )
                .expect("mode");
            }
            let before = fixture.notes();
            let inspection = inspect_archive(&fixture.ctx, &plan.operation_id).expect("inspect");
            assert_eq!(
                inspection.journal.pruning.as_deref(),
                Some("project/ticket.md")
            );
            assert!(!inspection.recovery_allowed);
            assert!(recover_archive(&fixture.ctx, &inspection).is_err());
            assert_eq!(fixture.notes(), before);
        }
    }

    #[test]
    fn replayed_old_progress_cannot_erase_durable_prune_or_completion_evidence() {
        let fixture = Fixture::new();
        let plan = fixture.fail("after_journal");
        let (_, original_progress) =
            load(&fixture.ctx, &plan.operation_id).expect("original progress");
        let inspection = inspect_archive(&fixture.ctx, &plan.operation_id).expect("inspect");
        recover_archive(&fixture.ctx, &inspection).expect("complete");
        let directory = journal_path(&fixture.ctx, &plan.operation_id).expect("directory");
        save_progress(&directory, &original_progress).expect("replay old progress");
        let source = plan
            .changes
            .iter()
            .find(|c| c.path == "project/ticket.md")
            .expect("source")
            .before
            .as_ref()
            .expect("before");
        fs::write(fixture.root.join("project/ticket.md"), &source.content).expect("restore source");
        fs::set_permissions(
            fixture.root.join("project/ticket.md"),
            fs::Permissions::from_mode(source.mode),
        )
        .expect("mode");
        let before = fixture.notes();
        let inspection = inspect_archive(&fixture.ctx, &plan.operation_id)
            .expect("forward completion remains inspectable");
        assert!(inspection.completed);
        assert!(!inspection.recovery_allowed);
        assert!(recover_archive(&fixture.ctx, &inspection).is_err());
        assert!(commit_archive(&fixture.ctx, &plan).is_err());
        assert_eq!(fixture.notes(), before);
    }

    #[test]
    fn destination_collision_and_image_mode_change_never_get_overwritten() {
        for collision in [true, false] {
            let fixture = Fixture::new();
            let plan = fixture.fail("after_journal");
            if collision {
                fs::create_dir_all(fixture.root.join("archive/y2024/completed-tickets"))
                    .expect("directories");
                fs::write(
                    fixture.root.join(&plan.moves[0].destination),
                    "other destination",
                )
                .expect("collision");
            } else {
                let original_mode =
                    metadata_mode(&fs::metadata(fixture.root.join("README.md")).expect("mode"))
                        .expect("mode");
                fs::set_permissions(
                    fixture.root.join("README.md"),
                    fs::Permissions::from_mode(original_mode ^ 0o100),
                )
                .expect("editor mode");
            }
            let before = fixture.notes();
            let inspection = inspect_archive(&fixture.ctx, &plan.operation_id).expect("inspect");
            assert!(!inspection.recovery_allowed);
            assert!(recover_archive(&fixture.ctx, &inspection).is_err());
            assert_eq!(fixture.notes(), before);
        }
    }

    #[test]
    fn completed_noop_ignores_unrelated_evolution_and_has_no_lock_mutation() {
        let fixture = Fixture::new();
        let plan = fixture.plan();
        let completed = commit_archive(&fixture.ctx, &plan).expect("commit");
        fs::write(fixture.root.join("later.md"), "later unrelated note").expect("later");
        // An ordinary todo lock must neither be removed nor prevent a read-only noop.
        fs::write(fixture.root.join(".mw/todos.lock"), "pid:123\n").expect("lock");
        let progress = journal_path(&fixture.ctx, &plan.operation_id)
            .expect("journal")
            .join("progress.json");
        let modified = fs::metadata(&progress)
            .expect("metadata")
            .modified()
            .expect("mtime");
        let before = fixture.notes();
        let inspection = inspect_archive(&fixture.ctx, &plan.operation_id).expect("inspect");
        assert_eq!(inspection, completed.inspection);
        recover_archive(&fixture.ctx, &inspection).expect("noop recover");
        commit_archive(&fixture.ctx, &plan).expect("noop commit");
        assert_eq!(fixture.notes(), before);
        assert_eq!(
            fs::metadata(&progress)
                .expect("metadata")
                .modified()
                .expect("mtime"),
            modified
        );
        assert_eq!(
            fs::read_to_string(fixture.root.join(".mw/todos.lock")).expect("lock"),
            "pid:123\n"
        );
    }

    #[test]
    fn symlinks_hardlinks_and_destination_aliases_fail_closed() {
        for hard in [true, false] {
            let fixture = Fixture::new();
            let alias = fixture.root.join("alias.md");
            if hard {
                fs::hard_link(fixture.root.join("project/ticket.md"), &alias).expect("hardlink");
            } else {
                symlink(fixture.root.join("project/ticket.md"), &alias).expect("symlink");
            }
            assert!(
                plan_archive(
                    &fixture.ctx,
                    &ArchiveRequest {
                        ticket_ids: vec!["ARC-0001".into()],
                        archive_root: "archive".into()
                    }
                )
                .is_err()
            );
            assert!(!fixture.root.join(".mw").exists());
        }
        let fixture = Fixture::new();
        let plan = fixture.plan();
        symlink("project", fixture.root.join("alias")).expect("dir alias");
        assert!(commit_archive(&fixture.ctx, &plan).is_err());
        assert!(fixture.root.join("project/ticket.md").exists());
    }

    #[test]
    fn exclusive_lock_releases_on_close_and_only_own_stale_marker_is_cleaned() {
        let fixture = Fixture::new();
        let operation = "0123456789abcdef0123456789abcdef";
        let locks = acquire(&fixture.ctx, operation).expect("locks");
        assert!(acquire(&fixture.ctx, operation).is_err());
        let marker = locks.marker.clone();
        drop(locks);
        let lock_path = fixture.root.join(".mw/ticket-archive.lock");
        // Probe the persistent inode: close/drop releases the OS lock without unlink.
        let probe = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .expect("probe");
        probe.try_lock().expect("OS released lock");
        drop(probe);
        fs::write(fixture.root.join(".mw/todos.lock"), marker).expect("stale marker");
        drop(acquire(&fixture.ctx, operation).expect("clean own stale"));
        fs::write(fixture.root.join(".mw/todos.lock"), "12345\n").expect("ordinary marker");
        assert!(acquire(&fixture.ctx, operation).is_err());
        assert_eq!(
            fs::read_to_string(fixture.root.join(".mw/todos.lock")).expect("read"),
            "12345\n"
        );
    }

    #[test]
    fn traversal_and_strict_dto_parsing_refuse_unknown_fields() {
        for path in [
            "../escape.md",
            "/absolute.md",
            "a/../b.md",
            ".mw/a.md",
            "a\\b.md",
            "a//b.md",
        ] {
            assert!(relative_path(path).is_err(), "{path}");
        }
        assert!(
            serde_json::from_str::<ArchiveRequest>(
                r#"{"ticket_ids":[],"archive_root":"archive","extra":true}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<FileImage>(r#"{"content":"","mode":384,"extra":true}"#).is_err()
        );
        let fixture = Fixture::new();
        assert!(inspect_archive(&fixture.ctx, "../outside").is_err());
        assert!(!fixture.root.join(".mw").exists());
    }

    #[test]
    fn entry_budget_reserves_creates_directories_and_mw_before_effects() {
        let fixture = Fixture::new();
        let plan = fixture.plan();
        let reserve =
            1 + plan.directories.len() + plan.changes.iter().filter(|c| c.before.is_none()).count();
        entry_headroom(&fixture.ctx, &plan, MAX_ENTRIES - reserve).expect("exact headroom");
        assert!(entry_headroom(&fixture.ctx, &plan, MAX_ENTRIES - reserve + 1).is_err());
        assert!(!fixture.root.join(".mw").exists());
        let plan = fixture.fail("after_destination_publish");
        let (_, entries) = scan_counted(&fixture.ctx).expect("physical scan");
        entry_headroom(&fixture.ctx, &plan, entries).expect("recovery headroom");
        let inspection = inspect_archive(&fixture.ctx, &plan.operation_id).expect("inspect");
        recover_archive(&fixture.ctx, &inspection).expect("resume");
    }

    #[test]
    fn forward_prune_receipt_is_inspectable_but_never_authorizes_a_present_source() {
        for source_present in [true, false] {
            let fixture = Fixture::new();
            let plan = fixture.fail("after_prune_receipt_before_progress");
            let directory = journal_path(&fixture.ctx, &plan.operation_id).expect("directory");
            let raw: ArchiveJournal = serde_json::from_slice(
                &fs::read(directory.join("progress.json")).expect("progress"),
            )
            .expect("parse");
            assert!(raw.pruning.is_none());
            if !source_present {
                fs::remove_file(fixture.root.join("project/ticket.md")).expect("simulate unlink");
            }
            let before = fixture.notes();
            let inspection =
                inspect_archive(&fixture.ctx, &plan.operation_id).expect("inspect forward intent");
            assert_eq!(
                inspection.journal.pruning.as_deref(),
                Some("project/ticket.md")
            );
            assert_eq!(inspection.recovery_allowed, !source_present);
            assert_eq!(fixture.notes(), before, "inspection is read-only");
            if source_present {
                assert!(recover_archive(&fixture.ctx, &inspection).is_err());
                assert_eq!(fixture.notes(), before);
            } else {
                recover_archive(&fixture.ctx, &inspection).expect("resume known missing source");
            }
        }
    }

    #[test]
    fn forward_completion_is_read_only_noop_but_corrupt_or_extra_receipts_reject() {
        let fixture = Fixture::new();
        let plan = fixture.fail("after_completed_receipt_before_progress");
        let directory = journal_path(&fixture.ctx, &plan.operation_id).expect("directory");
        let progress = fs::read(directory.join("progress.json")).expect("progress");
        let raw: ArchiveJournal = serde_json::from_slice(&progress).expect("parse");
        assert!(!raw.completed);
        let inspection = inspect_archive(&fixture.ctx, &plan.operation_id).expect("inspect");
        assert!(inspection.completed && inspection.recovery_allowed);
        commit_archive(&fixture.ctx, &plan).expect("completed commit noop");
        recover_archive(&fixture.ctx, &inspection).expect("completed recover noop");
        assert_eq!(
            fs::read(directory.join("progress.json")).expect("progress"),
            progress
        );
        write_private(
            &directory.join("255-prune-intent.bin"),
            b"unexpected receipt",
        )
        .expect("extra");
        assert!(inspect_archive(&fixture.ctx, &plan.operation_id).is_err());
        fs::remove_file(directory.join("255-prune-intent.bin")).expect("remove extra fixture");
        fs::write(directory.join("completed.bin"), b"corrupt").expect("corrupt");
        assert!(inspect_archive(&fixture.ctx, &plan.operation_id).is_err());
    }

    #[test]
    fn lock_setup_errors_never_publish_partial_markers_and_preserve_competitors() {
        for stage in [
            "lock_before_setup",
            "lock_after_stage_create",
            "lock_before_publish",
            "lock_after_publish",
        ] {
            let fixture = Fixture::new();
            FAULT.with(|fault| *fault.borrow_mut() = Some(stage));
            assert!(
                acquire(&fixture.ctx, "0123456789abcdef0123456789abcdef").is_err(),
                "{stage}"
            );
            assert!(!fixture.root.join(".mw/todos.lock").exists(), "{stage}");
            drop(acquire(&fixture.ctx, "0123456789abcdef0123456789abcdef").expect("retry lock"));
        }
        let fixture = Fixture::new();
        let competitor = fixture.root.join(".mw/todos.lock");
        let target = competitor.clone();
        EDITOR.with(|editor| {
            *editor.borrow_mut() = Some(Box::new(move |stage| {
                if stage == "lock_before_publish" {
                    fs::write(&target, b"4242\n").expect("competing normal writer");
                }
            }))
        });
        let result = acquire(&fixture.ctx, "0123456789abcdef0123456789abcdef");
        EDITOR.with(|editor| *editor.borrow_mut() = None);
        assert!(result.is_err());
        assert_eq!(fs::read(&competitor).expect("PID lock"), b"4242\n");
        for unknown in [
            b"".as_slice(),
            b"mw-ticket-archive-lock:v1:truncated".as_slice(),
        ] {
            fs::write(&competitor, unknown).expect("unknown lock fixture");
            assert!(acquire(&fixture.ctx, "0123456789abcdef0123456789abcdef").is_err());
            assert_eq!(
                fs::read(&competitor).expect("unchanged unknown lock"),
                unknown
            );
        }
    }

    #[test]
    fn lock_crash_child() {
        let Some(root) = std::env::var_os("MW_TICKET_LOCK_CRASH_ROOT") else {
            return;
        };
        let stage = std::env::var("MW_TICKET_LOCK_CRASH_STAGE").expect("stage");
        let ctx = ArchiveContext::new(Path::new(&root), &Path::new(&root).join("dashboard.md"))
            .expect("context");
        EDITOR.with(|editor| {
            *editor.borrow_mut() = Some(Box::new(move |point| {
                if point == stage {
                    std::process::exit(77);
                }
            }))
        });
        let _locks = acquire(&ctx, "0123456789abcdef0123456789abcdef").expect("child acquire");
        panic!("crash checkpoint was not reached");
    }

    #[test]
    fn process_exit_during_lock_setup_does_not_strand_partial_todo_lock() {
        for stage in [
            "lock_after_stage_create",
            "lock_before_publish",
            "lock_after_publish",
        ] {
            let fixture = Fixture::new();
            let status = std::process::Command::new(std::env::current_exe().expect("test binary"))
                .args([
                    "--exact",
                    "tickets::storage::tests::lock_crash_child",
                    "--nocapture",
                ])
                .env("MW_TICKET_LOCK_CRASH_ROOT", &fixture.root)
                .env("MW_TICKET_LOCK_CRASH_STAGE", stage)
                .status()
                .expect("child process");
            assert_eq!(status.code(), Some(77));
            let compatibility = fixture.root.join(".mw/todos.lock");
            if stage == "lock_after_publish" {
                assert!(
                    read_bounded(&compatibility, 256)
                        .expect("complete published marker")
                        .starts_with(OWNER_PREFIX.as_bytes())
                );
            } else {
                assert!(!compatibility.exists());
            }
            drop(
                acquire(&fixture.ctx, "0123456789abcdef0123456789abcdef")
                    .expect("OS released lock; strict stale marker can be cleaned"),
            );
            assert!(!compatibility.exists());
        }
    }

    #[test]
    fn storage_crash_child() {
        let Some(root) = std::env::var_os("MW_TICKET_STORAGE_CRASH_ROOT") else {
            return;
        };
        let stage = std::env::var("MW_TICKET_STORAGE_CRASH_STAGE").expect("stage");
        let ctx = ArchiveContext::new(Path::new(&root), &Path::new(&root).join("dashboard.md"))
            .expect("context");
        EDITOR.with(|editor| {
            *editor.borrow_mut() = Some(Box::new(move |point| {
                if point == stage {
                    std::process::exit(77);
                }
            }))
        });
        archive_all(&ctx, "archive").expect("child archive");
        panic!("crash checkpoint was not reached");
    }

    fn crash_storage(fixture: &Fixture, stage: &str) {
        let status = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "tickets::storage::tests::storage_crash_child",
                "--nocapture",
            ])
            .env("MW_TICKET_STORAGE_CRASH_ROOT", &fixture.root)
            .env("MW_TICKET_STORAGE_CRASH_STAGE", stage)
            .status()
            .expect("child process");
        assert_eq!(status.code(), Some(77), "{stage}");
    }

    #[test]
    fn process_exit_inside_initialization_never_publishes_malformed_history() {
        for stage in [
            "init_after_directory",
            "private_after_create",
            "private_after_partial_write",
            "init_after_image",
            "init_after_manifest",
            "init_after_progress",
            "init_before_publish",
            "init_after_publish",
        ] {
            let fixture = Fixture::new();
            let before = fixture.notes();
            // Repeat death to prove the reserved preparation slot stays bounded.
            for _ in 0..2 {
                crash_storage(&fixture, stage);
                assert_eq!(fixture.notes(), before, "{stage}");
                let history = fixture.root.join(".mw/ticket-archive");
                let operations: Vec<_> = fs::read_dir(history)
                    .expect("history")
                    .map(|entry| {
                        entry
                            .expect("entry")
                            .file_name()
                            .into_string()
                            .expect("name")
                    })
                    .collect();
                assert_eq!(operations.len(), usize::from(stage == "init_after_publish"));
                for operation in operations {
                    load(&fixture.ctx, &operation).expect("published journals are complete");
                }
                // A published journal will resume execution, not initialize again.
                if stage == "init_after_publish" {
                    break;
                }
            }
            let result = archive_all(&fixture.ctx, "archive").expect(stage);
            assert_eq!(result.archived.len(), 1);
            assert!(!fixture.root.join(".mw/ticket-archive-preparing").exists());
            assert!(!fixture.root.join("project/ticket.md").exists());
        }
    }

    #[test]
    fn process_exit_inside_staging_reuses_bounded_private_slots_without_entry_growth() {
        for stage in [
            "stage_after_create",
            "stage_after_partial_write",
            "stage_after_sync",
            "stage_after_all",
        ] {
            let fixture = Fixture::new();
            let unrelated = fixture.root.join("project/.mw-ticket-do-not-claim.bin");
            fs::write(&unrelated, b"not ours").expect("unowned prefix match");
            let plan = fixture.plan();
            let (_, initial_entries) = scan_counted(&fixture.ctx).expect("initial scan");
            let reserve = 1
                + plan.directories.len()
                + plan.changes.iter().filter(|c| c.before.is_none()).count();
            // Virtual unrelated ballast puts both scans at the exact entry budget.
            let ballast = MAX_ENTRIES - initial_entries - reserve;
            entry_headroom(&fixture.ctx, &plan, initial_entries + ballast)
                .expect("exact fresh budget");
            for _ in 0..3 {
                crash_storage(&fixture, stage);
                assert!(fixture.root.join("project/ticket.md").exists());
                let (_, entries) = scan_counted(&fixture.ctx).expect("crashed scan");
                assert_eq!(entries, initial_entries + 1 + plan.directories.len());
                entry_headroom(&fixture.ctx, &plan, entries + ballast)
                    .expect("exact recovery budget");
                let history = fixture.root.join(".mw/ticket-archive");
                let operation = fs::read_dir(history)
                    .expect("history")
                    .next()
                    .expect("operation")
                    .expect("entry")
                    .file_name()
                    .into_string()
                    .expect("name");
                let inspection =
                    inspect_archive(&fixture.ctx, &operation).expect("inspect partial stage");
                assert!(inspection.recovery_allowed, "{:?}", inspection.conflicts);
                let outputs = journal_path(&fixture.ctx, &operation)
                    .expect("journal")
                    .join("outputs");
                assert!(fs::read_dir(outputs).expect("stages").count() <= plan.changes.len());
            }
            let result = archive_all(&fixture.ctx, "archive").expect("resume private stages");
            assert_eq!(result.resumed_operations, 1);
            assert_eq!(result.archived.len(), 1);
            assert_eq!(
                fs::read(unrelated).expect("unowned file preserved"),
                b"not ours"
            );
        }
    }

    #[test]
    fn initialization_never_overwrites_an_operation_namespace_collision() {
        let fixture = Fixture::new();
        let plan = fixture.plan();
        let directory = journal_path(&fixture.ctx, &plan.operation_id).expect("journal");
        let collision = directory.clone();
        EDITOR.with(|editor| {
            *editor.borrow_mut() = Some(Box::new(move |point| {
                if point == "init_before_publish" {
                    private_directory(&collision).expect("competing namespace");
                    open_private_new(&collision.join("unknown.bin"))
                        .expect("competitor")
                        .write_all(b"preserve")
                        .expect("competing bytes");
                }
            }))
        });
        let outcome = commit_archive(&fixture.ctx, &plan);
        EDITOR.with(|editor| *editor.borrow_mut() = None);
        assert!(outcome.is_err());
        assert_eq!(
            fs::read(directory.join("unknown.bin")).expect("preserved"),
            b"preserve"
        );
        assert!(fixture.root.join("project/ticket.md").exists());
    }

    #[test]
    fn malformed_published_journal_and_unowned_preparation_entries_fail_closed() {
        let fixture = Fixture::new();
        let plan = fixture.fail("after_journal");
        let directory = journal_path(&fixture.ctx, &plan.operation_id).expect("journal");
        fs::remove_file(directory.join("manifest.json")).expect("remove manifest");
        assert!(archive_all(&fixture.ctx, "archive").is_err());
        assert!(fixture.root.join("project/ticket.md").exists());

        let fixture = Fixture::new();
        crash_storage(&fixture, "init_after_directory");
        let unknown = fixture
            .root
            .join(".mw/ticket-archive-preparing/unknown.bin");
        write_private(&unknown, b"not archive-owned").expect("unknown entry");
        assert!(archive_all(&fixture.ctx, "archive").is_err());
        assert_eq!(fs::read(unknown).expect("preserved"), b"not archive-owned");
    }

    #[test]
    fn private_output_stages_refuse_unknown_entries_and_filesystem_aliases() {
        for kind in ["unknown", "symlink", "hardlink"] {
            let fixture = Fixture::new();
            crash_storage(&fixture, "stage_after_create");
            let operation = fs::read_dir(fixture.root.join(".mw/ticket-archive"))
                .expect("history")
                .next()
                .expect("operation")
                .expect("entry")
                .path();
            let outputs = operation.join("outputs");
            let stage = fs::read_dir(&outputs)
                .expect("outputs")
                .next()
                .expect("stage")
                .expect("entry")
                .path();
            fs::remove_file(&stage).expect("remove stage");
            match kind {
                "unknown" => {
                    write_private(&outputs.join("unknown.bin"), b"unknown").expect("unknown")
                }
                "symlink" => {
                    symlink(fixture.root.join("project/ticket.md"), &stage).expect("alias")
                }
                _ => fs::hard_link(fixture.root.join("project/ticket.md"), &stage).expect("alias"),
            }
            assert!(archive_all(&fixture.ctx, "archive").is_err());
            assert!(fixture.root.join("project/ticket.md").exists());
            assert!(
                fs::symlink_metadata(if kind == "unknown" {
                    outputs.join("unknown.bin")
                } else {
                    stage
                })
                .is_ok()
            );
        }
    }

    #[test]
    fn orphan_hardlinked_marker_fails_closed_without_unlinking_unknown_alias() {
        let fixture = Fixture::new();
        drop(acquire(&fixture.ctx, "0123456789abcdef0123456789abcdef").expect("initialize locks"));
        let marker = format!(
            "{OWNER_PREFIX}0123456789abcdef0123456789abcdef:0123456789abcdef0123456789abcdef\n"
        );
        let orphan = fixture.root.join(".mw/orphan-stage.bin");
        fs::write(&orphan, &marker).expect("orphan stage");
        let compatibility = fixture.root.join(".mw/todos.lock");
        fs::hard_link(&orphan, &compatibility).expect("simulate orphan hardlink fallback");
        assert!(acquire(&fixture.ctx, "0123456789abcdef0123456789abcdef").is_err());
        assert_eq!(
            fs::read(&compatibility).expect("unchanged marker"),
            marker.as_bytes()
        );
        assert!(orphan.exists());
    }

    #[test]
    fn near_limit_compact_plan_produces_consumable_bounded_inspection() {
        let fixture = Fixture::new();
        let source = fixture.root.join("project/ticket.md");
        let mut text = fs::read_to_string(&source).expect("ticket");
        text.push_str(&"x".repeat(MAX_FILE_BYTES - 128 * 1024 - text.len()));
        fs::write(source, text).expect("large source fixture");
        let plan = fixture.fail("after_journal");
        let compact = serde_json::to_vec(&plan).expect("compact plan");
        assert!(compact.len() > 15 * 1024 * 1024 && compact.len() <= MAX_PLAN_BYTES);
        let inspection =
            inspect_archive(&fixture.ctx, &plan.operation_id).expect("large inspection");
        let encoded = serde_json::to_vec(&inspection).expect("compact inspection");
        assert!(encoded.len() <= MAX_INSPECTION_BYTES);
        assert_eq!(
            serde_json::from_slice::<ArchiveInspection>(&encoded)
                .expect("consumable strict inspection"),
            inspection
        );
        inspection_headroom(&plan).expect("preflight proven envelope");
    }

    #[test]
    fn compact_plan_alone_cannot_bypass_inspection_envelope_headroom() {
        let fixture = Fixture::new();
        let mut plan = fixture.plan();
        plan.changes = (0..8)
            .map(|index| FileChange {
                path: format!("{}-{index}.md", "x".repeat(1024 * 1024)),
                before: Some(FileImage {
                    content: "before".into(),
                    mode: 0o600,
                }),
                after: Some(FileImage {
                    content: "after".into(),
                    mode: 0o600,
                }),
                reasons: Vec::new(),
            })
            .collect();
        assert!(serde_json::to_vec(&plan).expect("compact plan").len() < MAX_PLAN_BYTES);
        let error =
            inspection_headroom(&plan).expect_err("repeated paths overflow inspection envelope");
        assert!(error.to_string().contains("inspection/result"));
        assert!(!fixture.root.join(".mw").exists());
    }

    fn write_ticket(
        fixture: &Fixture,
        path: &str,
        id: Option<&str>,
        status: &str,
        date: Option<&str>,
        body: &str,
    ) {
        let id = id.map_or(String::new(), |id| format!("id: {id}\n"));
        let date = date.map_or(String::new(), |date| format!("completed_at: {date}\n"));
        fs::write(
            fixture.root.join(path),
            format!("---\n{id}domains: [ticket]\nstatus: {status}\n{date}---\n\n{body}\n"),
        )
        .expect("ticket fixture");
    }

    #[test]
    fn archive_all_skips_bad_dates_and_missing_identity_without_blocking_valid_work() {
        let fixture = Fixture::new();
        for (name, id, date) in [
            ("undated", Some("UNDATED"), None),
            ("invalid", Some("INVALID"), Some("2023-02-29")),
            ("numeric", Some("NUMERIC"), Some("20240101")),
            ("no-id", None, Some("2024-02-29")),
        ] {
            write_ticket(
                &fixture,
                &format!("project/{name}.md"),
                id,
                "closed",
                date,
                "Unchanged body",
            );
        }
        fs::write(
            fixture.root.join("other.md"),
            "---\nid: other-domain\ndomains: [concept]\ncompleted_at: [not, a, date]\n---\nOther\n",
        )
        .expect("irrelevant date");
        fs::write(fixture.root.join("project/mixed.md"), "---\nid: mixed\ndomains: [ticket, task]\nstatus: completed\ncompleted_at: 2024-02-29\n---\nMixed\n").expect("mixed");
        let result = archive_all(&fixture.ctx, "missing/nested").expect("all valid eligible work");
        assert_eq!(result.archived.len(), 1);
        assert_eq!(result.skipped.len(), 5);
        for (name, reason) in [
            ("undated", "missing_completed_at"),
            ("invalid", "invalid_completed_at"),
            ("numeric", "invalid_completed_at"),
            ("no-id", "missing_explicit_id"),
            ("mixed", "mixed_task_source"),
        ] {
            assert!(
                result
                    .skipped
                    .iter()
                    .any(|skip| skip.path == format!("project/{name}.md") && skip.reason == reason)
            );
            assert!(fixture.root.join(format!("project/{name}.md")).exists());
        }
        assert!(
            fixture
                .root
                .join("missing/nested/y2024/completed-tickets/ticket.md")
                .exists()
        );
        assert!(result.index_refresh_required);
        let json = serde_json::to_value(result).expect("summary JSON");
        assert!(json.get("plan").is_none() && json.get("inspection").is_none());
    }

    #[test]
    fn archive_all_terminal_statuses_preserve_header_bytes_and_cancelled_stays_put() {
        for status in [
            "done",
            "DONE",
            "completed",
            "'  CoMpLeTeD  '",
            "Closed",
            "cancelled",
        ] {
            let fixture = Fixture::new();
            write_ticket(
                &fixture,
                "project/ticket.md",
                Some("ARC-0001"),
                status,
                Some("2024-02-29"),
                "Body",
            );
            let original =
                fs::read_to_string(fixture.root.join("project/ticket.md")).expect("original");
            let header = original.split_once("\n---\n").expect("header").0;
            let result = archive_all(&fixture.ctx, "new/root").expect(status);
            if status == "cancelled" {
                assert!(result.archived.is_empty());
                assert_eq!(
                    fs::read_to_string(fixture.root.join("project/ticket.md")).expect("source"),
                    original
                );
                assert!(!fixture.root.join(".mw").exists());
                assert!(!fixture.root.join("new").exists());
            } else {
                assert_eq!(result.archived.len(), 1);
                let content =
                    fs::read_to_string(fixture.root.join(&result.archived[0].destination))
                        .expect("archived");
                assert!(
                    content.starts_with(header),
                    "metadata/status must not normalize: {status}"
                );
            }
        }
    }

    #[test]
    fn archive_all_empty_or_date_skips_are_inert_and_structural_sources_are_skipped() {
        for missing_date in [true, false] {
            let fixture = Fixture::new();
            if missing_date {
                write_ticket(
                    &fixture,
                    "project/ticket.md",
                    Some("ARC-0001"),
                    "done",
                    None,
                    "Undated",
                );
            } else {
                fs::remove_file(fixture.root.join("project/ticket.md"))
                    .expect("remove eligible fixture");
            }
            let before = fixture.notes();
            let result = archive_all(&fixture.ctx, "brand/new/archive").expect("inert run");
            assert!(result.archived.is_empty() && !result.index_refresh_required);
            assert_eq!(result.skipped.len(), usize::from(missing_date));
            assert_eq!(fixture.notes(), before);
            assert!(!fixture.root.join(".mw").exists());
            assert!(!fixture.root.join("brand").exists());
        }
        let fixture = Fixture::new();
        fs::remove_file(fixture.root.join("project/ticket.md")).expect("remove ticket");
        write_ticket(
            &fixture,
            "project/hub.md",
            Some("project"),
            "closed",
            Some("2024-02-29"),
            "Project",
        );
        let result = archive_all(&fixture.ctx, "brand/new").expect("structural skip");
        assert_eq!(result.skipped[0].reason, "structural_source");
        assert!(!fixture.root.join(".mw").exists());
    }

    #[test]
    fn archive_all_processes_33_tickets_and_cross_batch_links() {
        let fixture = Fixture::new();
        for index in 0..32 {
            write_ticket(
                &fixture,
                &format!("project/t{index:02}.md"),
                Some(&format!("BATCH-{index:02}")),
                "completed",
                Some("2024-02-29"),
                "[Last ticket](ticket.md)",
            );
        }
        write_ticket(
            &fixture,
            "project/ticket.md",
            Some("ARC-0001"),
            "closed",
            Some("2024-02-29"),
            "[First ticket](t00.md)",
        );
        let result = archive_all(&fixture.ctx, "new/archive").expect("all 33, not first 32");
        assert_eq!(result.archived.len(), 33);
        let last = fs::read_to_string(
            fixture
                .root
                .join("new/archive/y2024/completed-tickets/ticket.md"),
        )
        .expect("last");
        assert!(last.contains("[First ticket](t00.md)"));
        let first = fs::read_to_string(
            fixture
                .root
                .join("new/archive/y2024/completed-tickets/t00.md"),
        )
        .expect("first");
        assert!(first.contains("[Last ticket](ticket.md)"));
        assert!(!fixture.root.join("project/ticket.md").exists());
        for index in 0..32 {
            assert!(
                !fixture
                    .root
                    .join(format!("project/t{index:02}.md"))
                    .exists()
            );
        }
        let repeat = archive_all(&fixture.ctx, "new/archive")
            .expect("repeat skips completed history with appended hubs");
        assert!(repeat.archived.is_empty() && !repeat.index_refresh_required);
    }

    #[test]
    fn archive_all_late_batch_collisions_fail_before_any_fresh_note_or_journal_write() {
        for directory_file in [true, false] {
            let fixture = Fixture::new();
            fs::remove_file(fixture.root.join("project/ticket.md"))
                .expect("remove initial fixture");
            for index in 0..33 {
                write_ticket(
                    &fixture,
                    &format!("project/t{index:02}.md"),
                    Some(&format!("BATCH-{index:02}")),
                    "done",
                    Some(if index == 32 {
                        "2025-01-01"
                    } else {
                        "2024-02-29"
                    }),
                    "Body",
                );
            }
            if directory_file {
                fs::write(fixture.root.join("archive/y2025"), "ordinary asset file")
                    .expect("directory prefix file");
            } else {
                fs::create_dir_all(fixture.root.join("archive/y2025/completed-tickets"))
                    .expect("existing destination parent");
                fs::write(
                    fixture.root.join("archive/y2025/completed-tickets/t32.md"),
                    "existing destination",
                )
                .expect("collision");
            }
            let before = fixture.notes();
            let error =
                archive_all(&fixture.ctx, "archive").expect_err("late batch must be preflighted");
            assert!(error.to_string().contains("0 confirmed fresh batches"));
            assert_eq!(fixture.notes(), before);
            assert!(!fixture.root.join(".mw").exists());
        }
    }

    #[test]
    fn archive_all_automatically_resumes_safe_prior_boundaries() {
        for stage in [
            "after_journal",
            "before_destination_publish",
            "after_destination_publish",
            "before_link_replace",
            "after_link_replace",
            "before_source_prune",
            "after_source_prune",
            "before_complete",
            "after_completed_receipt_before_progress",
            "after_complete",
        ] {
            let fixture = Fixture::new();
            fixture.fail(stage);
            let result = archive_all(&fixture.ctx, "archive").expect(stage);
            let completed = matches!(
                stage,
                "after_completed_receipt_before_progress" | "after_complete"
            );
            assert_eq!(
                result.resumed_operations,
                usize::from(!completed),
                "{stage}"
            );
            assert_eq!(result.archived.len(), usize::from(!completed), "{stage}");
            assert!(!fixture.root.join("project/ticket.md").exists());
            assert!(
                fixture
                    .root
                    .join("archive/y2024/completed-tickets/ticket.md")
                    .exists()
            );
        }
    }

    #[test]
    fn archive_all_prior_conflicts_block_all_fresh_work_without_removed_command_advice() {
        for stage in [
            "after_journal",
            "after_prune_receipt_before_progress",
            "after_prune_intent",
        ] {
            let fixture = Fixture::new();
            fixture.fail(stage);
            write_ticket(
                &fixture,
                "project/fresh.md",
                Some("FRESH"),
                "done",
                Some("2025-01-01"),
                "Fresh work",
            );
            let before = fixture.notes();
            let error = archive_all(&fixture.ctx, "archive")
                .expect_err("conflict blocks fresh work")
                .to_string();
            assert!(
                !error.contains("archive inspect")
                    && !error.contains("archive recover")
                    && !error.contains("archive commit")
                    && !error.contains("archive plan"),
                "{error}"
            );
            assert!(error.contains("rerun mw tickets archive"));
            assert_eq!(fixture.notes(), before);
            assert!(fixture.root.join("project/fresh.md").exists());
        }
    }

    #[test]
    fn archive_all_completed_history_survives_hub_evolution_and_new_dashboard_config() {
        let fixture = Fixture::new();
        archive_all(&fixture.ctx, "archive").expect("first run");
        let hub = fixture.root.join("project/hub.md");
        let mut authored = fs::read_to_string(&hub).expect("hub");
        authored.push_str("\nLater authored project notes\n");
        fs::write(&hub, authored).expect("later hub edit");
        write_ticket(
            &fixture,
            "project/later.md",
            Some("LATER"),
            "completed",
            Some("2024-03-01"),
            "Later work",
        );
        let new_context =
            ArchiveContext::new(&fixture.root, &fixture.root.join("different-dashboard.md"))
                .expect("changed config");
        assert_eq!(
            archive_all(&new_context, "archive")
                .expect("second run")
                .archived
                .len(),
            1
        );
        let before = fixture.notes();
        let repeat = archive_all(&new_context, "archive")
            .expect("completed histories are not stale hub assertions");
        assert!(repeat.archived.is_empty());
        assert_eq!(fixture.notes(), before);
        assert!(
            fs::read_to_string(hub)
                .expect("hub")
                .contains("Later authored project notes")
        );
    }

    #[test]
    fn archive_all_relocated_completed_history_does_not_open_its_recorded_old_root() {
        let fixture = Fixture::new();
        archive_all(&fixture.ctx, "archive").expect("complete");
        let moved = fixture._temp.path().join("relocated-vault");
        fs::rename(&fixture.root, &moved).expect("move disposable vault");
        fs::write(
            &fixture.root,
            "not a directory: old root must never be consulted",
        )
        .expect("old root trap");
        let context =
            ArchiveContext::new(&moved, &moved.join("new-dashboard.md")).expect("new root");
        let result = archive_all(&context, "archive")
            .expect("static history proof uses actual journal location only");
        assert!(result.archived.is_empty() && !result.index_refresh_required);
        assert!(fixture.root.is_file());
    }

    #[test]
    fn archive_all_completed_source_restoration_and_corrupt_completion_never_authorize_fresh_work()
    {
        for restore in [true, false] {
            let fixture = Fixture::new();
            let source = fs::read(fixture.root.join("project/ticket.md")).expect("before");
            archive_all(&fixture.ctx, "archive").expect("complete");
            if restore {
                fs::write(fixture.root.join("project/ticket.md"), source).expect("restore source");
            } else {
                let operation = fs::read_dir(fixture.root.join(".mw/ticket-archive"))
                    .expect("history")
                    .next()
                    .expect("operation")
                    .expect("entry")
                    .path();
                fs::remove_file(operation.join("completed.bin")).expect("remove completion proof");
            }
            let before = fixture.notes();
            assert!(archive_all(&fixture.ctx, "archive").is_err());
            assert_eq!(fixture.notes(), before);
        }
    }

    #[test]
    fn archive_all_completed_noop_cleans_only_strict_owned_stale_compatibility_marker() {
        let fixture = Fixture::new();
        archive_all(&fixture.ctx, "archive").expect("complete");
        let marker = format!(
            "{OWNER_PREFIX}0123456789abcdef0123456789abcdef:0123456789abcdef0123456789abcdef\n"
        );
        let compatibility = fixture.root.join(".mw/todos.lock");
        write_private(&compatibility, marker.as_bytes())
            .expect("simulate process death after completion");
        let result = archive_all(&fixture.ctx, "archive").expect("clean own stale marker");
        assert!(result.archived.is_empty());
        assert!(!compatibility.exists());
        fs::write(&compatibility, b"12345\n").expect("ordinary todo lock");
        archive_all(&fixture.ctx, "archive").expect("read-only noop doesn't steal ordinary lock");
        assert_eq!(fs::read(compatibility).expect("ordinary lock"), b"12345\n");
    }

    #[test]
    fn archive_all_overlapping_pending_inventory_is_validated_before_any_mutation() {
        let fixture = Fixture::new();
        write_ticket(
            &fixture,
            "project/second.md",
            Some("SECOND"),
            "done",
            Some("2025-01-01"),
            "Second",
        );
        let first = fixture.plan();
        let second = plan_archive(
            &fixture.ctx,
            &ArchiveRequest {
                ticket_ids: vec!["SECOND".into()],
                archive_root: "archive".into(),
            },
        )
        .expect("second plan");
        let locks = acquire(&fixture.ctx, &first.operation_id).expect("locks");
        initialize(&fixture.ctx, &first).expect("first journal only");
        initialize(&fixture.ctx, &second).expect("second journal only");
        drop(locks);
        let before = fixture.notes();
        let error = archive_all(&fixture.ctx, "archive")
            .expect_err("ambiguous overlapping authority")
            .to_string();
        assert!(error.contains("overlapping vault inventory"));
        assert_eq!(fixture.notes(), before);
    }

    #[test]
    fn archive_all_does_not_touch_opaque_ledgers_or_unsafe_archive_prefixes() {
        let fixture = Fixture::new();
        let ledger = "---\nid: mw-archive-0123456789abcdef0123456789abcdef\nbroken: [\n---\n[Ticket](project/ticket.md)\n";
        fs::write(fixture.root.join("ledger.md"), ledger).expect("opaque ledger");
        fs::write(fixture.root.join("prefix-file"), "asset").expect("prefix file");
        symlink("project", fixture.root.join("prefix-alias")).expect("prefix symlink");
        for prefix in ["prefix-file/archive", "prefix-alias/archive"] {
            assert!(archive_all(&fixture.ctx, prefix).is_err());
            assert!(!fixture.root.join(".mw").exists());
            assert!(fixture.root.join("project/ticket.md").exists());
        }
        fs::remove_file(fixture.root.join("prefix-alias")).expect("remove fixture alias");
        archive_all(&fixture.ctx, "archive").expect("archive with opaque ledger");
        assert_eq!(
            fs::read_to_string(fixture.root.join("ledger.md")).expect("ledger"),
            ledger
        );
    }

    #[test]
    fn archive_all_pending_binds_current_dashboard_and_unsafe_metadata_remains_fatal() {
        let fixture = Fixture::new();
        fixture.fail("after_journal");
        let changed =
            ArchiveContext::new(&fixture.root, &fixture.root.join("changed-dashboard.md"))
                .expect("changed context");
        let before = fixture.notes();
        assert!(archive_all(&changed, "archive").is_err());
        assert_eq!(fixture.notes(), before);
        let fixture = Fixture::new();
        fs::write(
            fixture.root.join("bad.md"),
            "---\nid: bad\nid: duplicate\n---\n",
        )
        .expect("unsafe metadata");
        assert!(archive_all(&fixture.ctx, "archive").is_err());
        assert!(!fixture.root.join(".mw").exists());
        assert!(fixture.root.join("project/ticket.md").exists());
    }

    #[test]
    fn archive_all_reports_prior_batch_completion_and_rerun_finishes_remaining_work() {
        let fixture = Fixture::new();
        fs::remove_file(fixture.root.join("project/ticket.md")).expect("remove initial fixture");
        for index in 0..33 {
            write_ticket(
                &fixture,
                &format!("project/t{index:02}.md"),
                Some(&format!("BATCH-{index:02}")),
                "done",
                Some("2024-02-29"),
                "Body",
            );
        }
        let external = fixture.root.join("external.md");
        EDITOR.with(|editor| {
            *editor.borrow_mut() = Some(Box::new(move |stage| {
                if stage == "after_complete" {
                    fs::write(&external, "unrelated editor addition\n").expect("external change");
                }
            }))
        });
        let outcome = archive_all(&fixture.ctx, "archive");
        EDITOR.with(|editor| *editor.borrow_mut() = None);
        let error = outcome
            .expect_err("inter-batch external change must not be silently adopted")
            .to_string();
        assert!(error.contains("1 confirmed fresh batches"), "{error}");
        assert!(
            fixture
                .root
                .join("archive/y2024/completed-tickets/t00.md")
                .exists()
        );
        assert!(fixture.root.join("project/t32.md").exists());
        let result =
            archive_all(&fixture.ctx, "archive").expect("rerun with existing completed history");
        assert_eq!(result.archived.len(), 1);
        assert!(!fixture.root.join("project/t32.md").exists());
    }

    fn unrelated_duplicate_ids(fixture: &Fixture) {
        for name in ["unrelated-one", "unrelated-two"] {
            fs::write(fixture.root.join(format!("{name}.md")), "---\nid: work-reinvention-pm-enablement\ndomains: [concept]\n---\nUnrelated authored note\n").expect("unrelated duplicate fixture");
        }
    }

    #[test]
    fn archive_all_unrelated_duplicate_ids_do_not_block_inert_noops_or_date_skips() {
        for date_skip in [false, true] {
            let fixture = Fixture::new();
            unrelated_duplicate_ids(&fixture);
            if date_skip {
                write_ticket(
                    &fixture,
                    "project/ticket.md",
                    Some("ARC-0001"),
                    "closed",
                    None,
                    "Undated work",
                );
            } else {
                fs::remove_file(fixture.root.join("project/ticket.md"))
                    .expect("remove eligible fixture");
            }
            let before = fixture.notes();
            let result = archive_all(&fixture.ctx, "new/archive")
                .expect("unrelated duplicate IDs are not selection authority");
            assert!(result.archived.is_empty() && !result.index_refresh_required);
            assert_eq!(result.skipped.len(), usize::from(date_skip));
            if date_skip {
                assert_eq!(result.skipped[0].reason, "missing_completed_at");
            }
            assert_eq!(fixture.notes(), before);
            assert!(!fixture.root.join(".mw").exists());
            assert!(!fixture.root.join("new").exists());
        }
    }

    #[test]
    fn archive_all_unrelated_duplicate_ids_without_affected_references_allow_archival() {
        let fixture = Fixture::new();
        unrelated_duplicate_ids(&fixture);
        let unrelated = ["unrelated-one.md", "unrelated-two.md"].map(|path| {
            (
                path,
                fs::read(fixture.root.join(path)).expect("before unrelated"),
            )
        });
        let result = archive_all(&fixture.ctx, "new/archive")
            .expect("valid selected identity remains unambiguous");
        assert_eq!(result.archived.len(), 1);
        assert!(!fixture.root.join("project/ticket.md").exists());
        for (path, before) in unrelated {
            assert_eq!(
                fs::read(fixture.root.join(path)).expect("after unrelated"),
                before
            );
        }
    }

    #[test]
    fn archive_all_duplicate_uid_referenced_from_moved_wiki_link_still_refuses_all_writes() {
        let fixture = Fixture::new();
        unrelated_duplicate_ids(&fixture);
        write_ticket(
            &fixture,
            "project/ticket.md",
            Some("ARC-0001"),
            "closed",
            Some("2024-02-29"),
            "[[work-reinvention-pm-enablement]]",
        );
        let before = fixture.notes();
        let error = archive_all(&fixture.ctx, "new/archive")
            .expect_err("affected duplicate UID is ambiguous")
            .to_string();
        assert!(error.contains("ambiguous"), "{error}");
        assert_eq!(fixture.notes(), before);
        assert!(!fixture.root.join(".mw").exists());
        assert!(!fixture.root.join("new").exists());
    }

    #[test]
    fn archive_all_selected_explicit_or_fallback_id_duplicates_still_refuse_all_writes() {
        for (path, content) in [
            (
                "duplicate.md",
                "---\nid: ARC-0001\n---\nNon-ticket explicit duplicate\n",
            ),
            ("ARC-0001.md", "Filename fallback duplicate\n"),
            ("arc-0001.md", "Case-fold filename fallback duplicate\n"),
            (
                "duplicate.md",
                "---\nid: project\n---\nSelected project hub duplicate\n",
            ),
        ] {
            let fixture = Fixture::new();
            fs::write(fixture.root.join(path), content).expect("relevant duplicate fixture");
            let before = fixture.notes();
            let error = archive_all(&fixture.ctx, "new/archive")
                .expect_err("selected ticket/hub identity must remain unique")
                .to_string();
            assert!(
                error.contains("duplicate") || error.contains("ambiguous"),
                "{error}"
            );
            assert_eq!(fixture.notes(), before);
            assert!(!fixture.root.join(".mw").exists());
            assert!(!fixture.root.join("new").exists());
        }
    }

    #[test]
    fn archive_all_pending_overlap_short_circuits_before_later_corrupt_history() {
        let fixture = Fixture::new();
        let snapshot = fixture.notes();
        let request = fixture.plan().request;
        let operations = [
            format!("{:032x}", 1),
            format!("{:032x}", 2),
            format!("{:032x}", 3),
        ];
        let locks = acquire(&fixture.ctx, &operations[0]).expect("setup lock");
        let mut progress = Vec::new();
        for operation in &operations[..2] {
            let plan = super::super::plan::build(&fixture.ctx, &request, operation, &snapshot)
                .expect("canonical pending plan");
            initialize(&fixture.ctx, &plan).expect("pending journal");
            let path = journal_path(&fixture.ctx, operation)
                .expect("journal path")
                .join("progress.json");
            progress.push((path.clone(), fs::read(path).expect("original progress")));
        }
        let corrupt = journal_path(&fixture.ctx, &operations[2]).expect("later journal path");
        private_directory(&corrupt).expect("later private journal");
        write_private(
            &corrupt.join("manifest.json"),
            b"corrupt later journal must not be loaded",
        )
        .expect("corrupt third manifest");
        drop(locks);
        let before = fixture.notes();
        let error = archive_all(&fixture.ctx, "new/archive")
            .expect_err("overlap must short circuit before loading third manifest")
            .to_string();
        assert!(
            error.contains("overlapping vault inventory authority"),
            "{error}"
        );
        assert_eq!(fixture.notes(), before);
        for (path, bytes) in progress {
            assert_eq!(fs::read(path).expect("unchanged progress"), bytes);
        }
        assert!(!fixture.root.join(".mw/todos.lock").exists());
        assert!(!fixture.root.join("new").exists());
    }

    #[test]
    fn pending_evidence_aggregate_budget_is_bounded_and_failure_is_read_only() {
        let fixture = Fixture::new();
        let plan = fixture.fail("after_journal");
        let inspection =
            inspect_archive(&fixture.ctx, &plan.operation_id).expect("pending evidence");
        let bytes = serde_json::to_vec(&inspection)
            .expect("fixture evidence size")
            .len();
        let before = fixture.notes();
        let mut used = 0;
        all::account_pending_evidence(&mut used, &inspection, bytes * 2 - 1)
            .expect("first inspection fits");
        assert_eq!(used, bytes);
        let error = all::account_pending_evidence(&mut used, &inspection, bytes * 2 - 1)
            .expect_err("aggregate evidence must not exceed remaining budget");
        assert!(error.to_string().contains("aggregate memory budget"));
        assert_eq!(used, bytes, "failed accounting never retains evidence");
        all::account_pending_evidence(&mut used, &inspection, bytes * 2)
            .expect("exact aggregate limit fits");
        assert_eq!(used, bytes * 2);
        assert_eq!(fixture.notes(), before);
    }

    #[test]
    fn archive_all_selects_unarchived_tickets_inside_archive_root_and_repeats_safely() {
        let fixture = Fixture::new();
        fs::remove_file(fixture.root.join("project/ticket.md")).expect("remove initial fixture");
        fs::create_dir(fixture.root.join("archive/inbox")).expect("inbox");
        fs::create_dir(fixture.root.join("archive/y2026")).expect("year source folder");
        fs::write(
            fixture.root.join("archive/hub.md"),
            "---\nid: life-log\n---\n# Life Log\n",
        )
        .expect("existing source context");
        write_ticket(
            &fixture,
            "archive/inbox/ARC1.md",
            Some("INBOX"),
            "closed",
            Some("2024-03-01"),
            "Inbox work",
        );
        write_ticket(
            &fixture,
            "archive/y2026/task.md",
            Some("YEAR-UNFILED"),
            "completed",
            Some("2026-01-02"),
            "Year work",
        );
        let result = archive_all(&fixture.ctx, "archive")
            .expect("all closed work, not just outside the archive root");
        assert_eq!(result.archived.len(), 2);
        assert!(
            fixture
                .root
                .join("archive/y2024/completed-tickets/ARC1.md")
                .exists()
        );
        assert!(
            fixture
                .root
                .join("archive/y2026/completed-tickets/task.md")
                .exists()
        );
        assert!(!fixture.root.join("archive/inbox/ARC1.md").exists());
        assert!(!fixture.root.join("archive/y2026/task.md").exists());
        let before = fixture.notes();
        let repeat =
            archive_all(&fixture.ctx, "archive").expect("completed collections are still excluded");
        assert!(repeat.archived.is_empty() && !repeat.index_refresh_required);
        assert_eq!(fixture.notes(), before);
    }

    #[test]
    fn archive_all_keeps_completed_collection_records_under_other_roots_unselected() {
        let fixture = Fixture::new();
        fs::create_dir_all(fixture.root.join("previous/y2023/completed-tickets"))
            .expect("other archive collection");
        let path = "previous/y2023/completed-tickets/old.md";
        write_ticket(
            &fixture,
            path,
            Some("OLD-ARCHIVED"),
            "done",
            Some("2023-01-01"),
            "Already archived elsewhere",
        );
        let original = fs::read(fixture.root.join(path)).expect("original archived record");
        let result =
            archive_all(&fixture.ctx, "archive").expect("skip actual collections under any root");
        assert_eq!(result.archived.len(), 1);
        assert_eq!(result.archived[0].ticket_id, "ARC-0001");
        assert_eq!(
            fs::read(fixture.root.join(path)).expect("old archived record"),
            original
        );
    }

    #[test]
    fn archive_all_identical_basenames_in_different_years_preserve_names_and_ids() {
        let fixture = Fixture::new();
        fs::create_dir(fixture.root.join("second-project")).expect("second project");
        fs::write(
            fixture.root.join("second-project/hub.md"),
            "---\nid: second-project\n---\n# Second Project\n",
        )
        .expect("second project hub");
        write_ticket(
            &fixture,
            "second-project/ticket.md",
            Some("SECOND-TICKET"),
            "closed",
            Some("2025-01-01"),
            "Second project work",
        );
        let result = archive_all(&fixture.ctx, "archive")
            .expect("distinct year destinations do not collide within one batch");
        assert_eq!(result.archived.len(), 2);
        for (year, id) in [("2024", "ARC-0001"), ("2025", "SECOND-TICKET")] {
            let destination = format!("archive/y{year}/completed-tickets/ticket.md");
            assert!(result.archived.iter().any(|movement| movement.ticket_id == id && movement.destination == destination));
            assert!(
                fs::read_to_string(fixture.root.join(destination))
                    .expect("archived ticket")
                    .contains(&format!("id: {id}\n"))
            );
        }
        assert!(!fixture.root.join("project/ticket.md").exists());
        assert!(!fixture.root.join("second-project/ticket.md").exists());
        assert!(
            archive_all(&fixture.ctx, "archive")
                .expect("repeat noop")
                .archived
                .is_empty()
        );
    }

    #[test]
    fn archive_all_same_year_destination_collisions_refuse_before_any_effects() {
        for basename in ["ticket.md", "TICKET.md"] {
            let fixture = Fixture::new();
            fs::create_dir(fixture.root.join("second-project")).expect("second project");
            fs::write(
                fixture.root.join("second-project/hub.md"),
                "---\nid: second-project\n---\n# Second Project\n",
            )
            .expect("second project hub");
            write_ticket(
                &fixture,
                &format!("second-project/{basename}"),
                Some("SECOND-TICKET"),
                "closed",
                Some("2024-12-31"),
                "Same-year conflicting work",
            );
            let before = fixture.notes();
            let error = archive_all(&fixture.ctx, "new/archive")
                .expect_err("same full case-folded destination must collide")
                .to_string();
            assert!(error.contains("destination collision"), "{error}");
            assert_eq!(fixture.notes(), before);
            assert!(!fixture.root.join(".mw").exists());
            assert!(!fixture.root.join("new").exists());
        }
    }
}
