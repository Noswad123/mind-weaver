//! Pure archive derivation. All filesystem authority belongs to storage.
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Result,
    path::Path,
};

use sha2::{Digest, Sha256};

use super::{
    ArchiveContext, ArchivePlan, ArchiveRequest, FileChange, FileImage, NoteStamp, TicketMove,
    VaultSnapshot,
};
use super::{
    links,
    metadata::{self, invalid},
    navigation,
};

fn digest(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}

pub(super) fn safe_path(path: &str) -> Result<()> {
    if path.is_empty()
        || path.contains(['\\', ':'])
        || path.chars().any(char::is_control)
        || path.split('/').any(|part| {
            part.is_empty()
                || matches!(part, "." | "..")
                || part.eq_ignore_ascii_case(".git")
                || part.eq_ignore_ascii_case(".mw")
        })
    {
        return Err(invalid(format!("unsafe root-relative path: {path}")));
    }
    Ok(())
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

fn join(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_owned()
    } else {
        format!("{parent}/{name}")
    }
}

fn unique_id(
    path: &str,
    metadata: &BTreeMap<String, metadata::Metadata>,
    ids: &BTreeMap<String, Vec<String>>,
) -> Result<String> {
    let id = metadata
        .get(path)
        .and_then(|meta| meta.id.as_ref())
        .ok_or_else(|| invalid(format!("hub requires explicit valid ID: {path}")))?;
    let matches = ids
        .iter()
        .filter(|(key, _)| key.to_lowercase() == id.to_lowercase())
        .map(|(_, paths)| paths.len())
        .sum::<usize>();
    if matches != 1 {
        return Err(invalid(format!("ambiguous or duplicate hub ID: {id}")));
    }
    Ok(id.clone())
}

fn check_headroom(source_count: usize, source_bytes: usize, changes: &[FileChange]) -> Result<()> {
    let mut peak_count = source_count;
    let mut peak_bytes = source_bytes;
    let mut removed_count = 0usize;
    let mut removed_bytes = 0usize;
    let mut post_bytes = 0usize;
    for change in changes {
        let before_bytes = change
            .before
            .as_ref()
            .map_or(0, |image| image.content.len());
        if let Some(after) = &change.after {
            if change.before.is_none() {
                peak_count = peak_count
                    .checked_add(1)
                    .ok_or_else(|| invalid("Markdown count overflow"))?;
            }
            peak_bytes = peak_bytes
                .checked_add(after.content.len().saturating_sub(before_bytes))
                .ok_or_else(|| invalid("transient source size overflow"))?;
            post_bytes = post_bytes
                .checked_add(after.content.len())
                .ok_or_else(|| invalid("postimage size overflow"))?;
        } else {
            removed_count = removed_count
                .checked_add(1)
                .ok_or_else(|| invalid("removed count overflow"))?;
        }
        removed_bytes = removed_bytes
            .checked_add(before_bytes)
            .ok_or_else(|| invalid("preimage size overflow"))?;
    }
    // Keep every original until prune-last, and don't rely on shrinkage or write order.
    let final_count = peak_count
        .checked_sub(removed_count)
        .ok_or_else(|| invalid("invalid removed count"))?;
    let final_bytes = source_bytes
        .checked_sub(removed_bytes)
        .and_then(|bytes| bytes.checked_add(post_bytes))
        .ok_or_else(|| invalid("final source size overflow"))?;
    if peak_count > 10_000 || final_count > 10_000 {
        return Err(invalid(
            "copy-first/final Markdown count exceeds 10000; archive requires scan headroom",
        ));
    }
    if peak_bytes > 64 * 1024 * 1024 || final_bytes > 64 * 1024 * 1024 {
        return Err(invalid(
            "copy-first/final source text exceeds 64 MiB; archive requires scan headroom",
        ));
    }
    Ok(())
}

