//! Portable writeback state, not a cache. Source notes remain authoritative.
use super::*;
use serde::{Deserialize, Serialize};

const GENERATION: &str = "mw_dashboard_generation";
const EXTERNAL_V1_POLICY: &str = "Complete all pending V1 archive operations before conversion, including external archives. Only the notes root and explicitly listed archive paths are checked; unlisted external archives cannot be discovered.";

fn frontmatter_value(prefix: &str) -> io::Result<serde_yaml::Value> {
    let mut lines = prefix.split_inclusive('\n');
    let start = lines.next().unwrap().len();
    let end = prefix.len() - lines.next_back().unwrap().len();
    serde_yaml::from_str(&prefix[start..end])
        .map_err(|e| invalid(format!("invalid dashboard frontmatter: {e}")))
}

pub(super) fn has_generation_marker(content: &str) -> io::Result<bool> {
    let Some(prefix) = extract_frontmatter_prefix(content)? else {
        return Ok(false);
    };
    Ok(frontmatter_value(prefix)?
        .as_mapping()
        .is_some_and(|m| m.contains_key(GENERATION)))
}

fn generation_field(prefix: Option<&str>) -> io::Result<Option<String>> {
    let Some(prefix) = prefix else {
        return Ok(None);
    };
    let yaml = frontmatter_value(prefix)?;
    let Some(value) = yaml.as_mapping().and_then(|m| m.get(GENERATION)) else {
        return Ok(None);
    };
    value.as_str().filter(|s| valid_hex(s, 32)).map(|s| Some(s.to_string()))
        .ok_or_else(|| invalid("reserved mw_dashboard_generation must be a 32-character lowercase hexadecimal string"))
}

