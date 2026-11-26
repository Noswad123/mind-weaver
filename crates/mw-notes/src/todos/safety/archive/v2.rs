//! Sidecar-aware archive protocol. V1 DTOs and historical receipts remain frozen.
//! A durable publication journal repairs interruptions; completed ledgers are portable.
use super::*;

const MARKER: &str = "<!-- mw-archive-ledger:v2 -->\n";
const TRAILER: &[u8] = b"\n<!-- mw-archive-end:v2 -->\n";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ArchivePlanV2 {
    pub schema_version: String,
    pub kind: String,
    pub operation: ArchivePlan,
    pub manifest_revision: String,
    pub post_dashboard_revision: String,
    pub post_manifest_revision: String,
}

struct Entry {
    plan: ArchivePlanV2,
    phase: String,
    payload: Vec<u8>,
}
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ReceiptV2 {
    plan: ArchivePlanV2,
    phase: String,
}
struct History {
    prefix: Vec<u8>,
    entries: Vec<Entry>,
}

pub(super) fn is_v2(snapshot: &Snapshot) -> bool {
    snapshot
        .bytes
        .as_deref()
        .and_then(|b| std::str::from_utf8(b).ok())
        .is_some_and(|text| {
            extract_frontmatter_prefix(text)
                .ok()
                .flatten()
                .is_some_and(|p| text[p.len()..].starts_with(MARKER))
        })
}

pub fn is_archive_v2(path: impl AsRef<Path>) -> io::Result<bool> {
    Ok(is_v2(&checked(path.as_ref())?))
}

fn valid(plan: &ArchivePlanV2) -> io::Result<()> {
    validate_plan(&plan.operation)?;
    let hash = |s: &str| s.strip_prefix("sha256:").is_some_and(|h| valid_hex(h, 64));
    if plan.schema_version != "2"
        || plan.kind != "task-archive-plan"
        || !(plan.manifest_revision == "absent" || hash(&plan.manifest_revision))
        || !hash(&plan.post_dashboard_revision)
        || !hash(&plan.post_manifest_revision)
    {
        return Err(invalid("invalid archive V2 plan"));
    }
    Ok(())
}

fn configured_v2(root: &Path, dashboard: &Path, plan: &ArchivePlanV2) -> io::Result<PathBuf> {
    valid(plan)?;
    let operation = &plan.operation;
    let archive = destination(Path::new(&operation.archive_path))?;
    if Path::new(&operation.notes_dir) != root
        || Path::new(&operation.dashboard_path) != destination(dashboard)?
        || Path::new(&operation.archive_path) != archive
        || !archive
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("md"))
        || archive.strip_prefix(root).is_ok_and(|p| {
            p.components()
                .any(|c| c.as_os_str() == ".mw" || c.as_os_str() == ".git")
        })
    {
        return Err(invalid(
            "archive V2 plan/inspection does not match the configured canonical root, dashboard, or destination",
        ));
    }
    Ok(archive)
}