pub fn build(
    context: &ArchiveContext,
    request: &ArchiveRequest,
    operation_id: &str,
    snapshot: &VaultSnapshot,
) -> Result<ArchivePlan> {
    if operation_id.len() != 32
        || !operation_id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(invalid(
            "operation ID must be 32 lowercase hexadecimal characters",
        ));
    }
    safe_path(&request.archive_root)?;
    if request.ticket_ids.is_empty() || request.ticket_ids.len() > 32 {
        return Err(invalid("select between 1 and 32 ticket IDs"));
    }
    let selected: BTreeSet<_> = request.ticket_ids.iter().collect();
    if selected.len() != request.ticket_ids.len() {
        return Err(invalid("duplicate selected ticket ID"));
    }
    if snapshot.notes.len() > 10_000 {
        return Err(invalid("snapshot exceeds 10000 Markdown files"));
    }
    let mut source_bytes = 0usize;
    let mut metadata = BTreeMap::new();
    let mut ids: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut folded_paths = BTreeSet::new();
    let mut inventory = Vec::new();
    let root_base = Path::new(&context.notes_root)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    for directory in &snapshot.directories {
        if !directory.is_empty() {
            safe_path(directory)?;
        }
        if !folded_paths.insert(directory.to_lowercase()) {
            return Err(invalid("case-ambiguous directory paths"));
        }
    }
    for (path, image) in &snapshot.notes {
        safe_path(path)?;
        if !path.to_ascii_lowercase().ends_with(".md") {
            return Err(invalid("snapshot notes must be Markdown paths"));
        }
        if !folded_paths.insert(path.to_lowercase()) {
            return Err(invalid("case-ambiguous note paths"));
        }
        if image.content.len() > 8 * 1024 * 1024 {
            return Err(invalid(format!("file exceeds 8 MiB: {path}")));
        }
        source_bytes = source_bytes
            .checked_add(image.content.len())
            .ok_or_else(|| invalid("source size overflow"))?;
        if source_bytes > 64 * 1024 * 1024 {
            return Err(invalid("snapshot exceeds 64 MiB source text"));
        }
        inventory.push(NoteStamp {
            path: path.clone(),
            digest: digest(image.content.as_bytes()),
            mode: image.mode,
        });
        if crate::todos::is_managed_archive_document(&image.content) {
            if let Some(id) = metadata::registry_id(path, &image.content, root_base, None)
                .map_err(|e| invalid(format!("{path}: {e}")))?
            {
                ids.entry(id).or_default().push(path.clone());
            }
            continue;
        }
        let meta = metadata::parse(&image.content, !crate::registry::is_readme_path(path))
            .map_err(|e| invalid(format!("{path}: {e}")))?;
        if let Some(id) = metadata::registry_id(path, &image.content, root_base, Some(&meta))
            .map_err(|e| invalid(format!("{path}: {e}")))?
        {
            ids.entry(id).or_default().push(path.clone());
        }
        metadata.insert(path.clone(), meta);
    }
    let mut moves = Vec::new();
    let mut destinations = BTreeSet::new();
    for id in selected {
        let paths = ids
            .get(id)
            .ok_or_else(|| invalid(format!("selected explicit ticket ID not found: {id}")))?;
        let count = ids
            .iter()
            .filter(|(key, _)| key.to_lowercase() == id.to_lowercase())
            .map(|(_, paths)| paths.len())
            .sum::<usize>();
        if paths.len() != 1 || count != 1 {
            return Err(invalid(format!(
                "duplicate or ambiguous selected ticket ID: {id}"
            )));
        }
        let source = &paths[0];
        let meta = metadata
            .get(source)
            .filter(|meta| meta.id.as_ref() == Some(id))
            .ok_or_else(|| {
                invalid(format!(
                    "selected ticket requires explicit valid metadata ID: {source}"
                ))
            })?;
        if !meta.domains.iter().any(|domain| domain == "ticket")
            || !metadata::terminal_status(meta.status.as_deref())
        {
            return Err(invalid(format!(
                "selected note must have ticket domain and terminal status: {source}"
            )));
        }
        if meta.operational {
            return Err(invalid(format!(
                "mixed ticket/task note cannot be archived: {source}"
            )));
        }
        if meta.invalid_completed_at {
            return Err(invalid(
                "completed_at must be an explicit YYYY-MM-DD string",
            ));
        }
        let date = metadata::archive_date(meta.completed_at.as_deref())?;
        let basename = source
            .rsplit('/')
            .next()
            .ok_or_else(|| invalid("missing source basename"))?;
        if basename.eq_ignore_ascii_case("hub.md")
            || basename.eq_ignore_ascii_case("readme.md")
            || basename.eq_ignore_ascii_case("readme.markdown")
        {
            return Err(invalid("structural hub/README cannot be archived"));
        }
        if metadata::already_archived(source) {
            return Err(invalid(format!(
                "source is already in a completed-tickets collection: {source}"
            )));
        }
        let destination = format!(
            "{}/y{}/completed-tickets/{basename}",
            request.archive_root,
            &date[..4]
        );
        if !destinations.insert(destination.to_lowercase()) {
            return Err(invalid(format!(
                "selected archive destination collision: {destination}"
            )));
        }
        if folded_paths.contains(&destination.to_lowercase()) {
            return Err(invalid(format!(
                "archive destination already exists: {destination}"
            )));
        }
        let mut ancestor = parent(source);
        let project_hub = loop {
            let candidate = join(ancestor, "hub.md");
            if snapshot.notes.contains_key(&candidate) {
                unique_id(&candidate, &metadata, &ids)?;
                break candidate;
            }
            if ancestor.is_empty() {
                return Err(invalid(format!("no existing ancestor hub.md for {source}")));
            }
            ancestor = parent(ancestor);
        };
        moves.push(TicketMove {
            ticket_id: id.clone(),
            completed_at: date.to_owned(),
            source: source.clone(),
            destination,
            project_hub,
        });
    }
    moves.sort_by(|a, b| a.source.cmp(&b.source));
    let move_map: BTreeMap<_, _> = moves
        .iter()
        .map(|m| (m.source.clone(), m.destination.clone()))
        .collect();
    let mut outputs = BTreeMap::new();
    let mut reasons: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut directories = BTreeSet::new();
    let mut prefix = String::new();
    for part in request.archive_root.split('/') {
        prefix = join(&prefix, part);
        if !snapshot.directories.contains(&prefix) {
            if folded_paths.contains(&prefix.to_lowercase()) {
                return Err(invalid(
                    "archive root prefix is a file or case-ambiguous path",
                ));
            }
            directories.insert(prefix.clone());
        }
    }
    let mut additions: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut generated_ids = BTreeSet::new();
    let mut new_hub_ids = BTreeMap::new();
    for movement in &moves {
        let year = &movement.completed_at[..4];
        let year_dir = format!("{}/y{year}", request.archive_root);
        let collection_dir = format!("{year_dir}/completed-tickets");
        let year_hub = format!("{year_dir}/hub.md");
        let collection_hub = format!("{collection_dir}/hub.md");
        for directory in [&year_dir, &collection_dir] {
            if snapshot.notes.contains_key(directory) {
                return Err(invalid("file occupies required archive directory"));
            }
            if !snapshot.directories.contains(directory) {
                if folded_paths.contains(&directory.to_lowercase()) {
                    return Err(invalid("case collision at archive directory"));
                }
                directories.insert(directory.clone());
            }
        }
        for (hub, id, title) in [
            (&year_hub, format!("Y{year}"), format!("Year {year}")),
            (
                &collection_hub,
                format!("completed-tickets-{year}"),
                format!("Completed Tickets {year}"),
            ),
        ] {
            if snapshot.notes.contains_key(hub) {
                unique_id(hub, &metadata, &ids)?;
            } else if !outputs.contains_key(hub) {
                if folded_paths.contains(&hub.to_lowercase()) {
                    return Err(invalid("case or directory collision at archive hub"));
                }
                if ids
                    .keys()
                    .any(|existing| existing.to_lowercase() == id.to_lowercase())
                    || !generated_ids.insert(id.clone())
                {
                    return Err(invalid(format!("new hub ID conflicts with snapshot: {id}")));
                }
                outputs.insert(
                    hub.clone(),
                    FileImage {
                        content: format!("---\nid: {id}\n---\n\n# {title}\n"),
                        mode: 0o600,
                    },
                );
                new_hub_ids.insert(id, vec![hub.clone()]);
                reasons
                    .entry(hub.clone())
                    .or_default()
                    .insert("create archive navigation hub".to_owned());
            }
        }
        let project_id = unique_id(&movement.project_hub, &metadata, &ids)?;
        for (from, to, label) in [
            (&movement.project_hub, &year_hub, format!("Year {year}")),
            (
                &year_hub,
                &movement.project_hub,
                format!("Project {project_id}"),
            ),
            (
                &year_hub,
                &collection_hub,
                format!("Completed Tickets {year}"),
            ),
            (&collection_hub, &year_hub, format!("Year {year}")),
            (
                &collection_hub,
                &movement.destination,
                format!("Ticket {}", movement.ticket_id),
            ),
            (
                &movement.destination,
                &collection_hub,
                format!("Completed Tickets {year}"),
            ),
            (
                &movement.destination,
                &movement.project_hub,
                format!("Project {project_id}"),
            ),
        ] {
            additions
                .entry(from.clone())
                .or_default()
                .insert(navigation::link(from, to, &label));
        }
    }
    let peak_count = snapshot
        .notes
        .len()
        .checked_add(moves.len())
        .and_then(|count| count.checked_add(outputs.len()))
        .ok_or_else(|| invalid("transient Markdown count overflow"))?;
    if peak_count > 10_000 {
        return Err(invalid(
            "copy-first Markdown count exceeds 10000; archive requires scan headroom",
        ));
    }
    let before_namespace = links::Namespace {
        note_ids: ids,
        note_paths: snapshot.notes.keys().cloned().collect(),
    };
    let mut after_namespace = links::Namespace {
        note_ids: before_namespace
            .note_ids
            .iter()
            .map(|(id, paths)| {
                (
                    id.clone(),
                    paths
                        .iter()
                        .map(|path| move_map.get(path).unwrap_or(path).clone())
                        .collect(),
                )
            })
            .collect(),
        note_paths: before_namespace
            .note_paths
            .iter()
            .map(|path| move_map.get(path).unwrap_or(path).clone())
            .collect(),
    };
    after_namespace.note_paths.extend(outputs.keys().cloned());
    after_namespace.note_ids.extend(new_hub_ids);
    // Both namespaces are complete before editing even an unchanged note: new hubs
    // can shadow bare IDs without either the reference or its old target moving.
    for (path, image) in &snapshot.notes {
        if crate::todos::is_managed_archive_document(&image.content) {
            continue;
        }
        let after_path = move_map.get(path).unwrap_or(path);
        let rewritten = links::rewrite(
            &image.content,
            path,
            after_path,
            &move_map,
            &before_namespace,
            &after_namespace,
        )
        .map_err(|e| invalid(format!("{path}: {e}")))?;
        if rewritten != image.content {
            reasons
                .entry(after_path.clone())
                .or_default()
                .insert("repair archive links".to_owned());
        }
        if after_path != path {
            reasons
                .entry(after_path.clone())
                .or_default()
                .insert("archive completed ticket (preserve metadata)".to_owned());
        }
        outputs.insert(
            after_path.clone(),
            FileImage {
                content: rewritten,
                mode: image.mode,
            },
        );
    }
    for (path, entries) in additions {
        let image = outputs
            .get_mut(&path)
            .ok_or_else(|| invalid(format!("opaque or missing navigation participant: {path}")))?;
        let updated = navigation::update(&image.content, &entries)
            .map_err(|e| invalid(format!("{path}: {e}")))?;
        if updated != image.content {
            image.content = updated;
            reasons
                .entry(path)
                .or_default()
                .insert("add reciprocal managed archive navigation".to_owned());
        }
    }
    let mut changes = Vec::new();
    for (path, after) in outputs {
        let before = snapshot.notes.get(&path);
        if before == Some(&after) {
            continue;
        }
        if context
            .protected_paths
            .iter()
            .any(|protected| path == *protected || path.starts_with(&format!("{protected}/")))
            || metadata.get(&path).is_some_and(|meta| meta.operational)
        {
            return Err(invalid(format!(
                "archive would write protected dashboard/task note: {path}"
            )));
        }
        if after.content.len() > 8 * 1024 * 1024 {
            return Err(invalid("archive output exceeds 8 MiB"));
        }
        if after.mode & !0o777 != 0 || before.is_some_and(|image| image.mode & !0o777 != 0) {
            return Err(invalid(
                "special permission bits unsupported on archive participants",
            ));
        }
        changes.push(FileChange {
            path: path.clone(),
            before: before.cloned(),
            after: Some(after),
            reasons: reasons
                .remove(&path)
                .unwrap_or_default()
                .into_iter()
                .collect(),
        });
    }
    for movement in &moves {
        if context.protected_paths.iter().any(|protected| {
            movement.source == *protected || movement.source.starts_with(&format!("{protected}/"))
        }) {
            return Err(invalid("selected source is protected"));
        }
        changes.push(FileChange {
            path: movement.source.clone(),
            before: snapshot.notes.get(&movement.source).cloned(),
            after: None,
            reasons: vec![
                "remove original ticket after verified destination publication".to_owned(),
            ],
        });
    }
    if changes.len() > 256 {
        return Err(invalid("archive exceeds 256 changed paths"));
    }
    check_headroom(snapshot.notes.len(), source_bytes, &changes)?;
    let destinations: BTreeSet<_> = moves.iter().map(|m| m.destination.as_str()).collect();
    changes.sort_by(|a, b| {
        let rank = |change: &FileChange| {
            if destinations.contains(change.path.as_str()) {
                0
            } else if change.after.is_some() {
                1
            } else {
                2
            }
        };
        rank(a).cmp(&rank(b)).then_with(|| a.path.cmp(&b.path))
    });
    let mut plan = ArchivePlan {
        version: 1,
        operation_id: operation_id.to_owned(),
        context: context.clone(),
        request: request.clone(),
        inventory,
        inventory_directories: snapshot.directories.iter().cloned().collect(),
        moves,
        directories: directories.into_iter().collect(),
        changes,
        plan_digest: String::new(),
    };
    let encoded = serde_json::to_vec(&plan).map_err(|e| invalid(e.to_string()))?;
    plan.plan_digest = digest(&encoded);
    if serde_json::to_vec(&plan)
        .map_err(|e| invalid(e.to_string()))?
        .len()
        > 16 * 1024 * 1024
    {
        return Err(invalid("serialized archive plan exceeds 16 MiB"));
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;

    const OPERATION: &str = "0123456789abcdef0123456789abcdef";

    fn fixture() -> (ArchiveContext, ArchiveRequest, VaultSnapshot) {
        let context = ArchiveContext {
            notes_root: "/unused/vault".to_owned(),
            protected_paths: vec!["dashboard.md".to_owned()],
        };
        let request = ArchiveRequest {
            ticket_ids: vec!["ARC-1".to_owned()],
            archive_root: "archive".to_owned(),
        };
        let notes = BTreeMap::from([
            (
                "project/hub.md".to_owned(),
                image("---\nid: Project\n---\n# Authored project\n\n[Ticket](ticket.md)\n"),
            ),
            (
                "project/ticket.md".to_owned(),
                image(
                    "---\nid: ARC-1\ndomains: [ticket]\nstatus: done\ncompleted_at: 2026-02-28\napps: [mind-weaver]\nparent: Epic\ndepends_on: [ARC-0]\n---\n# Ticket\n\n[Evidence](evidence/log.txt)\n[Project](hub.md)\n",
                ),
            ),
        ]);
        let snapshot = VaultSnapshot {
            notes,
            directories: BTreeSet::from([
                "project".to_owned(),
                "project/evidence".to_owned(),
                "archive".to_owned(),
            ]),
        };
        (context, request, snapshot)
    }

    fn image(content: &str) -> FileImage {
        FileImage {
            content: content.to_owned(),
            mode: 0o640,
        }
    }

    fn post<'a>(plan: &'a ArchivePlan, path: &str) -> &'a str {
        &plan
            .changes
            .iter()
            .find(|change| change.path == path)
            .unwrap()
            .after
            .as_ref()
            .unwrap()
            .content
    }

    #[test]
    fn preserves_metadata_rebases_evidence_and_connects_navigation() {
        let (context, request, snapshot) = fixture();
        let plan = build(&context, &request, OPERATION, &snapshot).unwrap();
        let archived = post(&plan, "archive/y2026/completed-tickets/ticket.md");
        let original = &snapshot.notes["project/ticket.md"].content;
        assert_eq!(
            archived.split("# Ticket").next(),
            original.split("# Ticket").next()
        );
        assert!(archived.contains("../../../project/evidence/log.txt"));
        assert!(archived.contains("../../../project/hub.md"));
        assert!(archived.contains("[Completed Tickets 2026](hub.md)"));
        assert!(
            post(&plan, "project/hub.md").contains("../archive/y2026/completed-tickets/ticket.md")
        );
        assert!(post(&plan, "project/hub.md").contains("[Year 2026](../archive/y2026/hub.md)"));
        assert!(
            post(&plan, "archive/y2026/hub.md").contains("[Project Project](../../project/hub.md)")
        );
        assert!(
            post(&plan, "archive/y2026/hub.md")
                .contains("[Completed Tickets 2026](completed-tickets/hub.md)")
        );
        assert!(
            post(&plan, "archive/y2026/completed-tickets/hub.md")
                .contains("[Year 2026](../hub.md)")
        );
        assert!(
            post(&plan, "archive/y2026/completed-tickets/hub.md")
                .contains("[Ticket ARC-1](ticket.md)")
        );
        assert_eq!(plan.inventory.len(), snapshot.notes.len());
        assert_eq!(plan.moves[0].project_hub, "project/hub.md");
        assert!(
            !plan
                .changes
                .iter()
                .any(|change| change.path.contains("evidence"))
        );
    }

    #[test]
    fn deterministic_digest_and_existing_hub_identity() {
        let (context, request, mut snapshot) = fixture();
        snapshot.directories.insert("archive/y2026".to_owned());
        snapshot.notes.insert(
            "archive/y2026/hub.md".to_owned(),
            image("---\r\nid: ExistingYear\r\n---\r\n# Authored year"),
        );
        let plan = build(&context, &request, OPERATION, &snapshot).unwrap();
        assert_eq!(
            plan,
            build(&context, &request, OPERATION, &snapshot).unwrap()
        );
        assert!(
            post(&plan, "archive/y2026/hub.md")
                .starts_with("---\r\nid: ExistingYear\r\n---\r\n# Authored year")
        );
        let mut cleared = plan.clone();
        cleared.plan_digest.clear();
        assert_eq!(
            plan.plan_digest,
            digest(&serde_json::to_vec(&cleared).unwrap())
        );
    }

    #[test]
    fn simultaneous_multiyear_mutual_links() {
        let (context, mut request, mut snapshot) = fixture();
        request.ticket_ids.push("ARC-2".to_owned());
        snapshot
            .notes
            .get_mut("project/ticket.md")
            .unwrap()
            .content
            .push_str("\n[Other](other.md)\n");
        snapshot.notes.insert("project/other.md".to_owned(), image("---\nid: ARC-2\ndomains: [ticket]\nstatus: done\ncompleted_at: 2025-12-31\n---\n[First](ticket.md)\n"));
        let plan = build(&context, &request, OPERATION, &snapshot).unwrap();
        assert!(
            post(&plan, "archive/y2026/completed-tickets/ticket.md")
                .contains("../../y2025/completed-tickets/other.md")
        );
        assert!(
            post(&plan, "archive/y2025/completed-tickets/other.md")
                .contains("../../y2026/completed-tickets/ticket.md")
        );
        let project = post(&plan, "project/hub.md");
        assert_eq!(project.matches("- [Year 2026]").count(), 1);
        assert_eq!(project.matches("- [Year 2025]").count(), 1);
    }

    #[test]
    fn eligibility_has_no_identity_or_date_fallback() {
        let (context, request, snapshot) = fixture();
        for (before, after) in [
            ("id: ARC-1\n", ""),
            ("id: ARC-1\n", "id: ARC-1\nid: ARC-1\n"),
            ("completed_at: 2026-02-28\n", ""),
            ("completed_at: 2026-02-28", "completed_at: 2026-02-29"),
            ("completed_at: 2026-02-28", "completed_at: 20260228"),
            ("status: done", "status: cancelled"),
            ("domains: [ticket]", "domains: [ticket, task]"),
        ] {
            let mut changed = snapshot.clone();
            let content = &mut changed.notes.get_mut("project/ticket.md").unwrap().content;
            *content = content.replace(before, after);
            assert!(
                build(&context, &request, OPERATION, &changed).is_err(),
                "{before} => {after}"
            );
        }
    }

    #[test]
    fn refuses_missing_hub_duplicate_ids_and_collisions() {
        let (context, request, snapshot) = fixture();
        let mut no_hub = snapshot.clone();
        no_hub.notes.remove("project/hub.md");
        assert!(build(&context, &request, OPERATION, &no_hub).is_err());
        for extra in [
            ("other.md", "---\nid: ARC-1\n---\n"),
            ("other.md", "---\nid: Project\n---\n"),
            ("other.md", "---\nid: Y2026\n---\n"),
            ("other.md", "---\nid: completed-tickets-2026\n---\n"),
            (
                "archive/y2026/completed-tickets/ticket.md",
                "Already exists",
            ),
        ] {
            let mut changed = snapshot.clone();
            changed.notes.insert(extra.0.to_owned(), image(extra.1));
            assert!(
                build(&context, &request, OPERATION, &changed).is_err(),
                "{}",
                extra.0
            );
        }
    }

    #[test]
    fn protected_and_operational_inbound_writes_refused() {
        let (context, request, snapshot) = fixture();
        for (path, content) in [
            ("dashboard.md", "[Ticket](project/ticket.md)\n"),
            (
                "tasks.md",
                "---\nid: Tasks\ndomains: [task]\n---\n[Ticket](project/ticket.md)\n",
            ),
            (
                "tasks.md",
                "---\nid: Tasks\ndomains: [task-index]\n---\n[Ticket](project/ticket.md)\n",
            ),
        ] {
            let mut changed = snapshot.clone();
            changed.notes.insert(path.to_owned(), image(content));
            assert!(build(&context, &request, OPERATION, &changed).is_err());
        }
    }

    #[test]
    fn managed_ledger_remains_opaque_even_with_invalid_yaml_and_inbound_links() {
        let (context, request, mut snapshot) = fixture();
        snapshot.notes.insert("ledger.md".to_owned(), image("---\nid: mw-archive-0123456789abcdef0123456789abcdef\nbroken: [\n---\n[Ticket](project/ticket.md)\n"));
        let plan = build(&context, &request, OPERATION, &snapshot).unwrap();
        assert!(plan.inventory.iter().any(|stamp| stamp.path == "ledger.md"));
        assert!(!plan.changes.iter().any(|change| change.path == "ledger.md"));
    }

    #[test]
    fn consecutive_operations_preserve_navigation_and_authored_context() {
        let (context, request, mut snapshot) = fixture();
        snapshot.notes.insert("project/other.md".to_owned(), image("---\nid: ARC-2\ndomains: [ticket]\nstatus: done\ncompleted_at: 2026-03-01\n---\n# Second\n"));
        let first = build(&context, &request, OPERATION, &snapshot).unwrap();
        for change in &first.changes {
            match &change.after {
                Some(image) => {
                    snapshot.notes.insert(change.path.clone(), image.clone());
                }
                None => {
                    snapshot.notes.remove(&change.path);
                }
            }
        }
        snapshot.directories.extend(first.directories);
        let next = ArchiveRequest {
            ticket_ids: vec!["ARC-2".to_owned()],
            archive_root: "archive".to_owned(),
        };
        let second = build(&context, &next, OPERATION, &snapshot).unwrap();
        let collection = post(&second, "archive/y2026/completed-tickets/hub.md");
        assert_eq!(collection.matches("[Ticket ARC-1]").count(), 1);
        assert_eq!(collection.matches("[Ticket ARC-2]").count(), 1);
        assert!(
            !second
                .changes
                .iter()
                .any(|change| change.path == "project/hub.md")
        );
    }

    #[test]
    fn readme_inbound_is_repaired_and_root_hub_fallback_works() {
        let (context, request, mut snapshot) = fixture();
        snapshot.notes.remove("project/hub.md");
        snapshot
            .notes
            .insert("hub.md".to_owned(), image("---\nid: Root\n---\n"));
        snapshot.notes.insert(
            "README.md".to_owned(),
            image("[Ticket](project/ticket.md)\n"),
        );
        let plan = build(&context, &request, OPERATION, &snapshot).unwrap();
        assert_eq!(plan.moves[0].project_hub, "hub.md");
        assert!(post(&plan, "README.md").contains("archive/y2026/completed-tickets/ticket.md"));
    }

    #[test]
    fn unsafe_root_and_selected_destination_collision_refused() {
        let (context, mut request, mut snapshot) = fixture();
        for root in ["", ".", "../archive", "/archive", ".mw", ".git/a"] {
            request.archive_root = root.to_owned();
            assert!(build(&context, &request, OPERATION, &snapshot).is_err());
        }
        request.archive_root = "missing/nested".to_owned();
        let created = build(&context, &request, OPERATION, &snapshot).unwrap();
        assert!(created.directories.contains(&"missing".to_owned()));
        assert!(created.directories.contains(&"missing/nested".to_owned()));
        request.archive_root = "archive".to_owned();
        request.ticket_ids.push("ARC-2".to_owned());
        snapshot.notes.insert(
            "project/nested/ticket.md".to_owned(),
            image(
                "---\nid: ARC-2\ndomains: [ticket]\nstatus: done\ncompleted_at: 2026-01-01\n---\n",
            ),
        );
        assert!(build(&context, &request, OPERATION, &snapshot).is_err());
    }

    #[test]
    fn created_collection_hub_cannot_shadow_moved_ticket_uid_reference() {
        let (context, request, mut snapshot) = fixture();
        snapshot.notes.get_mut("project/hub.md").unwrap().content =
            "---\nid: hub\n---\n# Project\n".to_owned();
        snapshot
            .notes
            .get_mut("project/ticket.md")
            .unwrap()
            .content
            .push_str("\n[[hub]]\n");
        let error = build(&context, &request, OPERATION, &snapshot).unwrap_err();
        assert!(error.to_string().contains("project/ticket.md"), "{error}");
    }

    #[test]
    fn created_collection_hub_cannot_shadow_uid_in_unchanged_year_hub() {
        let (context, request, mut snapshot) = fixture();
        snapshot.directories.insert("archive/y2026".to_owned());
        snapshot.notes.insert(
            "archive/y2026/hub.md".to_owned(),
            image("---\nid: ExistingYear\n---\n[[completed-tickets]]\n"),
        );
        snapshot.notes.insert(
            "elsewhere.md".to_owned(),
            image("---\nid: completed-tickets\n---\n# Authored\n"),
        );
        let error = build(&context, &request, OPERATION, &snapshot).unwrap_err();
        assert!(
            error.to_string().contains("archive/y2026/hub.md"),
            "{error}"
        );
    }

    #[test]
    fn exact_scan_file_limit_requires_copy_first_headroom() {
        let (context, request, mut snapshot) = fixture();
        for index in snapshot.notes.len()..10_000 {
            snapshot
                .notes
                .insert(format!("filler-{index}.md"), image(""));
        }
        assert_eq!(snapshot.notes.len(), 10_000);
        let error = build(&context, &request, OPERATION, &snapshot).unwrap_err();
        assert!(
            error.to_string().contains("copy-first Markdown count"),
            "{error}"
        );
    }

    #[test]
    fn sixty_mib_snapshot_cannot_copy_six_mib_ticket_before_pruning() {
        const MIB: usize = 1024 * 1024;
        let (context, request, mut snapshot) = fixture();
        let ticket = &mut snapshot.notes.get_mut("project/ticket.md").unwrap().content;
        ticket.push_str(&"x".repeat(6 * MIB - ticket.len()));
        let mut remaining = 60 * MIB
            - snapshot
                .notes
                .values()
                .map(|image| image.content.len())
                .sum::<usize>();
        let mut index = 0;
        while remaining > 0 {
            let size = remaining.min(8 * MIB);
            let mut content = format!("---\nid: mw-archive-{index:032x}\n---\n");
            content.push_str(&"x".repeat(size - content.len()));
            snapshot.notes.insert(
                format!("ledger-{index}.md"),
                FileImage {
                    content,
                    mode: 0o640,
                },
            );
            remaining -= size;
            index += 1;
        }
        assert_eq!(
            snapshot
                .notes
                .values()
                .map(|image| image.content.len())
                .sum::<usize>(),
            60 * MIB
        );
        let error = build(&context, &request, OPERATION, &snapshot).unwrap_err();
        assert!(
            error.to_string().contains("copy-first/final source text"),
            "{error}"
        );
    }

    #[test]
    fn headroom_counts_utf8_growth_and_never_relies_on_shrinking_other_notes() {
        let changes = vec![
            FileChange {
                path: "growing.md".to_owned(),
                before: Some(image("a")),
                after: Some(image("\u{e9}")),
                reasons: vec![],
            },
            FileChange {
                path: "shrinking.md".to_owned(),
                before: Some(image("abcdef")),
                after: Some(image("")),
                reasons: vec![],
            },
        ];
        assert!(check_headroom(2, 64 * 1024 * 1024, &changes).is_err());
        assert!(check_headroom(2, 64 * 1024 * 1024 - 1, &changes).is_ok());
        assert!(check_headroom(2, usize::MAX, &changes).is_err());
    }

    #[test]
    fn filename_and_derived_hub_uids_stay_byte_exact_in_moved_ticket() {
        let (context, request, mut snapshot) = fixture();
        snapshot.notes.insert(
            "project/glossary.md".to_owned(),
            image("\u{feff}# Glossary\r\n"),
        );
        snapshot
            .notes
            .insert("reference/hub.md".to_owned(), image("# Reference\n"));
        snapshot
            .notes
            .insert("hub.md".to_owned(), image("# Root\n"));
        let references = "\n[[glossary]]\n[[reference]]\n[[vault]]\n";
        snapshot
            .notes
            .get_mut("project/ticket.md")
            .unwrap()
            .content
            .push_str(references);
        let plan = build(&context, &request, OPERATION, &snapshot).unwrap();
        assert!(post(&plan, "archive/y2026/completed-tickets/ticket.md").contains(references));
        for path in ["project/glossary.md", "reference/hub.md", "hub.md"] {
            assert!(!plan.changes.iter().any(|change| change.path == path));
        }
    }

    #[test]
    fn fallback_ids_detect_selection_and_new_hub_collisions_without_granting_authority() {
        let (context, request, snapshot) = fixture();
        for path in [
            "elsewhere/ARC-1.md",
            "ARC-1/hub.md",
            "Y2026.md",
            "completed-tickets-2026.md",
        ] {
            let mut changed = snapshot.clone();
            changed
                .notes
                .insert(path.to_owned(), image("# No explicit ID\n"));
            assert!(
                build(&context, &request, OPERATION, &changed).is_err(),
                "{path}"
            );
        }
        let mut changed = snapshot.clone();
        changed.notes.insert(
            "project/plain.md".to_owned(),
            image("---\ndomains: [ticket]\nstatus: done\ncompleted_at: 2026-01-01\n---\n"),
        );
        let request = ArchiveRequest {
            ticket_ids: vec!["plain".to_owned()],
            ..request
        };
        let error = build(&context, &request, OPERATION, &changed).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("requires explicit valid metadata ID"),
            "{error}"
        );
    }

    #[test]
    fn readme_ids_are_excluded_but_inbound_links_still_repaired() {
        let (context, request, mut snapshot) = fixture();
        for (path, id) in [
            ("README.md", "ARC-1"),
            ("project/README.md", "Y2026"),
            ("reference/readme.MD", "123"),
        ] {
            snapshot.notes.insert(
                path.to_owned(),
                image(&format!(
                    "---\nid: {id}\n---\n[Ticket]({}project/ticket.md)\n",
                    if path == "README.md" { "" } else { "../" }
                )),
            );
        }
        let plan = build(&context, &request, OPERATION, &snapshot).unwrap();
        assert_eq!(plan.moves.len(), 1);
        assert!(post(&plan, "README.md").contains("archive/y2026/completed-tickets/ticket.md"));
        assert!(
            post(&plan, "project/README.md")
                .contains("../archive/y2026/completed-tickets/ticket.md")
        );
        assert!(
            post(&plan, "reference/readme.MD")
                .contains("../archive/y2026/completed-tickets/ticket.md")
        );
    }

    #[test]
    fn opaque_ledger_header_uid_stays_stable_without_parsing_or_writing_payload() {
        let (context, request, mut snapshot) = fixture();
        let id = "mw-archive-0123456789abcdef0123456789abcdef";
        snapshot.notes.insert(
            "ledger.md".to_owned(),
            image(&format!(
                "---\nid: {id}\nbroken: [\n---\n[Ticket](project/ticket.md)\n"
            )),
        );
        let reference = format!("\n[[{id}]]\n");
        snapshot
            .notes
            .get_mut("project/ticket.md")
            .unwrap()
            .content
            .push_str(&reference);
        let plan = build(&context, &request, OPERATION, &snapshot).unwrap();
        assert!(post(&plan, "archive/y2026/completed-tickets/ticket.md").contains(&reference));
        assert!(!plan.changes.iter().any(|change| change.path == "ledger.md"));
        assert_eq!(
            plan.inventory
                .iter()
                .find(|stamp| stamp.path == "ledger.md")
                .unwrap()
                .digest,
            digest(snapshot.notes["ledger.md"].content.as_bytes())
        );
        let request = ArchiveRequest {
            ticket_ids: vec![id.to_owned()],
            ..request
        };
        let error = build(&context, &request, OPERATION, &snapshot).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("requires explicit valid metadata ID"),
            "{error}"
        );
    }

    #[test]
    fn strict_and_core_identity_disagreements_fail_closed() {
        let (context, request, snapshot) = fixture();
        for content in [
            "---\nid: &identity ARC-1\n---\n",
            "---\nid: \"ARC\\u002d1\"\n---\n",
            "---\nid: \"Quoted\\\"ID\"\n---\n",
            "---\nother:\n  id: Nested\n---\n",
            "\u{feff}---\nid: DeclaredButNotRegistered\n---\n",
        ] {
            let mut changed = snapshot.clone();
            changed
                .notes
                .insert("ordinary.md".to_owned(), image(content));
            let error = build(&context, &request, OPERATION, &changed).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("strict metadata ID disagrees with core registry identity"),
                "{content}: {error}"
            );
        }
    }

    #[test]
    fn bom_ticket_preserves_bytes_only_when_registry_identity_agrees() {
        let (context, request, mut snapshot) = fixture();
        let mut ticket = snapshot.notes.remove("project/ticket.md").unwrap();
        ticket.content.insert(0, '\u{feff}');
        snapshot
            .notes
            .insert("project/ARC-1.md".to_owned(), ticket.clone());
        let hub = &mut snapshot.notes.get_mut("project/hub.md").unwrap().content;
        *hub = hub.replace("ticket.md", "ARC-1.md");
        let plan = build(&context, &request, OPERATION, &snapshot).unwrap();
        let archived = post(&plan, "archive/y2026/completed-tickets/ARC-1.md");
        assert!(archived.starts_with('\u{feff}'));
        assert_eq!(
            archived.split("# Ticket").next(),
            ticket.content.split("# Ticket").next()
        );
        snapshot.notes.remove("project/ARC-1.md");
        snapshot
            .notes
            .insert("project/different.md".to_owned(), ticket);
        let error = build(&context, &request, OPERATION, &snapshot).unwrap_err();
        assert!(
            error.to_string().contains("core registry identity"),
            "{error}"
        );
    }

    #[test]
    fn project_hub_fallback_never_grants_explicit_context_authority() {
        let (context, request, mut snapshot) = fixture();
        snapshot.notes.get_mut("project/hub.md").unwrap().content =
            "# Project without explicit ID\n".to_owned();
        let error = build(&context, &request, OPERATION, &snapshot).unwrap_err();
        assert!(
            error.to_string().contains("hub requires explicit valid ID"),
            "{error}"
        );
    }
}