fn with_generation(prefix: &str, token: &str) -> io::Result<String> {
    let yaml = frontmatter_value(prefix)?;
    if !yaml.is_null() && !yaml.is_mapping() {
        return Err(invalid(
            "clean dashboard generation requires mapping frontmatter; metadata preserved",
        ));
    }
    let old = yaml.as_mapping().and_then(|m| m.get(GENERATION));
    if old.and_then(serde_yaml::Value::as_str) == Some(token) {
        return Ok(prefix.to_string());
    }
    let key = Regex::new(r#"^(?:mw_dashboard_generation|'mw_dashboard_generation'|"mw_dashboard_generation"):[ \t]*(.*)$"#).unwrap();
    let mut offset = 0;
    let mut field = None;
    for line in prefix.split_inclusive('\n') {
        if let Some(captures) = key.captures(line.trim_end_matches(['\r', '\n'])) {
            if captures[1]
                .trim_start()
                .starts_with(['|', '>', '&', '*', '!', '[', '{'])
            {
                return Err(invalid(
                    "reserved dashboard generation must use a simple single-line scalar; metadata preserved",
                ));
            }
            field = Some((offset, offset + line.len()));
        }
        offset += line.len();
    }
    if old.is_some() && field.is_none() {
        return Err(invalid(
            "cannot losslessly locate reserved dashboard generation field; use a top-level single-line field",
        ));
    }
    let newline = if prefix.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let closing = prefix.len() - prefix.split_inclusive('\n').next_back().unwrap().len();
    let (start, end) = field.unwrap_or((closing, closing));
    let result = format!(
        "{}{}: \"{}\"{}{}",
        &prefix[..start],
        GENERATION,
        token,
        newline,
        &prefix[end..]
    );
    if generation_field(Some(&result))?.as_deref() != Some(token) {
        return Err(invalid(
            "reserved dashboard generation update could not be proven lossless",
        ));
    }
    let mut expected = yaml.as_mapping().cloned().unwrap_or_default();
    expected.remove(GENERATION);
    let changed = frontmatter_value(&result)?;
    let mut actual = changed.as_mapping().cloned().unwrap_or_default();
    actual.remove(GENERATION);
    if actual != expected {
        return Err(invalid(
            "dashboard generation update changed unrelated metadata; metadata preserved",
        ));
    }
    Ok(result)
}

pub(super) fn has_inline_markers(body: &str) -> bool {
    body.lines().any(|line| {
        let line = line.trim();
        [
            "<!-- mw-dashboard:",
            "<!-- mw-dashboard-layout:",
            "<!-- mw-dashboard-baseline:",
        ]
        .iter()
        .any(|prefix| line.starts_with(prefix))
    })
}

pub(super) fn sidecar_path(path: &Path) -> PathBuf {
    path.with_file_name(format!(
        ".{}.mw.json",
        path.file_name().unwrap().to_string_lossy()
    ))
}

pub fn dashboard_is_legacy(root: impl AsRef<Path>, path: impl AsRef<Path>) -> io::Result<bool> {
    let loaded = Dashboard::load(root.as_ref(), path.as_ref())?;
    loaded.rows(false)?;
    Ok(loaded.legacy)
}

pub(super) fn validate_bundle(
    root: &Path,
    path: &Path,
    markdown: &[u8],
    manifest: &[u8],
) -> io::Result<()> {
    let loaded = Dashboard {
        snapshot: Snapshot {
            path: path.to_path_buf(),
            bytes: Some(markdown.to_vec()),
        },
        sidecar: Snapshot {
            path: sidecar_path(path),
            bytes: Some(manifest.to_vec()),
        },
        root: fs::canonicalize(root)?,
        legacy: false,
    };
    if pending(&loaded.rows(false)?) {
        return Err(invalid(
            "publication manifest does not baseline its rendered checkboxes",
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Row {
    area: String,
    baseline: Baseline,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Manifest {
    schema_version: String,
    kind: String,
    notes_dir: PathBuf,
    dashboard_path: PathBuf,
    layout_revision: String,
    baseline_revision: String,
    rows: Vec<Row>,
}

impl Manifest {
    fn generation(&self) -> io::Result<String> {
        let hash = revision(&serde_json::to_vec(self).map_err(|e| invalid(e.to_string()))?);
        Ok(hash[7..39].to_string())
    }
}

pub(super) struct Dashboard {
    pub snapshot: Snapshot,
    pub sidecar: Snapshot,
    root: PathBuf,
    pub legacy: bool,
}

pub(super) struct Bundle {
    pub markdown: Vec<u8>,
    pub manifest: Option<Vec<u8>>,
}

impl Dashboard {
    pub fn load(root: &Path, path: &Path) -> io::Result<Self> {
        Self::load_with_reset(root, path, false)
    }

    pub fn load_with_reset(root: &Path, path: &Path, reset: bool) -> io::Result<Self> {
        let root = fs::canonicalize(root)?;
        let path = publication::canonical_destination(path)?;
        publication::ensure_idle(&path)?;
        let snapshot = Snapshot::read(&path)?;
        let sidecar = Snapshot::read(&sidecar_path(&path))?;
        publication::canonical_destination(&sidecar.path)?;
        let legacy = snapshot.bytes.as_deref().is_some_and(|b| {
            let content = String::from_utf8_lossy(b);
            let start = extract_frontmatter_prefix(&content)
                .ok()
                .flatten()
                .map_or(0, str::len);
            !has_generation_marker(&content).unwrap_or(false)
                && has_inline_markers(&content[start..])
        });
        if !reset && legacy && sidecar.bytes.is_some() {
            return Err(invalid(
                "inline dashboard and sidecar coexist; preserve both and explicitly reset after review",
            ));
        }
        if !reset && snapshot.bytes.is_none() && sidecar.bytes.is_some() {
            return Err(invalid(
                "orphan dashboard sidecar; dashboard absent; restore the dashboard or explicitly reset with backup",
            ));
        }
        let legacy = legacy && sidecar.bytes.is_none();
        Ok(Self {
            snapshot,
            sidecar,
            root,
            legacy,
        })
    }

    fn manifest(&self) -> io::Result<Manifest> {
        let bytes = self.sidecar.bytes.as_deref().ok_or_else(|| invalid("existing clean dashboard has no portable manifest; restore it or explicitly refresh --discard-dashboard-edits with backup; never adopt current checkboxes"))?;
        let manifest: Manifest = serde_json::from_slice(bytes)
            .map_err(|e| invalid(format!("invalid dashboard manifest: {e}")))?;
        if manifest.schema_version != "1"
            || manifest.kind != "dashboard-writeback"
            || manifest.notes_dir != self.root
            || manifest.dashboard_path != self.snapshot.path
        {
            return Err(invalid(
                "unsupported or mismatched dashboard manifest context; relocation requires a reviewed backed-up reset, never automatic rebinding",
            ));
        }
        let mut ids = BTreeSet::new();
        if manifest.rows.iter().any(|r| {
            !FOCUS_GROUPS.contains(&r.area.as_str())
                || !valid_baseline_identity(&r.baseline)
                || !ids.insert(&r.baseline.task_id)
        }) {
            return Err(invalid("invalid or duplicate manifest task identity/group"));
        }
        if manifest.layout_revision != digest(&body(&manifest.rows)) {
            return Err(invalid("dashboard manifest layout/baseline mismatch"));
        }
        if manifest.baseline_revision
            != revision(&serde_json::to_vec(&manifest.rows).map_err(|e| invalid(e.to_string()))?)
        {
            return Err(invalid("dashboard manifest baseline integrity mismatch"));
        }
        let groups: Vec<_> = manifest
            .rows
            .iter()
            .map(|r| FOCUS_GROUPS.iter().position(|a| *a == r.area).unwrap())
            .collect();
        if groups.windows(2).any(|w| w[0] > w[1]) {
            return Err(invalid("manifest grouping/order changed"));
        }
        Ok(manifest)
    }

    pub fn rows(&self, discard: bool) -> io::Result<Vec<(Baseline, bool)>> {
        if discard {
            return Ok(Vec::new());
        }
        if self.legacy {
            return dashboard_rows(&self.snapshot, false);
        }
        let Some(bytes) = &self.snapshot.bytes else {
            return Ok(Vec::new());
        };
        let manifest = self.manifest()?;
        let content = std::str::from_utf8(bytes).map_err(|_| invalid("dashboard is not UTF-8"))?;
        let prefix = extract_frontmatter_prefix(content)?;
        if generation_field(prefix)?.as_deref() != Some(manifest.generation()?.as_str()) {
            return Err(invalid(
                "missing/mismatched dashboard generation: the Markdown and portable manifest are not the same baseline; preserve checkbox edits and restore the matching manifest",
            ));
        }
        let content = &content[prefix.map_or(0, str::len)..];
        if digest(content) != manifest.layout_revision {
            return Err(invalid(
                "unsupported dashboard body edit: row membership/order/area/text/link changed; only checkboxes, blank lines, CRLF and frontmatter are editable",
            ));
        }
        let visible: Vec<_> = content.lines().filter(|l| l.starts_with("- [")).collect();
        if visible.len() != manifest.rows.len() {
            return Err(invalid("dashboard row count mismatch"));
        }
        let mut duplicates = BTreeMap::new();
        for row in &manifest.rows {
            *duplicates
                .entry((&row.area, &row.baseline.text, &row.baseline.source_id))
                .or_insert(0usize) += 1;
        }
        let mut result = Vec::new();
        for (line, row) in visible.iter().zip(&manifest.rows) {
            let done = line.starts_with("- [x] ") || line.starts_with("- [X] ");
            if done != row.baseline.done
                && duplicates[&(&row.area, &row.baseline.text, &row.baseline.source_id)] > 1
            {
                return Err(invalid(
                    "ambiguous duplicate dashboard rows have pending checkbox edits; review/restore these checkboxes, disambiguate source titles, then refresh; no positional/title guessing",
                ));
            }
            result.push((row.baseline.clone(), done));
        }
        Ok(result)
    }

    pub fn render(&self, todos: &[TaskIndexTodo]) -> io::Result<Bundle> {
        if self.legacy {
            return Ok(Bundle {
                markdown: render(todos, &self.snapshot)?,
                manifest: None,
            });
        }
        self.render_clean(todos)
    }

    fn render_clean(&self, todos: &[TaskIndexTodo]) -> io::Result<Bundle> {
        // The legacy renderer also validates task provenance and representability.
        let validated = render(todos, &self.snapshot)?;
        let legacy = Snapshot {
            path: self.snapshot.path.clone(),
            bytes: Some(validated),
        };
        let baselines = dashboard_rows(&legacy, false)?;
        let mut rows = Vec::new();
        for (baseline, _) in baselines {
            let area = todos
                .iter()
                .find(|t| t.id == baseline.task_id)
                .ok_or_else(|| invalid("projection task missing"))?
                .area
                .clone();
            rows.push(Row { area, baseline });
        }
        let content = std::str::from_utf8(self.snapshot.bytes.as_deref().unwrap_or_default())
            .map_err(|_| invalid("dashboard is not UTF-8"))?;
        let prefix =
            extract_frontmatter_prefix(content)?.unwrap_or_else(|| default_dashboard_frontmatter());
        let body = body(&rows);
        let baseline_revision =
            revision(&serde_json::to_vec(&rows).map_err(|e| invalid(e.to_string()))?);
        let manifest = Manifest {
            schema_version: "1".into(),
            kind: "dashboard-writeback".into(),
            notes_dir: self.root.clone(),
            dashboard_path: self.snapshot.path.clone(),
            layout_revision: digest(&body),
            baseline_revision,
            rows,
        };
        let prefix = with_generation(prefix, &manifest.generation()?)?;
        let markdown = format!(
            "{prefix}{}{body}",
            if prefix.ends_with('\n') { "" } else { "\n" }
        )
        .into_bytes();
        Ok(Bundle {
            markdown,
            manifest: Some(
                serde_json::to_vec_pretty(&manifest).map_err(|e| invalid(e.to_string()))?,
            ),
        })
    }

    pub fn recheck(&self) -> io::Result<()> {
        self.snapshot.recheck()?;
        self.sidecar.recheck()
    }

    pub fn publish(&self, sources: &[(&Snapshot, &[u8])], bundle: &Bundle) -> io::Result<()> {
        self.publish_with_guards(sources, bundle, &[])
    }

    fn publish_with_guards(
        &self,
        sources: &[(&Snapshot, &[u8])],
        bundle: &Bundle,
        guards: &[publication::ReadOnlyGuard],
    ) -> io::Result<()> {
        self.recheck()?;
        publication::publish_projection_with_guards(
            &self.root,
            &self.snapshot,
            sources,
            &bundle.markdown,
            bundle.manifest.as_deref().map(|b| (&self.sidecar, b)),
            None,
            guards,
        )
    }
}

fn body(rows: &[Row]) -> String {
    let mut out = "# Dashboard\n\n".to_string();
    for area in FOCUS_GROUPS {
        out.push_str(&format!("## {area}\n"));
        for row in rows.iter().filter(|r| r.area == *area) {
            out.push_str(&format!(
                "- [{}] {} [[{}]]\n",
                if row.baseline.done { "x" } else { " " },
                row.baseline.text,
                row.baseline.source_id
            ));
        }
        out.push('\n');
    }
    out
}

fn digest(body: &str) -> String {
    let normalized = body
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            if l.starts_with("- [x] ") || l.starts_with("- [X] ") {
                format!("- [ ] {}", &l[6..])
            } else {
                l.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    revision(normalized.as_bytes())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DashboardPlan {
    pub schema_version: String,
    pub kind: String,
    pub notes_dir: PathBuf,
    pub dashboard_path: PathBuf,
    pub dashboard_revision: String,
    pub manifest_revision: String,
    pub source_observations: BTreeMap<String, String>,
    pub markdown: String,
    pub manifest: String,
    #[serde(default)]
    pub external_v1_archives_reviewed: bool,
    #[serde(default)]
    /// All managed Markdown archives under the notes root, plus explicitly listed paths.
    /// The historical wire name is retained; these are read-only observations.
    pub external_archive_observations: BTreeMap<PathBuf, String>,
    #[serde(default)]
    pub external_v1_archive_policy: String,
}

impl DashboardPlan {
    /// The caller attests that all external V1 operations have been reviewed and
    /// completed. Listed paths are additionally checked; this is not discovery.
    pub fn plan_with_archive_review(
        root: impl AsRef<Path>,
        path: impl AsRef<Path>,
        archive_paths: &[PathBuf],
    ) -> io::Result<Self> {
        plan_dashboard_with_archives(root, path, archive_paths, true)
    }
}

fn state(snapshot: &Snapshot) -> String {
    snapshot
        .bytes
        .as_deref()
        .map(revision)
        .unwrap_or_else(|| "absent".into())
}

/// Pure read: only an intact baseline can be converted. Pending edits must sync first.
pub fn plan_dashboard(root: impl AsRef<Path>, path: impl AsRef<Path>) -> io::Result<DashboardPlan> {
    plan_dashboard_with_archives(root, path, &[], false)
}

/// Listed archives are read-only observations, never additional publication targets.
/// The review flag is an explicit caller attestation, not a claim of global discovery.
pub fn plan_dashboard_with_archives(
    root: impl AsRef<Path>,
    path: impl AsRef<Path>,
    archive_paths: &[PathBuf],
    external_v1_archives_reviewed: bool,
) -> io::Result<DashboardPlan> {
    let dashboard = Dashboard::load(root.as_ref(), path.as_ref())?;
    if pending(&dashboard.rows(false)?) {
        return Err(invalid(
            "pending dashboard checkbox edits; run todos sync first before format conversion",
        ));
    }
    // Do not strand receipt-based V1 recovery by converting its dashboard context.
    archive::archived_stable_ids(&dashboard.root)?;
    let mut external_archive_observations = BTreeMap::new();
    // Managed archives are not active task-source snapshots. Names-only discovery
    // cannot protect their receipt state across interrupted format conversion.
    for path in walk_markdown_files(&dashboard.root)? {
        let snapshot = Snapshot::read(&path)?;
        let content = std::str::from_utf8(
            snapshot
                .bytes
                .as_deref()
                .ok_or_else(|| invalid("archive observation disappeared during preview"))?,
        )
        .map_err(|_| invalid("archive observation is not UTF-8"))?;
        if archive::is_managed_archive_document(content) {
            archive::ensure_completed_ledger(&path)?;
            snapshot.recheck()?;
            external_archive_observations
                .insert(publication::canonical_destination(&path)?, state(&snapshot));
        }
    }
    for archive_path in archive_paths {
        let path = publication::canonical_destination(archive_path)?;
        let snapshot = Snapshot::read(&path)?;
        archive::ensure_completed_ledger(&path)?;
        snapshot.recheck()?;
        if external_archive_observations
            .get(&path)
            .is_some_and(|observed| *observed != state(&snapshot))
        {
            return Err(invalid("archive observation changed during preview"));
        }
        external_archive_observations.insert(path, state(&snapshot));
    }
    let (todos, _, sources) = scan_task_snapshots(&dashboard.root)?;
    reject_dashboard_source(&dashboard.root, &dashboard.snapshot, &sources)?;
    let bundle = dashboard.render_clean(&todos)?;
    Ok(DashboardPlan {
        schema_version: "1".into(),
        kind: "dashboard-format-plan".into(),
        notes_dir: dashboard.root.clone(),
        dashboard_path: dashboard.snapshot.path.clone(),
        dashboard_revision: state(&dashboard.snapshot),
        manifest_revision: state(&dashboard.sidecar),
        source_observations: sources
            .into_iter()
            .map(|(p, s)| (p, revision(s.as_bytes())))
            .collect(),
        markdown: String::from_utf8(bundle.markdown).map_err(|_| invalid("projection UTF-8"))?,
        manifest: String::from_utf8(bundle.manifest.unwrap())
            .map_err(|_| invalid("manifest UTF-8"))?,
        external_v1_archives_reviewed,
        external_archive_observations,
        external_v1_archive_policy: EXTERNAL_V1_POLICY.into(),
    })
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DashboardCommitResult {
    pub schema_version: String,
    pub backup_path: PathBuf,
}

pub fn commit_dashboard(
    root: impl AsRef<Path>,
    path: impl AsRef<Path>,
    plan: &DashboardPlan,
) -> io::Result<DashboardCommitResult> {
    let root = fs::canonicalize(root)?;
    let _lock = Lock::acquire(&root)?;
    let _dashboard_lock = publication::DashboardLock::acquire(path.as_ref())?;
    let archive_paths: Vec<_> = plan.external_archive_observations.keys().cloned().collect();
    if plan_dashboard_with_archives(
        &root,
        &path,
        &archive_paths,
        plan.external_v1_archives_reviewed,
    )? != *plan
    {
        return Err(invalid(
            "stale/altered dashboard format plan; preview again; pending edits must sync first",
        ));
    }
    let dashboard = Dashboard::load(&root, path.as_ref())?;
    if dashboard.legacy && !plan.external_v1_archives_reviewed {
        return Err(invalid(
            "V1 format conversion requires explicit externalV1ArchivesReviewed confirmation; complete all external V1 operations first and list known archive paths in the reviewed plan",
        ));
    }
    let backup_path = backup(&root, &dashboard.snapshot, &dashboard.sidecar)?;
    checkpoint("dashboard-conversion-backed-up");
    if plan_dashboard_with_archives(
        &root,
        &path,
        &archive_paths,
        plan.external_v1_archives_reviewed,
    )
    .map_err(|e| invalid(format!("{e}; backup directory: {}", backup_path.display())))?
        != *plan
    {
        return Err(invalid(format!(
            "dashboard conversion observations changed; backup directory: {}",
            backup_path.display()
        )));
    }
    let bundle = Bundle {
        markdown: plan.markdown.as_bytes().to_vec(),
        manifest: Some(plan.manifest.as_bytes().to_vec()),
    };
    let sources: Vec<_> = plan
        .source_observations
        .keys()
        .map(|rel| Snapshot::read(&root.join(rel)))
        .collect::<io::Result<_>>()?;
    for (rel, snapshot) in plan.source_observations.keys().zip(&sources) {
        if state(snapshot) != plan.source_observations[rel] {
            return Err(invalid(format!(
                "source changed after dashboard conversion review; backup directory: {}",
                backup_path.display()
            )));
        }
    }
    let source_targets: Vec<_> = sources
        .iter()
        .map(|s| (s, s.bytes.as_deref().unwrap_or_default()))
        .collect();
    let read_only_guards: Vec<_> = plan
        .external_archive_observations
        .iter()
        .map(|(path, before_revision)| publication::ReadOnlyGuard {
            path: path.clone(),
            before_revision: before_revision.clone(),
        })
        .collect();
    dashboard
        .publish_with_guards(&source_targets, &bundle, &read_only_guards)
        .map_err(|e| invalid(format!("{e}; backup directory: {}", backup_path.display())))?;
    Ok(DashboardCommitResult {
        schema_version: "1".into(),
        backup_path,
    })
}

pub(super) fn backup(root: &Path, dashboard: &Snapshot, sidecar: &Snapshot) -> io::Result<PathBuf> {
    let dir = tempfile::Builder::new()
        .prefix("dashboard-backup-")
        .tempdir_in(root.join(".mw"))?
        .keep();
    for (name, snapshot) in [("dashboard.bak", dashboard), ("manifest.bak", sidecar)] {
        if let Some(bytes) = &snapshot.bytes {
            let mut f = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(dir.join(name))?;
            f.write_all(bytes)?;
            f.sync_all()?;
        }
    }
    let states = serde_json::to_vec(
        &serde_json::json!({"dashboard": state(dashboard), "manifest": state(sidecar)}),
    )
    .map_err(|e| invalid(e.to_string()))?;
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dir.join("states.json"))?;
    f.write_all(&states)?;
    f.sync_all()?;
    fs::File::open(&dir)?.sync_all()?;
    fs::File::open(root.join(".mw"))?.sync_all()?;
    Ok(dir)
}

#[cfg(test)]
mod tests;
