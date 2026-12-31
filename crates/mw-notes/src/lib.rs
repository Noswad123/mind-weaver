pub mod ast;
pub mod domain_validation;
pub mod format;
pub mod links;
pub mod metadata;
pub mod parser;
pub mod query;
pub mod recipes;
pub mod registry;
pub mod tickets;
pub mod todos;

pub use ast::{AstNode, find_heading, parse_ast, strip_frontmatter};
pub use domain_validation::{
    DomainSchemaDescriptor, DomainValidationResult, DomainViolation, canonical_domain_name,
    domain_schema_document, list_domain_schemas, validate_domain_notes,
};
pub use format::{FormatStats, format_notes, normalize_markdown_headings};
pub use links::{
    Link, LinkType, ParseContext, is_external_link_target, normalize_wiki_link_target, parse_links,
    parse_links_with_context, resolve_internal_link, resolve_markdown_local_link,
    resolve_markdown_local_link_with_context,
};
pub use metadata::{
    Metadata, ensure_meta_block, ensure_meta_block_and_id, ensure_meta_id, extract_metadata,
    has_meta_block, parse_list_like_value, read_meta_id_from_content, validate_meta_id,
};
pub use parser::{ParsedNote, parse_note, parse_note_with_context};
pub use recipes::{IngredientMention, RecipeProjection, extract_recipe_projection};
pub use registry::{
    BuildResult, Duplicate, Registry, RegistryEntry, ScannedRegistryEntry, build_registry,
    derive_hub_id_from_path, is_hub_note_path,
};
pub use todos::{
    ArchiveInspection, ArchiveInspectionV2, ArchiveItem, ArchivePlan, ArchivePlanV2, ArchiveResult,
    ArchiveResultV2, ArchiveStats, ArchiveTaskContextV1, ArchiveTodoMetadataV1,
    DashboardCommitResult, DashboardPlan, DashboardRecoveryResult, SyncStats, TaskCaptureResult,
    TaskIndexTodo, TaskMigrationChange, TaskMigrationPlan, TaskMigrationResult, TodoMetadata,
    TodoUpdateParams, archive_completed_to_life_log, capture_task, commit_archive,
    commit_archive_v2, commit_dashboard, commit_task_migration, dashboard_is_legacy,
    get_active_task_index_todo, identify_task_index_todo, inspect_archive, inspect_archive_v2,
    is_archive_v2, list_active_task_index_todos, plan_archive, plan_archive_v2, plan_dashboard,
    plan_task_migration, plan_task_migration_with_legacy_dashboard, recover_archive,
    recover_archive_v2, recover_dashboard_publication, recover_dashboard_publication_with_archive,
    refresh_dashboard_discarding_edits, refresh_dashboard_from_task_index_notes, set_task_done,
    sync_dashboard_from_task_index_notes, toggle_task_index_todo, update_task_index_todos,
};