impl History {
    fn read(snapshot: &Snapshot) -> io::Result<Self> {
        let Some(bytes) = &snapshot.bytes else {
            return Ok(Self {
                prefix: Vec::new(),
                entries: Vec::new(),
            });
        };
        if bytes.len() > MAX_LEDGER {
            return Err(invalid("V2 archive exceeds ledger limit"));
        }
        let text = std::str::from_utf8(bytes).map_err(|_| invalid("V2 ledger is not UTF-8"))?;
        let prefix = extract_frontmatter_prefix(text)?
            .ok_or_else(|| invalid("V2 archive needs managed frontmatter"))?;
        let head = "---\nid: mw-archive-";
        let tail = "\ntask_active: false\n---\n";
        if !prefix.starts_with(head)
            || !prefix.ends_with(tail)
            || prefix.len() != head.len() + 32 + tail.len()
            || !valid_hex(&prefix[head.len()..head.len() + 32], 32)
            || !text[prefix.len()..].starts_with(MARKER)
        {
            return Err(invalid(
                "not a V2 archive; choose a new artifact rather than overwrite ordinary notes or V1 history",
            ));
        }
        let start = prefix.len() + MARKER.len();
        let mut history = Self {
            prefix: bytes[..start].to_vec(),
            entries: Vec::new(),
        };
        let mut pos = start;
        let mut operations = BTreeSet::new();
        while pos < bytes.len() {
            if history.entries.len() >= MAX_RECORDS {
                return Err(invalid("V2 archive operation limit"));
            }
            let end = bytes[pos..]
                .iter()
                .position(|b| *b == b'\n')
                .map(|n| pos + n)
                .ok_or_else(|| invalid("incomplete V2 receipt"))?;
            let line =
                std::str::from_utf8(&bytes[pos..end]).map_err(|_| invalid("receipt UTF-8"))?;
            let hex = line
                .strip_prefix("<!-- mw-archive-receipt:v2:")
                .and_then(|s| s.strip_suffix(" -->"))
                .filter(|s| s.len() <= MAX_RECEIPT * 2)
                .ok_or_else(|| invalid("invalid V2 receipt frame"))?;
            let receipt: ReceiptV2 = serde_json::from_slice(&decode(hex)?)
                .map_err(|e| invalid(format!("invalid V2 receipt: {e}")))?;
            let plan = receipt.plan;
            valid(&plan)?;
            if !matches!(receipt.phase.as_str(), "archiveCopied" | "completed")
                || history
                    .entries
                    .last()
                    .is_some_and(|e| e.phase != "completed")
            {
                return Err(invalid("invalid V2 phase or incomplete earlier operation"));
            }
            let expected = if history.entries.is_empty() {
                "absent".into()
            } else {
                revision(&bytes[..pos])
            };
            if plan.operation.archive_revision != expected
                || !operations.insert(plan.operation.operation_id.clone())
            {
                return Err(invalid("inconsistent V2 history chain"));
            }
            let payload_start = end + 1;
            let payload_end = payload_start
                .checked_add(plan.operation.raw_byte_count)
                .ok_or_else(|| invalid("V2 payload overflow"))?;
            let payload = bytes
                .get(payload_start..payload_end)
                .ok_or_else(|| invalid("incomplete V2 payload"))?
                .to_vec();
            std::str::from_utf8(&payload).map_err(|_| invalid("V2 payload UTF-8"))?;
            let mut offset = 0;
            for item in &plan.operation.items {
                let block = payload
                    .get(offset..offset + item.byte_length)
                    .ok_or_else(|| invalid("invalid V2 payload span"))?;
                if revision(block) != item.block_revision {
                    return Err(invalid("V2 archive payload integrity failure"));
                }
                offset += item.byte_length;
            }
            if bytes.get(payload_end..payload_end + TRAILER.len()) != Some(TRAILER) {
                return Err(invalid("V2 payload trailer missing"));
            }
            pos = payload_end + TRAILER.len();
            history.entries.push(Entry {
                plan,
                phase: receipt.phase,
                payload,
            });
        }
        if history.entries.is_empty() || history.bytes()? != *bytes {
            return Err(invalid("empty or noncanonical V2 ledger"));
        }
        Ok(history)
    }

    fn bytes(&self) -> io::Result<Vec<u8>> {
        let mut out = self.prefix.clone();
        for entry in &self.entries {
            let json = serde_json::to_vec(&ReceiptV2 {
                plan: entry.plan.clone(),
                phase: entry.phase.clone(),
            })
            .map_err(|e| invalid(e.to_string()))?;
            if json.len() > MAX_RECEIPT {
                return Err(invalid("V2 receipt too large"));
            }
            out.extend_from_slice(
                format!("<!-- mw-archive-receipt:v2:{} -->\n", encode(&json)).as_bytes(),
            );
            out.extend_from_slice(&entry.payload);
            out.extend_from_slice(TRAILER);
        }
        if out.len() > MAX_LEDGER {
            return Err(invalid("V2 ledger too large"));
        }
        Ok(out)
    }
}

pub(super) fn validate_ledger(snapshot: &Snapshot) -> io::Result<()> {
    let history = History::read(snapshot)?;
    if history.entries.iter().any(|e| e.phase != "completed") {
        return Err(invalid(
            "incomplete archive operation; recover dashboard publication before migration or capture",
        ));
    }
    Ok(())
}

