use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;

pub const VERSION: u32 = 1;
pub const MAX_PLAN_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_INSPECTION_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_FILE_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_SOURCE_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveSkip {
    pub ticket_id: Option<String>,
    pub path: String,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveAllResult {
    pub version: u32,
    pub archived: Vec<TicketMove>,
    pub skipped: Vec<ArchiveSkip>,
    pub resumed_operations: usize,
    pub index_refresh_required: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveContext {
    pub notes_root: String,
    pub protected_paths: Vec<String>,
}

impl ArchiveContext {
    pub fn new(notes_root: &Path, dashboard_path: &Path) -> io::Result<Self> {
        let root = notes_root.canonicalize()?;
        if !root.is_dir() {
            return Err(invalid("notes root is not a directory"));
        }
        let dashboard = if dashboard_path.is_absolute() {
            dashboard_path.to_path_buf()
        } else {
            root.join(dashboard_path)
        };
        // A dashboard need not exist yet; resolve its existing ancestors as well.
        let dashboard = canonical_future_path(&dashboard)?;
        let protected_paths = match dashboard.strip_prefix(&root) {
            Ok(relative) => vec![
                relative
                    .to_str()
                    .ok_or_else(|| invalid("non-UTF8 dashboard"))?
                    .replace('\\', "/"),
            ],
            Err(_) => Vec::new(),
        };
        Ok(Self {
            notes_root: root
                .to_str()
                .ok_or_else(|| invalid("non-UTF8 notes root"))?
                .to_owned(),
            protected_paths,
        })
    }
}

fn canonical_future_path(path: &Path) -> io::Result<std::path::PathBuf> {
    if path.exists() {
        return path.canonicalize();
    }
    let parent = path
        .parent()
        .ok_or_else(|| invalid("invalid dashboard path"))?;
    let name = path
        .file_name()
        .ok_or_else(|| invalid("invalid dashboard name"))?;
    Ok(canonical_future_path(parent)?.join(name))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveRequest {
    pub ticket_ids: Vec<String>,
    pub archive_root: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileImage {
    pub content: String,
    pub mode: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct VaultSnapshot {
    pub notes: BTreeMap<String, FileImage>,
    pub directories: BTreeSet<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NoteStamp {
    pub path: String,
    pub digest: String,
    pub mode: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TicketMove {
    pub ticket_id: String,
    pub completed_at: String,
    pub source: String,
    pub destination: String,
    pub project_hub: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileChange {
    pub path: String,
    pub before: Option<FileImage>,
    pub after: Option<FileImage>,
    pub reasons: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchivePlan {
    pub version: u32,
    pub operation_id: String,
    pub context: ArchiveContext,
    pub request: ArchiveRequest,
    pub inventory: Vec<NoteStamp>,
    pub inventory_directories: Vec<String>,
    pub moves: Vec<TicketMove>,
    pub directories: Vec<String>,
    pub changes: Vec<FileChange>,
    pub plan_digest: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveJournal {
    pub version: u32,
    pub operation_id: String,
    pub phase: String,
    pub published: Vec<String>,
    pub pruned: Vec<String>,
    pub pruning: Option<String>,
    pub completed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveFileState {
    pub path: String,
    pub state: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveInspection {
    pub version: u32,
    pub operation_id: String,
    pub plan: ArchivePlan,
    pub journal: ArchiveJournal,
    pub states: Vec<ArchiveFileState>,
    pub conflicts: Vec<String>,
    pub recovery_allowed: bool,
    pub completed: bool,
    pub inspection_digest: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveResult {
    pub version: u32,
    pub operation_id: String,
    pub completed: bool,
    pub index_refresh_required: bool,
    pub inspection: ArchiveInspection,
}

pub(crate) fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

pub(crate) fn digest(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}

pub(crate) fn valid_operation(value: &str) -> bool {
    value.len() == 32
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(crate) fn relative_path(value: &str) -> io::Result<&Path> {
    if value.is_empty()
        || value.contains(['\\', ':'])
        || value.chars().any(char::is_control)
        || value
            .split('/')
            .any(|s| s.is_empty() || s == "." || s == ".." || s == ".git" || s == ".mw")
    {
        return Err(invalid("unsafe root-relative archive path"));
    }
    let path = Path::new(value);
    if !path
        .components()
        .all(|c| matches!(c, std::path::Component::Normal(_)))
    {
        return Err(invalid("unsafe archive path components"));
    }
    Ok(path)
}
