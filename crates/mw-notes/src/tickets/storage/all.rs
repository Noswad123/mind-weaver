//! The single public command: bounded global preflight, then checked batches.
use super::*;
use crate::tickets::metadata;

const MAX_OPERATIONS: usize = 10_000;
const MAX_PENDING_EVIDENCE_BYTES: usize = 64 * 1024 * 1024;

fn guard_archive_root(context: &ArchiveContext, archive_root: &str) -> io::Result<()> {
    super::super::plan::safe_path(archive_root)?;
    let path = checked_path(&root(context)?, archive_root)?;
    match checked_metadata(&path) {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => Err(invalid("archive root is occupied by a file")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn discover(
    context: &ArchiveContext,
    snapshot: &VaultSnapshot,
) -> io::Result<(Vec<String>, Vec<ArchiveSkip>)> {
    let root_base = Path::new(&context.notes_root)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let mut selected = Vec::new();
    let mut skipped = Vec::new();
    for (path, image) in &snapshot.notes {
        let opaque = crate::todos::is_managed_archive_document(&image.content);
        let meta = if opaque {
            None
        } else {
            Some(
                metadata::parse(&image.content, !crate::registry::is_readme_path(path))
                    .map_err(|error| invalid(format!("{path}: {error}")))?,
            )
        };
        // Validate identity representation, not unrelated namespace uniqueness.
        // The planner checks selected/hub IDs and affected pre/post link meaning.
        let _ = metadata::registry_id(path, &image.content, root_base, meta.as_ref())?;
        let Some(meta) = meta else {
            continue;
        };
        if !meta.domains.iter().any(|domain| domain == "ticket")
            || !metadata::terminal_status(meta.status.as_deref())
            || metadata::already_archived(path)
        {
            continue;
        }
        let basename = path.rsplit('/').next().unwrap_or(path);
        let reason = if basename.eq_ignore_ascii_case("hub.md")
            || basename.eq_ignore_ascii_case("readme.md")
        {
            Some("structural_source")
        } else if meta.operational {
            Some("mixed_task_source")
        } else if meta.id.is_none() {
            Some("missing_explicit_id")
        } else if meta.invalid_completed_at {
            Some("invalid_completed_at")
        } else if meta.completed_at.is_none() {
            Some("missing_completed_at")
        } else if metadata::archive_date(meta.completed_at.as_deref()).is_err() {
            Some("invalid_completed_at")
        } else {
            None
        };
        if let Some(reason) = reason {
            skipped.push(ArchiveSkip {
                ticket_id: meta.id,
                path: path.clone(),
                reason: reason.into(),
            });
        } else if let Some(id) = meta.id {
            selected.push(id);
        }
    }
    Ok((selected, skipped))
}

pub(super) fn account_pending_evidence(
    used: &mut usize,
    inspection: &ArchiveInspection,
    limit: usize,
) -> io::Result<()> {
    struct Counter {
        bytes: usize,
        limit: usize,
    }
    impl Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.bytes = self
                .bytes
                .checked_add(bytes.len())
                .filter(|size| *size <= self.limit)
                .ok_or_else(|| {
                    invalid("pending archive evidence exceeds aggregate memory budget")
                })?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter {
        bytes: *used,
        limit,
    };
    serde_json::to_writer(&mut counter, inspection)?;
    *used = counter.bytes;
    Ok(())
}

fn pending(context: &ArchiveContext) -> io::Result<(usize, Vec<(String, String)>)> {
    let mw = root(context)?.join(".mw");
    match checked_metadata(&mw) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok((0, Vec::new())),
        Err(error) => return Err(error),
        Ok(metadata) if !metadata.is_dir() => return Err(invalid(".mw is not a directory")),
        Ok(_) => {}
    }
    let directory = mw.join("ticket-archive");
    match checked_metadata(&directory) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok((0, Vec::new())),
        Err(error) => return Err(error),
        Ok(metadata) if !metadata.is_dir() || metadata_mode(&metadata)? != 0o700 => {
            return Err(invalid("unsafe ticket archive history directory"));
        }
        Ok(_) => {}
    }
    let mut operations = Vec::new();
    for entry in fs::read_dir(directory)? {
        if operations.len() >= MAX_OPERATIONS {
            return Err(invalid("ticket archive history exceeds 10000 operations"));
        }
        let operation = entry?
            .file_name()
            .into_string()
            .map_err(|_| invalid("non-UTF8 archive operation"))?;
        if !valid_operation(&operation) {
            return Err(invalid("unknown entry in ticket archive history"));
        }
        operations.push(operation);
    }
    operations.sort();
    let operation_count = operations.len();
    let mut fingerprints = Vec::new();
    let mut authority = BTreeSet::new();
    let mut evidence_bytes = 0;
    for operation in operations {
        // Static evidence lives under today's guarded root. Never consult the
        // filesystem at a root or dashboard recorded in an old completed plan.
        let (plan, journal) = load_with_binding(context, &operation, false)
            .map_err(|error| operation_error(context, &operation, error))?;
        if journal.completed {
            continue;
        }
        if plan.context != *context {
            return Err(invalid(format!(
                "unfinished operation {operation} belongs to a different configured context"
            )));
        }
        // Refuse overlap before building or retaining another full inspection.
        // Every pending plan owns its complete inbound-note inventory.
        if plan
            .inventory
            .iter()
            .any(|note| authority.contains(&note.path))
        {
            return Err(invalid(
                "unfinished archive operations have overlapping vault inventory authority; refusing to choose an order",
            ));
        }
        drop(plan);
        drop(journal);
        let inspection = inspect_archive(context, &operation)?;
        if !inspection.recovery_allowed {
            return Err(invalid(format!(
                "unfinished operation {operation}: {}",
                inspection.conflicts.join("; ")
            )));
        }
        account_pending_evidence(&mut evidence_bytes, &inspection, MAX_PENDING_EVIDENCE_BYTES)?;
        authority.extend(
            inspection
                .plan
                .inventory
                .iter()
                .map(|note| note.path.clone()),
        );
        // No source images survive this iteration; execution reloads and checks
        // this internally computed fingerprint after all candidates validate.
        fingerprints.push((inspection.operation_id, inspection.inspection_digest));
    }
    Ok((operation_count, fingerprints))
}

fn apply(snapshot: &mut VaultSnapshot, plan: &ArchivePlan) {
    snapshot
        .directories
        .extend(plan.directories.iter().cloned());
    for change in &plan.changes {
        if let Some(after) = &change.after {
            snapshot.notes.insert(change.path.clone(), after.clone());
        } else {
            snapshot.notes.remove(&change.path);
        }
    }
}

fn preflight(
    context: &ArchiveContext,
    archive_root: &str,
    ids: &[String],
    mut snapshot: VaultSnapshot,
    mut entries: usize,
) -> io::Result<()> {
    let mut needs_mw = !root(context)?.join(".mw").try_exists()?;
    for batch in ids.chunks(32) {
        let request = ArchiveRequest {
            ticket_ids: batch.to_vec(),
            archive_root: archive_root.into(),
        };
        let plan = super::super::plan::build(context, &request, &random_operation()?, &snapshot)?;
        validate_plan(context, &plan)?;
        entry_headroom(context, &plan, entries)?;
        let creates = plan.changes.iter().filter(|c| c.before.is_none()).count();
        let removes = plan.changes.iter().filter(|c| c.after.is_none()).count();
        let added = plan.directories.len() + creates + usize::from(needs_mw);
        if entries
            .checked_add(added)
            .is_none_or(|peak| peak > MAX_ENTRIES)
        {
            return Err(invalid(
                "all-ticket batch sequence lacks filesystem entry headroom",
            ));
        }
        entries = entries
            .checked_add(added)
            .and_then(|n| n.checked_sub(removes))
            .ok_or_else(|| invalid("batch inventory accounting overflow"))?;
        needs_mw = false;
        apply(&mut snapshot, &plan);
    }
    Ok(())
}

pub fn archive_all(context: &ArchiveContext, archive_root: &str) -> io::Result<ArchiveAllResult> {
    let mut archived = Vec::new();
    let mut resumed_operations = 0;
    let mut fresh_batches = 0;
    let mut active_operation: Option<String> = None;
    let outcome = (|| {
        guard_archive_root(context, archive_root)?;
        let (initial_operations, initial_fingerprints) = pending(context)?;
        let compatibility = root(context)?.join(".mw/todos.lock");
        let owned_stale = match read_bounded(&compatibility, 256) {
            Ok(bytes) => ticket_marker(&bytes),
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => return Err(error),
        };
        let run = random_operation()?;
        let mut locks = None;
        if !initial_fingerprints.is_empty() || owned_stale {
            locks = Some(acquire(context, &run)?);
            let (operation_count, fresh_pending) = pending(context)?;
            if operation_count != initial_operations || fresh_pending != initial_fingerprints {
                return Err(invalid(
                    "unfinished archive evidence changed while acquiring the lock",
                ));
            }
            for (operation, digest) in fresh_pending {
                let inspection = inspect_archive(context, &operation)?;
                if inspection.inspection_digest != digest {
                    return Err(invalid(
                        "unfinished archive evidence changed before resumption",
                    ));
                }
                active_operation = Some(inspection.operation_id.clone());
                execute(context, &inspection.plan, inspection.journal)
                    .map_err(|error| operation_error(context, &inspection.operation_id, error))?;
                archived.extend(inspection.plan.moves);
                resumed_operations += 1;
                active_operation = None;
            }
        }
        let (snapshot, entries) = scan_counted(context)?;
        let (ids, skipped) = discover(context, &snapshot)?;
        if ids.is_empty() {
            return Ok(ArchiveAllResult {
                version: VERSION,
                index_refresh_required: !archived.is_empty(),
                archived: std::mem::take(&mut archived),
                skipped,
                resumed_operations,
            });
        }
        if initial_operations
            .checked_add(ids.len().div_ceil(32))
            .is_none_or(|count| count > MAX_OPERATIONS)
        {
            return Err(invalid(
                "all-ticket batch sequence exceeds the 10000-operation history bound",
            ));
        }
        // Simulate every batch before any fresh note publication. Retain only
        // the frozen IDs and evolving snapshot, never a queue of stale images.
        preflight(context, archive_root, &ids, snapshot.clone(), entries)?;
        if locks.is_none() {
            locks = Some(acquire(context, &run)?);
            let (operation_count, pending) = pending(context)?;
            if operation_count != initial_operations || !pending.is_empty() {
                return Err(invalid("archive history changed while acquiring the lock"));
            }
        }
        let (fresh, entries) = scan_counted(context)?;
        if fresh != snapshot {
            return Err(invalid("vault changed during all-ticket preflight"));
        }
        preflight(context, archive_root, &ids, fresh, entries)?;
        let mut expected = snapshot;
        for batch in ids.chunks(32) {
            let (fresh, entries) = scan_counted(context)?;
            if fresh != expected {
                return Err(invalid("vault changed between checked archive batches"));
            }
            let request = ArchiveRequest {
                ticket_ids: batch.to_vec(),
                archive_root: archive_root.into(),
            };
            let plan = super::super::plan::build(context, &request, &random_operation()?, &fresh)?;
            validate_plan(context, &plan)?;
            entry_headroom(context, &plan, entries)?;
            let check = scan(context)?;
            if super::super::plan::build(context, &request, &plan.operation_id, &check)? != plan {
                return Err(invalid("vault changed before checked batch publication"));
            }
            active_operation = Some(plan.operation_id.clone());
            let journal = initialize(context, &plan)?;
            execute(context, &plan, journal)
                .map_err(|error| operation_error(context, &plan.operation_id, error))?;
            apply(&mut expected, &plan);
            archived.extend(plan.moves);
            fresh_batches += 1;
            active_operation = None;
        }
        drop(locks);
        Ok(ArchiveAllResult {
            version: VERSION,
            index_refresh_required: !archived.is_empty(),
            archived: std::mem::take(&mut archived),
            skipped,
            resumed_operations,
        })
    })();
    outcome.map_err(|error: io::Error| {
        let phase = active_operation.map_or_else(|| "no additional operation was started".into(), |op| format!("operation {op} may already be partially published"));
        io::Error::new(error.kind(), format!("ticket archive stopped after {fresh_batches} confirmed fresh batches and {resumed_operations} resumed operations: {error}; {phase}. Resolve the reported conflict and rerun mw tickets archive; earlier completed batches are not rolled back"))
    })
}