// Called only after the journal has verified every exact post-state, before deleting intent.
pub(in crate::todos::safety) fn complete_publication(
    before: &Snapshot,
    after: &[u8],
) -> io::Result<()> {
    let mut history = History::read(&Snapshot {
        path: before.path.clone(),
        bytes: Some(after.to_vec()),
    })?;
    history
        .entries
        .last_mut()
        .ok_or_else(|| invalid("missing V2 receipt"))?
        .phase = "completed".into();
    let completed = history.bytes()?;
    let current = checked(&before.path)?;
    if current.bytes.as_deref() == Some(completed.as_slice()) {
        return Ok(());
    }
    if current.bytes.as_deref() != Some(after) {
        return Err(invalid("V2 completion archive changed"));
    }
    publish(&current, &completed)?;
    Ok(())
}

pub(in crate::todos::safety) fn completed_publication(
    after: &[u8],
    path: &Path,
) -> io::Result<Vec<u8>> {
    let mut history = History::read(&Snapshot {
        path: path.to_path_buf(),
        bytes: Some(after.to_vec()),
    })?;
    history
        .entries
        .last_mut()
        .ok_or_else(|| invalid("missing V2 receipt"))?
        .phase = "completed".into();
    history.bytes()
}

pub(in crate::todos::safety) fn validate_publication(
    before: &Snapshot,
    after: &[u8],
) -> io::Result<ArchivePlanV2> {
    let old = History::read(before)?;
    validate_ledger(before)?;
    let next = History::read(&Snapshot {
        path: before.path.clone(),
        bytes: Some(after.to_vec()),
    })?;
    if next.entries.len() != old.entries.len() + 1 {
        return Err(invalid("V2 publication must append exactly one receipt"));
    }
    if !old.entries.is_empty() && !after.starts_with(before.bytes.as_deref().unwrap()) {
        return Err(invalid("V2 publication altered historical bytes"));
    }
    let last = &next.entries.last().unwrap().plan;
    if next.entries.last().unwrap().phase != "archiveCopied" {
        return Err(invalid("publication requires copy-phase receipt"));
    }
    let plan = &last.operation;
    if Path::new(&plan.archive_path) != before.path || plan.archive_revision != state(before) {
        return Err(invalid("V2 publication archive binding mismatch"));
    }
    Ok(last.clone())
}
pub(super) fn archived_ids(snapshot: &Snapshot) -> io::Result<BTreeSet<String>> {
    validate_ledger(snapshot)?;
    Ok(History::read(snapshot)?
        .entries
        .into_iter()
        .flat_map(|e| {
            e.plan
                .operation
                .items
                .into_iter()
                .filter_map(|i| i.task.stable_id)
        })
        .collect())
}

fn prepare_v2(
    root: &Path,
    dashboard_path: &Path,
    archive_path: &Path,
    ids: &[String],
    expected: &str,
    op: &str,
) -> io::Result<(
    Prepared,
    projection::Dashboard,
    projection::Bundle,
    ArchivePlanV2,
)> {
    let root = fs::canonicalize(root)?;
    let dashboard = projection::Dashboard::load(&root, dashboard_path)?;
    if dashboard.legacy {
        return Err(invalid(
            "archive V2 requires a clean dashboard; explicitly convert it first",
        ));
    }
    if pending(&dashboard.rows(false)?) {
        return Err(invalid("pending dashboard checkbox edits; sync first"));
    }
    let archive_path = destination(archive_path)?;
    if !archive_path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("md"))
    {
        return Err(invalid("archive V2 destination must be Markdown (.md)"));
    }
    if archive_path.strip_prefix(&root).is_ok_and(|p| {
        p.components()
            .any(|c| c.as_os_str() == ".mw" || c.as_os_str() == ".git")
    }) {
        return Err(invalid(
            "archive V2 must not be inside an excluded metadata directory",
        ));
    }
    let history = History::read(&checked(&archive_path)?)?;
    validate_ledger(&checked(&archive_path)?)?;
    if history
        .entries
        .iter()
        .any(|e| e.plan.operation.operation_id == op)
    {
        return Err(invalid(
            "V2 operation already exists; recover publication explicitly, never retry commit",
        ));
    }
    if history.entries.len() >= MAX_RECORDS {
        return Err(invalid("V2 archive operation limit; select a new artifact"));
    }
    // Reuse the proven V1 source-selection/span/survivor logic, but not its publisher or ledger.
    let p = prepare_source_v2(&root, dashboard_path, &archive_path, ids, expected, op)?;
    let survivors = scan_task_snapshots_with(
        &root,
        Some((
            &p.plan.source_path,
            std::str::from_utf8(&p.post).map_err(|_| invalid("post source UTF-8"))?,
        )),
    )?
    .0;
    let bundle = dashboard.render(&survivors)?;
    let plan = ArchivePlanV2 {
        schema_version: "2".into(),
        kind: "task-archive-plan".into(),
        operation: p.plan.clone(),
        manifest_revision: state(&dashboard.sidecar),
        post_dashboard_revision: revision(&bundle.markdown),
        post_manifest_revision: revision(
            bundle
                .manifest
                .as_deref()
                .ok_or_else(|| invalid("V2 manifest missing"))?,
        ),
    };
    valid(&plan)?;
    Ok((p, dashboard, bundle, plan))
}

pub fn plan_archive_v2(
    root: impl AsRef<Path>,
    dashboard: impl AsRef<Path>,
    archive: impl AsRef<Path>,
    ids: &[String],
    expected: &str,
) -> io::Result<ArchivePlanV2> {
    Ok(prepare_v2(
        root.as_ref(),
        dashboard.as_ref(),
        archive.as_ref(),
        ids,
        expected,
        &nonce()?,
    )?
    .3)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ArchiveResultV2 {
    pub schema_version: String,
    pub kind: String,
    pub operation_id: String,
    pub phase: String,
    pub source_pruned: bool,
    pub projection_updated: bool,
    pub archive_path: String,
    pub source_path: String,
    pub already_complete: bool,
    pub task_count: usize,
    pub raw_byte_count: usize,
    pub source_revision: String,
    pub archive_revision: String,
    pub dashboard_revision: String,
    pub manifest_revision: String,
}

fn result_v2(
    plan: &ArchivePlanV2,
    pruned: bool,
    updated: bool,
    already: bool,
) -> io::Result<ArchiveResultV2> {
    let p = &plan.operation;
    Ok(ArchiveResultV2 {
        schema_version: "2".into(),
        kind: "task-archive-result".into(),
        operation_id: p.operation_id.clone(),
        phase: "completed".into(),
        source_pruned: pruned,
        projection_updated: updated,
        archive_path: p.archive_path.clone(),
        source_path: p.source_path.clone(),
        already_complete: already,
        task_count: p.task_count,
        raw_byte_count: p.raw_byte_count,
        source_revision: state(&checked(&Path::new(&p.notes_dir).join(&p.source_path))?),
        archive_revision: state(&checked(Path::new(&p.archive_path))?),
        dashboard_revision: state(&checked(Path::new(&p.dashboard_path))?),
        manifest_revision: state(&checked(&projection::sidecar_path(Path::new(
            &p.dashboard_path,
        )))?),
    })
}

fn recovery_bundle(
    root: &Path,
    loaded: &projection::Dashboard,
    plan: &ArchivePlan,
) -> io::Result<projection::Bundle> {
    // Receipt-bound scanning supports historical source vocabulary, never old positional IDs.
    let mut todos = archive_scan(root, Some(plan), None, true)?.0;
    for task in &mut todos {
        if task.todo_section == "Next" {
            task.todo_section = "Do Now".into();
        }
    }
    loaded.render(&todos)
}

pub fn commit_archive_v2(
    root: impl AsRef<Path>,
    dashboard: impl AsRef<Path>,
    confirmed: &ArchivePlanV2,
) -> io::Result<ArchiveResultV2> {
    valid(confirmed)?;
    let root = fs::canonicalize(root)?;
    let archive_path = configured_v2(&root, dashboard.as_ref(), confirmed)?;
    let _locks = locks(&root, &archive_path)?;
    let _dashboard_lock = publication::DashboardLock::acquire(dashboard.as_ref())?;
    let ids: Vec<_> = confirmed
        .operation
        .items
        .iter()
        .map(|i| i.task.id.clone())
        .collect();
    let (p, loaded, bundle, actual) = prepare_v2(
        &root,
        dashboard.as_ref(),
        Path::new(&confirmed.operation.archive_path),
        &ids,
        &confirmed.operation.source_revision,
        &confirmed.operation.operation_id,
    )?;
    let mut normalized = actual.clone();
    normalized.operation = confirmed.operation.clone();
    if normalized != *confirmed || !same_plan_semantics(&actual.operation, &confirmed.operation) {
        return Err(invalid("stale/altered V2 archive plan; preview again"));
    }
    let mut history = History::read(&p.archive)?;
    if history.prefix.is_empty() {
        history.prefix = format!(
            "---\nid: mw-archive-{}\ntask_active: false\n---\n{MARKER}",
            nonce()?
        )
        .into_bytes();
    }
    history.entries.push(Entry {
        plan: confirmed.clone(),
        phase: "archiveCopied".into(),
        payload: p.payload,
    });
    let bytes = history.bytes()?;
    loaded.recheck()?;
    publication::publish_projection(
        &root,
        &loaded.snapshot,
        &[(&p.source, &p.post)],
        &bundle.markdown,
        Some((&loaded.sidecar, bundle.manifest.as_deref().unwrap())),
        Some((&p.archive, &bytes)),
    )?;
    result_v2(confirmed, true, true, false)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ArchiveInspectionV2 {
    pub schema_version: String,
    pub kind: String,
    pub plan: ArchivePlanV2,
    pub archive_revision: String,
    pub source_revision: String,
    pub dashboard_revision: String,
    pub manifest_revision: String,
    pub phase: String,
    pub source_state: String,
    pub next_action: String,
    #[serde(deserialize_with = "required_nullable_string")]
    pub blocked_reason: Option<String>,
    pub projection_status: String,
}

pub fn inspect_archive_v2(
    root: impl AsRef<Path>,
    dashboard: impl AsRef<Path>,
    archive: impl AsRef<Path>,
    operation: &str,
) -> io::Result<ArchiveInspectionV2> {
    let root = fs::canonicalize(root)?;
    let dashboard = destination(dashboard.as_ref())?;
    let snapshot = checked(&destination(archive.as_ref())?)?;
    let history = History::read(&snapshot)?;
    let entry = history
        .entries
        .iter()
        .find(|e| e.plan.operation.operation_id == operation)
        .ok_or_else(|| invalid("V2 receipt not found"))?;
    let p = &entry.plan.operation;
    if Path::new(&p.notes_dir) != root
        || Path::new(&p.dashboard_path) != dashboard
        || Path::new(&p.archive_path) != snapshot.path
    {
        return Err(invalid(
            "V2 receipt context mismatch; portable history does not authorize relocated recovery",
        ));
    }
    let source_path = Path::new(&p.notes_dir).join(&p.source_path);
    if destination(&source_path)? != source_path {
        return Err(invalid("V2 source directory alias refused"));
    }
    let source = checked(&source_path)?;
    let dashboard_snapshot = checked(&dashboard)?;
    let sidecar = checked(&projection::sidecar_path(&dashboard))?;
    let source_state = if state(&source) == p.post_source_revision {
        "post"
    } else if state(&source) == p.source_revision {
        "pre"
    } else if source.bytes.is_none() {
        "missing"
    } else {
        "changed"
    };
    let mut next = "none";
    let mut status = "blocked";
    let mut blocked = None;
    let check = (|| -> io::Result<()> {
        if let Err(e) =
            publication::ensure_root_idle(&root).and_then(|_| publication::ensure_idle(&dashboard))
        {
            next = "recoverPublication";
            status = "interrupted";
            return Err(e);
        }
        if entry.phase != "completed" {
            return Err(invalid(
                "copy-only archive; recover the original dashboard publication journal first; never re-prune from task IDs",
            ));
        }
        if source_state != "post" {
            return Err(invalid(
                "source differs from receipt post-state; preserve evidence; archive recovery cannot prune changed, missing or restored source",
            ));
        }
        let loaded = projection::Dashboard::load(&root, &dashboard)?;
        if loaded.snapshot.bytes != dashboard_snapshot.bytes
            || loaded.sidecar.bytes != sidecar.bytes
        {
            return Err(invalid("dashboard/manifest changed during V2 inspection"));
        }
        if loaded.legacy {
            return Err(invalid("V2 recovery refuses an inline dashboard"));
        }
        if pending(&loaded.rows(false)?) {
            status = "pending";
            return Err(invalid(
                "pending dashboard checkbox edits; sync or restore after review before archive recovery",
            ));
        }
        checkpoint("archive-v2-inspection-before-scan");
        let bundle = recovery_bundle(&root, &loaded, p)?;
        snapshot.recheck()?;
        source.recheck()?;
        dashboard_snapshot.recheck()?;
        sidecar.recheck()?;
        status = if dashboard_snapshot.bytes.as_deref() == Some(&bundle.markdown)
            && sidecar.bytes.as_deref() == bundle.manifest.as_deref()
        {
            "current"
        } else if dashboard_snapshot.bytes.is_none() && sidecar.bytes.is_none() {
            "missing"
        } else {
            "stale"
        };
        // The receipt proves its original pair; a later source edit is not authority to replay it.
        if state(&dashboard_snapshot) == entry.plan.post_dashboard_revision
            && state(&sidecar) == entry.plan.post_manifest_revision
            && status == "current"
        {
            next = "none";
        } else if status != "current" {
            next = "refreshOnly";
        }
        Ok(())
    })();
    if let Err(e) = check {
        blocked = Some(e.to_string());
    }
    Ok(ArchiveInspectionV2 {
        schema_version: "2".into(),
        kind: "task-archive-inspection".into(),
        plan: entry.plan.clone(),
        archive_revision: state(&snapshot),
        source_revision: state(&source),
        dashboard_revision: state(&dashboard_snapshot),
        manifest_revision: state(&sidecar),
        phase: entry.phase.clone(),
        source_state: source_state.into(),
        next_action: next.into(),
        blocked_reason: blocked,
        projection_status: status.into(),
    })
}

pub fn recover_archive_v2(
    root: impl AsRef<Path>,
    dashboard: impl AsRef<Path>,
    observed: &ArchiveInspectionV2,
) -> io::Result<ArchiveResultV2> {
    if observed.schema_version != "2" || observed.kind != "task-archive-inspection" {
        return Err(invalid("unsupported V2 inspection"));
    }
    let root = fs::canonicalize(root)?;
    let archive_path = configured_v2(&root, dashboard.as_ref(), &observed.plan)?;
    let _locks = locks(&root, &archive_path)?;
    let _dashboard_lock = publication::DashboardLock::acquire(dashboard.as_ref())?;
    if inspect_archive_v2(
        &root,
        &dashboard,
        &observed.plan.operation.archive_path,
        &observed.plan.operation.operation_id,
    )? != *observed
    {
        return Err(invalid("stale/altered V2 inspection"));
    }
    if let Some(reason) = &observed.blocked_reason {
        return Err(invalid(format!("recovery blocked: {reason}")));
    }
    checkpoint("archive-v2-recovery-after-inspect");
    let p = &observed.plan.operation;
    let archive = checked(&archive_path)?;
    let loaded = projection::Dashboard::load(&root, dashboard.as_ref())?;
    let source = checked(&root.join(&p.source_path))?;
    if state(&archive) != observed.archive_revision
        || state(&source) != observed.source_revision
        || state(&source) != p.post_source_revision
        || state(&loaded.snapshot) != observed.dashboard_revision
        || state(&loaded.sidecar) != observed.manifest_revision
    {
        return Err(invalid(
            "V2 inspection observation changed after locked verification; no automatic adoption",
        ));
    }
    if loaded.legacy || pending(&loaded.rows(false)?) {
        return Err(invalid(
            "V2 recovery requires a clean dashboard without pending checkbox edits",
        ));
    }
    if observed.next_action == "none" {
        archive.recheck()?;
        source.recheck()?;
        loaded.recheck()?;
        return result_v2(&observed.plan, false, false, true);
    }
    if observed.next_action != "refreshOnly" {
        return Err(invalid("unsupported V2 recovery action"));
    }
    let bundle = recovery_bundle(&root, &loaded, p)?;
    checkpoint("archive-v2-recovery-before-publication");
    archive.recheck()?;
    source.recheck()?;
    loaded.recheck()?;
    publication::publish_projection(
        &root,
        &loaded.snapshot,
        &[(&source, source.bytes.as_deref().unwrap())],
        &bundle.markdown,
        Some((&loaded.sidecar, bundle.manifest.as_deref().unwrap())),
        None,
    )?;
    result_v2(&observed.plan, false, true, false)
}

#[cfg(test)]
mod tests;
