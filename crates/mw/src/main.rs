use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::{Command as ProcessCommand, Stdio},
    thread,
};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use mw_core::config::{self, CheckStatus, InitOptions};
use mw_notes::ParseContext;

mod tickets;

#[derive(Debug, Parser)]
#[command(name = "mw")]
#[command(about = "MindWeaver Rust port", version)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Archive completed tickets (separate from todo archival).
    Tickets {
        #[command(subcommand)]
        command: tickets::TicketsCommand,
    },
    /// Discover embedded domain schemas without loading configuration.
    Schema {
        #[command(subcommand)]
        command: SchemaCommand,
    },
    /// Create a MindWeaver config and local directories.
    Init {
        /// Config file path.
        #[arg(long)]
        config: Option<String>,
        /// Root directory for markdown notes.
        #[arg(long)]
        notes_dir: Option<String>,
        /// SQLite database path.
        #[arg(long)]
        db_path: Option<String>,
        /// Inbox note path.
        #[arg(long)]
        inbox: Option<String>,
        /// Overwrite an existing config file.
        #[arg(long)]
        force: bool,
    },
    /// Check MindWeaver configuration and local dependencies.
    Doctor,
    /// Inspect MindWeaver configuration.
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
    /// Manage local SQLite databases.
    Db {
        #[command(subcommand)]
        command: DbCommand,
    },
    /// Notes workflows.
    Notes {
        #[command(subcommand)]
        command: NotesCommand,
    },
    /// Shortcut for `mw notes get`.
    #[command(alias = "summon")]
    Get {
        /// Fetch by DB id.
        #[arg(long)]
        id: Option<i64>,
        /// Search notes by title substring.
        #[arg(long)]
        search: Option<String>,
        /// Comma-separated tags.
        #[arg(long)]
        tags: Option<String>,
    },
    /// Shortcut for `mw notes sync`; `mw sync` is unsupported.
    Seal,
    /// Shortcut for `mw notes ingest`.
    #[command(alias = "banish")]
    Ingest {
        /// Prune notes from the DB that are no longer on disk.
        #[arg(long)]
        prune: bool,
    },
    /// Shortcut for `mw notes format`.
    #[command(alias = "meld")]
    Format {
        /// Format all markdown notes, not just hub notes.
        #[arg(long)]
        all: bool,
    },
    /// Shortcut for `mw notes register`.
    Register,
    /// Shortcut for `mw notes validate`.
    Validate {
        /// Validate all notes (currently default behavior).
        #[arg(long)]
        all: bool,
        /// Validate notes in a domain.
        #[arg(long)]
        domain: Option<String>,
    },
    /// Shortcut for `mw notes validate-registry`.
    #[command(alias = "validate-db")]
    ValidateRegistry,
    /// Shortcut for `mw notes graph`.
    #[command(alias = "loom")]
    Graph {
        /// Seed graph from matching note title/path/tag/domain text.
        #[arg(long)]
        search: Option<String>,
        /// Seed graph from notes in a domain.
        #[arg(long)]
        domain: Option<String>,
        /// Neighbor expansion depth from matched seed nodes.
        #[arg(long, default_value_t = 1)]
        depth: i64,
        /// Maximum nodes returned.
        #[arg(long, default_value_t = 250)]
        limit: i64,
    },
    /// Query indexed MindWeaver data.
    Query {
        #[command(subcommand)]
        command: QueryCommand,
    },
    /// Todo dashboard workflows.
    Todos {
        #[command(subcommand)]
        command: Option<TodosCommand>,
    },
    /// Launch the ratatui workspace shell.
    Tui {
        #[command(subcommand)]
        command: Option<TuiCommand>,
    },
    /// Print Rust port version information.
    Version {
        /// Print only the semantic version.
        #[arg(long)]
        short: bool,
    },
    /// Show how to run the legacy Go implementation while porting.
    Legacy {
        /// Arguments intended for the legacy Go mw command.
        #[arg(trailing_var_arg = true)]
        args: Vec<String>,
    },
}

#[derive(Debug, Subcommand)]
enum SchemaCommand {
    /// List embedded schemas (JSON is also the default).
    List {
        #[arg(long)]
        json: bool,
    },
    /// Show the complete embedded schema (JSON is also the default).
    Show {
        domain: String,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum ConfigCommand {
    /// Print the active config path.
    Path,
    /// Print merged configuration.
    Show,
    /// Print read-only, machine-readable notes paths.
    Json,
}

#[derive(Debug, Subcommand)]
enum DbCommand {
    /// Initialize notes and commands SQLite databases from configured schemas.
    Init,
    /// Open configured databases and verify core tables exist.
    Check,
}

#[derive(Debug, Subcommand)]
enum NotesCommand {
    /// Run the notes pipeline: format, ingest, register, validate registry.
    #[command(alias = "seal")]
    Sync,
    /// Retrieve notes by id, title search, tags, or list recent notes.
    #[command(alias = "summon")]
    Get {
        /// Fetch by DB id.
        #[arg(long)]
        id: Option<i64>,
        /// Search notes by title substring.
        #[arg(long)]
        search: Option<String>,
        /// Comma-separated tags.
        #[arg(long)]
        tags: Option<String>,
    },
    /// Format hub notes and optionally normalize all markdown note ids/headings.
    #[command(alias = "meld")]
    Format {
        /// Format all markdown notes, not just hub notes.
        #[arg(long)]
        all: bool,
    },
    /// Ingest markdown notes into SQLite.
    #[command(alias = "banish")]
    Ingest {
        /// Prune notes from the DB that are no longer on disk.
        #[arg(long)]
        prune: bool,
    },
    /// Watch notes for changes and refresh local projections.
    Watch {
        /// Run in the foreground; if a background watcher is running, stop it first.
        #[arg(long)]
        fg: bool,
        /// Internal foreground worker mode used by `mw notes watch` background spawn.
        #[arg(long, hide = true)]
        foreground_worker: bool,
        /// Print background watcher status.
        #[arg(long)]
        status: bool,
        /// Stop the background watcher.
        #[arg(long)]
        stop: bool,
        /// Stop any existing background watcher, then start a new one.
        #[arg(long)]
        restart: bool,
        /// Include `mw notes format` in the refresh pipeline.
        #[arg(long)]
        format: bool,
        /// Poll interval in seconds for foreground/background watch loop.
        #[arg(long, default_value_t = 2)]
        interval: u64,
    },
    /// Register note IDs and detect registry conflicts.
    Register,
    /// Validate note files on disk.
    Validate {
        /// Validate all notes (currently default behavior).
        #[arg(long)]
        all: bool,
        /// Validate notes in a domain.
        #[arg(long)]
        domain: Option<String>,
    },
    /// Validate DB-backed registry conflicts.
    #[command(alias = "validate-db")]
    ValidateRegistry,
    /// List current note/registry issues for manual repair.
    Issues {
        /// Include warning-level registry issues.
        #[arg(long)]
        all: bool,
        /// Output the issue cache payload as JSON.
        #[arg(long)]
        json: bool,
        /// Read the last cached issue set instead of scanning now.
        #[arg(long)]
        cached: bool,
    },
    /// Launch the visual graph browser.
    #[command(alias = "loom")]
    Graph {
        /// Seed graph from matching note title/path/tag/domain text.
        #[arg(long)]
        search: Option<String>,
        /// Seed graph from notes in a domain.
        #[arg(long)]
        domain: Option<String>,
        /// Neighbor expansion depth from matched seed nodes.
        #[arg(long, default_value_t = 1)]
        depth: i64,
        /// Maximum nodes returned.
        #[arg(long, default_value_t = 250)]
        limit: i64,
    },
}

#[derive(Debug, Subcommand)]
enum QueryCommand {
    /// Resolve or complete literal IDs from the existing index, without refreshing it.
    #[command(group(clap::ArgGroup::new("selector").required(true).args(["uid", "prefix"])))]
    Ids {
        #[arg(long, allow_hyphen_values = true)]
        uid: Option<String>,
        #[arg(long, allow_hyphen_values = true)]
        prefix: Option<String>,
        /// Maximum prefix results (1..200).
        #[arg(long, requires = "prefix", conflicts_with = "uid", value_parser = clap::value_parser!(i64).range(1..=200))]
        limit: Option<i64>,
    },
    /// Query notes.
    Notes {
        /// Fetch a single note by DB id.
        #[arg(long, conflicts_with_all = ["uid", "search", "tags", "domain", "category", "status", "app", "limit", "offset"], value_parser = clap::value_parser!(i64).range(1..))]
        id: Option<i64>,
        /// Fetch a single note by registered uid.
        #[arg(long, conflicts_with_all = ["search", "tags", "domain", "category", "status", "app", "limit", "offset"])]
        uid: Option<String>,
        /// Output format: json|text.
        #[arg(long, default_value = "json", value_parser = ["json", "text"], ignore_case = true)]
        format: String,
        /// Text view: pretty|commands.
        #[arg(long)]
        view: Option<String>,
        /// Search notes by title substring.
        #[arg(long)]
        search: Option<String>,
        /// Comma-separated tags.
        #[arg(long)]
        tags: Option<String>,
        /// Filter notes by metadata domain.
        #[arg(long)]
        domain: Option<String>,
        /// Match a frontmatter status exactly; repeat to match any supplied status.
        #[arg(long)]
        status: Vec<String>,
        /// Match an apps list entry exactly; repeat to match any supplied app.
        #[arg(long)]
        app: Vec<String>,
        /// Filter glossary notes by category folder name.
        #[arg(long)]
        category: Option<String>,
        /// Max results when listing.
        #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(i64).range(1..))]
        limit: i64,
        /// Offset when listing.
        #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(i64).range(0..))]
        offset: i64,
    },
    /// List all note domains.
    Domains,
    /// Query active task todos from markdown notes.
    Todos {
        /// Output format: json|text.
        #[arg(long, default_value = "json")]
        format: String,
    },
    /// Query note graph nodes and links.
    Graph {
        /// Seed graph from matching note title/path/tag/domain text.
        #[arg(long)]
        search: Option<String>,
        /// Seed graph from notes in a domain.
        #[arg(long)]
        domain: Option<String>,
        /// Neighbor expansion depth from matched seed nodes.
        #[arg(long, default_value_t = 1)]
        depth: i64,
        /// Maximum nodes returned.
        #[arg(long, default_value_t = 250)]
        limit: i64,
    },
    /// List recipe projections.
    Recipes {
        /// Scope projection to notes containing all listed domains; may be repeated or comma-separated.
        #[arg(long = "scope", alias = "scopes")]
        scope: Vec<String>,
    },
    /// Query a projection by structural domain.
    Projection {
        /// Projection name, e.g. recipe.
        projection: String,
        /// Scope projection to notes containing all listed domains; may be repeated or comma-separated.
        #[arg(long = "scope", alias = "scopes")]
        scope: Vec<String>,
    },
    /// List ingredients or recipe ingredient mentions.
    Ingredients {
        /// List ingredient mentions instead of canonical ingredients.
        #[arg(long)]
        mentions: bool,
        /// List unresolved mentions instead of canonical ingredients.
        #[arg(long)]
        unresolved: bool,
    },
    /// Query note ID registry and conflicts.
    Registry,
}

#[derive(Debug, Subcommand)]
enum TodosCommand {
    /// Repair an interrupted source/dashboard publication without adopting external edits.
    Dashboard {
        #[command(subcommand)]
        command: DashboardCommand,
    },
    /// Mark one observed task done; does not archive it.
    Done {
        #[arg(long)]
        id: String,
        #[arg(long)]
        expected_revision: String,
        #[arg(long)]
        json: bool,
    },
    /// Reopen one observed task; does not restore already archived work.
    Reopen {
        #[arg(long)]
        id: String,
        #[arg(long)]
        expected_revision: String,
        #[arg(long)]
        json: bool,
    },
    /// Capture a task in the configured Markdown Inbox and refresh the dashboard.
    Add {
        /// Single-line task title; quote it when it contains spaces.
        text: String,
        /// Optional stable 32-lowercase-hex identity for intentional delivery retries.
        #[arg(long)]
        capture_id: Option<String>,
        /// Emit the saved task and delivery receipt as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Preview or explicitly commit the migration to task / Do Now / Inbox / Blocked.
    Migrate {
        #[command(subcommand)]
        command: TaskMigrationCommand,
    },
    /// Read saved Markdown tasks and their configuration provenance as JSON; no database access.
    Snapshot {
        /// Emit JSON (also the default for this subcommand).
        #[arg(long)]
        json: bool,
    },
    /// Sync task todos into the dashboard, applying dashboard checkbox changes back to source notes first.
    Sync {
        /// Capability fence for callers: older unsafe engines reject this flag. Not a force override.
        #[arg(long)]
        require_task_safety_v1: bool,
    },
    /// Regenerate projection only; refuses pending edits unless explicitly discarded.
    Refresh {
        #[arg(long)]
        discard_dashboard_edits: bool,
    },
    /// Explicitly assign stable identity to one observed task; returns JSON.
    Identify {
        #[arg(long)]
        id: String,
        /// sourceRevision from query todos or todos inspect; review before retrying.
        #[arg(long)]
        expected_revision: String,
    },
    /// Toggle a task todo by query id and refresh dashboard.
    Toggle {
        /// Todo id returned by query todos.
        #[arg(long)]
        id: String,
        /// sourceRevision from query todos or todos inspect; never auto-retry stale writes.
        #[arg(long)]
        expected_revision: String,
    },
    /// Inspect a source-backed task todo as JSON.
    Inspect {
        /// Todo id returned by query todos.
        #[arg(long)]
        id: String,
    },
    /// Update task todo text or metadata and refresh dashboard.
    Update {
        /// Todo id returned by query todos; repeat for bulk edits.
        #[arg(long, required = true)]
        id: Vec<String>,
        /// One observed sourceRevision; all IDs must belong to that source file.
        #[arg(long)]
        expected_revision: String,
        /// Replace task text; single id only.
        #[arg(long)]
        title: Option<String>,
        /// Set todo area.
        #[arg(long)]
        area: Option<String>,
        /// Set priority p1..p5.
        #[arg(long)]
        priority: Option<String>,
        /// Set energy xsm|s|m|l|xl.
        #[arg(long)]
        energy: Option<String>,
        /// Set explicit weight override.
        #[arg(long)]
        weight: Option<String>,
        /// Set due date YYYY-MM-DD.
        #[arg(long)]
        due: Option<String>,
        /// Set start date YYYY-MM-DD.
        #[arg(long)]
        start: Option<String>,
        /// Set estimate minutes.
        #[arg(long, alias = "est")]
        estimate: Option<String>,
        /// Replace metadata sub-bullet with raw metadata text.
        #[arg(long)]
        metadata: Option<String>,
        /// Clear metadata key: area,priority,energy,weight,due,start,estimate.
        #[arg(long)]
        clear: Vec<String>,
    },
    /// Explicit, checked, lossless task archiving.
    Archive {
        #[command(subcommand)]
        command: ArchiveCommand,
    },
}

#[derive(Debug, Subcommand)]
enum DashboardCommand {
    /// Read-only conversion preview bound to dashboard, manifest and source observations.
    Plan {
        #[arg(long)]
        json: bool,
        /// Confirm all external V1 archive operations have been reviewed and completed.
        #[arg(long)]
        external_v1_archives_reviewed: bool,
        /// Observe a known archive without modifying it; repeat for multiple paths.
        #[arg(long, requires = "external_v1_archives_reviewed")]
        archive_path: Vec<PathBuf>,
    },
    /// Convert exactly the reviewed format plan, preserving backups.
    Commit {
        #[arg(long, value_parser = ["-"])]
        plan: String,
    },
    /// Complete only exact journal-bound before/after states; emit JSON.
    Recover {
        #[arg(long)]
        json: bool,
        /// Explicitly authorize the reviewed archive destination when outside the notes root.
        #[arg(long)]
        archive_path: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
enum TaskMigrationCommand {
    /// Read-only whole-root migration preview, including blockers, as JSON.
    Plan {
        #[arg(long)]
        json: bool,
        /// Allow upgrading an unversioned dashboard only if all rows match source state.
        #[arg(long)]
        bootstrap_legacy_dashboard: bool,
    },
    /// Commit exactly a reviewed plan from stdin, saving source/dashboard backups first.
    Commit {
        #[arg(long, value_parser = ["-"])]
        plan: String,
    },
}

#[derive(Debug, Subcommand)]
enum ArchiveCommand {
    /// Read-only plan for explicitly selected completed tasks in one source.
    Plan {
        #[arg(long, required = true)]
        id: Vec<String>,
        #[arg(long)]
        expected_revision: String,
        #[arg(long)]
        archive_path: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Commit exactly the confirmed JSON plan from stdin.
    Commit {
        #[arg(long, value_parser = ["-"])]
        plan: String,
    },
    /// Read-only verification of a durable operation receipt.
    Inspect {
        #[arg(long)]
        archive_path: PathBuf,
        #[arg(long)]
        operation_id: String,
        #[arg(long)]
        json: bool,
    },
    /// Recover exactly the confirmed inspection from stdin, without adopting changes.
    Recover {
        #[arg(long, value_parser = ["-"])]
        inspection: String,
    },
}

#[derive(Debug, Subcommand)]
enum TuiCommand {
    /// Open the workspace on the notes tab.
    Notes,
    /// Open the workspace on the todos tab.
    Todos,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command.unwrap_or(Command::Tui { command: None }) {
        Command::Init {
            config,
            notes_dir,
            db_path,
            inbox,
            force,
        } => init_command(config, notes_dir, db_path, inbox, force),
        Command::Doctor => doctor_command(),
        Command::Config { command } => config_command(command),
        Command::Schema { command } => schema_command(command),
        Command::Tickets { command } => tickets::run(command),
        Command::Db { command } => db_command(command),
        Command::Notes { command } => notes_command(command),
        Command::Get { id, search, tags } => notes_get_command(id, search, tags),
        Command::Seal => sync_notes_command(),
        Command::Ingest { prune } => ingest_notes_command(prune),
        Command::Format { all } => format_notes_command(all),
        Command::Register => register_notes_command(),
        Command::Validate { all, domain } => validate_notes_command(all, domain),
        Command::ValidateRegistry => validate_registry_command(),
        Command::Graph {
            search,
            domain,
            depth,
            limit,
        } => notes_graph_command(search, domain, depth, limit),
        Command::Query { command } => query_command(command),
        Command::Todos { command } => todos_command(command),
        Command::Tui { command } => tui_command(command),
        Command::Version { short } => {
            if short {
                println!("{}", mw_core::VERSION);
            } else {
                println!("{} {}", mw_core::APP_NAME, mw_core::VERSION);
            }
            Ok(())
        }
        Command::Legacy { args } => {
            let suffix = if args.is_empty() {
                String::new()
            } else {
                format!(" {}", args.join(" "))
            };
            println!("Legacy Go fallback:");
            println!("  cd legacy/go && go run ./cmd/mw --{suffix}");
            Ok(())
        }
    }
}

fn schema_command(command: SchemaCommand) -> Result<()> {
    let payload = match command {
        SchemaCommand::List { .. } => serde_json::json!({
            "schemaVersion": "1",
            "schemas": mw_notes::list_domain_schemas(),
        }),
        SchemaCommand::Show { domain, .. } => {
            let schema = mw_notes::domain_schema_document(&domain).map_err(anyhow::Error::msg)?;
            serde_json::json!({
                "schemaVersion": "1",
                "domain": schema["domain"],
                "schema": schema,
            })
        }
    };
    println!("{}", serde_json::to_string(&payload)?);
    Ok(())
}

fn tui_command(command: Option<TuiCommand>) -> Result<()> {
    let cfg = config::load()?;
    let db = mw_db::NoteDb::open(&cfg.db_path, Some(&cfg.notes_schema_path))?;
    let notes = db
        .list_notes(250, 0)?
        .into_iter()
        .map(|note| mw_tui::WorkspaceNote {
            id: note.id,
            title: note.title,
            path: note.path,
            uid: note.uid,
            domains: note.domains,
            tags: note.tags,
        })
        .collect();
    let todos = if Path::new(&cfg.notes_dir).is_dir() {
        mw_notes::list_active_task_index_todos(&cfg.notes_dir)
            .context("scan workspace todos")?
            .0
            .into_iter()
            .map(|todo| mw_tui::WorkspaceTodo {
                id: todo.id,
                title: todo.text,
                area: todo.area,
                status: todo.metadata.status,
                source_path: todo.source_path,
                priority: todo.metadata.priority,
                done: todo.done,
            })
            .collect()
    } else {
        Vec::new()
    };
    let initial_tab = match command.unwrap_or(TuiCommand::Notes) {
        TuiCommand::Notes => mw_tui::WorkspaceInitialTab::Notes,
        TuiCommand::Todos => mw_tui::WorkspaceInitialTab::Todos,
    };
    mw_tui::run_workspace_with_tab(
        mw_tui::WorkspaceData {
            notes,
            todos,
            notes_dir: cfg.notes_dir,
            db_path: cfg.db_path,
        },
        initial_tab,
    )
}

fn stdin_json<T: serde::de::DeserializeOwned>() -> Result<T> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::io::stdin()
        .take(32 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > 32 * 1024 * 1024 {
        bail!("dashboard plan stdin exceeds 32 MiB limit");
    }
    serde_json::from_slice(&bytes).context("strict dashboard JSON stdin")
}

fn todos_command(command: Option<TodosCommand>) -> Result<()> {
    match command {
        Some(TodosCommand::Dashboard {
            command:
                DashboardCommand::Plan {
                    json: _,
                    external_v1_archives_reviewed,
                    archive_path,
                },
        }) => {
            let cfg = config::load()?;
            let plan = if external_v1_archives_reviewed {
                mw_notes::DashboardPlan::plan_with_archive_review(
                    &cfg.notes_dir,
                    &cfg.dashboard_path,
                    &archive_path,
                )?
            } else {
                mw_notes::plan_dashboard(&cfg.notes_dir, &cfg.dashboard_path)?
            };
            write_json(&plan)
        }
        Some(TodosCommand::Dashboard {
            command: DashboardCommand::Commit { plan: _ },
        }) => {
            let cfg = config::load()?;
            let plan: mw_notes::DashboardPlan = stdin_json()?;
            write_json(&mw_notes::commit_dashboard(
                &cfg.notes_dir,
                &cfg.dashboard_path,
                &plan,
            )?)
        }
        Some(TodosCommand::Dashboard {
            command:
                DashboardCommand::Recover {
                    json: _,
                    archive_path,
                },
        }) => {
            let cfg = config::load()?;
            write_json(&mw_notes::recover_dashboard_publication_with_archive(
                &cfg.notes_dir,
                &cfg.dashboard_path,
                archive_path.as_deref(),
            )?)
        }
        Some(TodosCommand::Done {
            id,
            expected_revision,
            json,
        }) => todos_set_done_command(&id, &expected_revision, true, json),
        Some(TodosCommand::Reopen {
            id,
            expected_revision,
            json,
        }) => todos_set_done_command(&id, &expected_revision, false, json),
        Some(TodosCommand::Add {
            text,
            capture_id,
            json,
        }) => {
            let cfg = config::load()?;
            let result = mw_notes::capture_task(
                &cfg.notes_dir,
                &cfg.dashboard_path,
                &cfg.inbox_path,
                &text,
                capture_id.as_deref(),
            )
            .context("capture todo")?;
            if json {
                write_json(&result)
            } else {
                let action = if result.already_captured {
                    "already captured"
                } else {
                    "captured"
                };
                println!(
                    "{action}: {} ({}:{}, {})",
                    result.task.text, result.task.source_path, result.task.line, result.task.id
                );
                Ok(())
            }
        }
        Some(TodosCommand::Migrate { command }) => {
            let cfg = config::load()?;
            match command {
                TaskMigrationCommand::Plan {
                    json: _,
                    bootstrap_legacy_dashboard,
                } => write_json(&mw_notes::plan_task_migration_with_legacy_dashboard(
                    &cfg.notes_dir,
                    &cfg.dashboard_path,
                    bootstrap_legacy_dashboard,
                )?),
                TaskMigrationCommand::Commit { plan: _ } => {
                    use std::io::Read;
                    const MAX_PLAN: u64 = 32 * 1024 * 1024;
                    let mut bytes = Vec::new();
                    std::io::stdin()
                        .take(MAX_PLAN + 1)
                        .read_to_end(&mut bytes)?;
                    if bytes.len() as u64 > MAX_PLAN {
                        bail!("migration plan stdin exceeds 32 MiB limit");
                    }
                    let plan: mw_notes::TaskMigrationPlan = serde_json::from_slice(&bytes)
                        .context("strict task migration JSON stdin")?;
                    write_json(&mw_notes::commit_task_migration(
                        &cfg.notes_dir,
                        &cfg.dashboard_path,
                        &plan,
                    )?)
                }
            }
        }
        None => todos_snapshot_command(),
        Some(TodosCommand::Snapshot { json: _ }) => todos_saved_snapshot_command(),
        Some(TodosCommand::Sync {
            require_task_safety_v1: _,
        }) => todos_sync_command(),
        Some(TodosCommand::Refresh {
            discard_dashboard_edits,
        }) => todos_refresh_command(discard_dashboard_edits),
        Some(TodosCommand::Identify {
            id,
            expected_revision,
        }) => {
            let cfg = config::load()?;
            let todo = mw_notes::identify_task_index_todo(
                &cfg.notes_dir,
                &cfg.dashboard_path,
                &id,
                &expected_revision,
            )
            .context("identify todo")?;
            write_json(&todo)
        }
        Some(TodosCommand::Toggle {
            id,
            expected_revision,
        }) => todos_toggle_command(&id, &expected_revision),
        Some(TodosCommand::Inspect { id }) => todos_inspect_command(&id),
        Some(TodosCommand::Update {
            id,
            expected_revision,
            title,
            area,
            priority,
            energy,
            weight,
            due,
            start,
            estimate,
            metadata,
            clear,
        }) => todos_update_command(mw_notes::TodoUpdateParams {
            ids: id,
            expected_revision,
            title,
            area,
            priority,
            energy,
            weight,
            due,
            start,
            estimate,
            metadata,
            clear,
        }),
        Some(TodosCommand::Archive { command }) => todos_archive_command(command),
    }
}

fn todos_saved_snapshot_command() -> Result<()> {
    let cfg = config::load()?;
    let cwd = std::env::current_dir().context("resolve current directory")?;
    let notes_dir = cwd.join(&cfg.notes_dir);
    let dashboard_path = cwd.join(&cfg.dashboard_path);
    let (items, _) = mw_notes::list_active_task_index_todos(&notes_dir)
        .context("snapshot saved Markdown todos")?;
    #[derive(serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Response {
        schema_version: &'static str,
        source: &'static str,
        notes_dir: PathBuf,
        dashboard_path: PathBuf,
        items: Vec<mw_notes::TaskIndexTodo>,
    }
    write_json(&Response {
        schema_version: "1",
        source: "saved-markdown",
        notes_dir,
        dashboard_path,
        items,
    })
}

fn todos_snapshot_command() -> Result<()> {
    let cfg = config::load()?;
    let root = Path::new(&cfg.notes_dir);
    if !root.is_dir() {
        bail!("notes directory missing: {}", cfg.notes_dir);
    }

    let (todos, _) =
        mw_notes::list_active_task_index_todos(root).context("list active task todos")?;
    println!("{}", ansi_bold(ansi_fg("CARAMEL", CAT_SKY)));
    println!();
    for group in FOCUS_GROUPS {
        let group_todos = todos
            .iter()
            .filter(|todo| todo.area.eq_ignore_ascii_case(group))
            .collect::<Vec<_>>();
        if group_todos.is_empty() {
            println!(
                "{} {}",
                ansi_bold(ansi_fg(&format!("{group:<12}"), CAT_TEXT)),
                ansi_bold(ansi_fg("!! DANGER !!", CAT_RED))
            );
            continue;
        }
        println!("{}", render_todo_progress_bar(group, &group_todos));
    }
    Ok(())
}

const FOCUS_GROUPS: &[&str] = &[
    "Code",
    "Action",
    "Reading",
    "Amusement",
    "Music",
    "Exercise",
    "Love",
];

const CAT_TEXT: (u8, u8, u8) = (205, 214, 244);
const CAT_SUBTEXT: (u8, u8, u8) = (186, 194, 222);
const CAT_OVERLAY: (u8, u8, u8) = (108, 112, 134);
const CAT_SKY: (u8, u8, u8) = (137, 220, 235);
const CAT_GREEN: (u8, u8, u8) = (166, 227, 161);
const CAT_RED: (u8, u8, u8) = (243, 139, 168);

fn ansi_fg(text: &str, (r, g, b): (u8, u8, u8)) -> String {
    if std::env::var_os("NO_COLOR").is_some() {
        return text.to_string();
    }
    format!("\x1b[38;2;{r};{g};{b}m{text}\x1b[0m")
}

fn ansi_bold(text: String) -> String {
    if std::env::var_os("NO_COLOR").is_some() {
        return text;
    }
    format!("\x1b[1m{text}\x1b[0m")
}

fn render_todo_progress_bar(group: &str, todos: &[&mw_notes::TaskIndexTodo]) -> String {
    let completed_count = todos.iter().filter(|todo| todo.done).count();
    let percent = weighted_completion(todos) * 100.0;
    let bar = render_partitioned_progress_bar(todos, 25);
    let status = match completed_count {
        0 => "[NOT STARTED]",
        n if n == todos.len() => "[COMPLETED]",
        _ => "[IN PROGRESS]",
    };
    let status_color = match completed_count {
        0 => CAT_RED,
        n if n == todos.len() => CAT_GREEN,
        _ => CAT_SKY,
    };
    format!(
        "{} {bar} {} {}",
        ansi_bold(ansi_fg(&format!("{group:<12}"), CAT_TEXT)),
        ansi_fg(&format!("{percent:>3.0}%"), CAT_SUBTEXT),
        ansi_bold(ansi_fg(status, status_color))
    )
}

fn weighted_completion(todos: &[&mw_notes::TaskIndexTodo]) -> f64 {
    let mut total = 0.0;
    let mut completed = 0.0;
    for todo in todos {
        let weight = if todo.metadata.effective_weight <= 0.0 {
            1.0
        } else {
            todo.metadata.effective_weight
        };
        total += weight;
        if todo.done {
            completed += weight;
        }
    }
    if total <= 0.0 { 0.0 } else { completed / total }
}

fn render_partitioned_progress_bar(todos: &[&mw_notes::TaskIndexTodo], width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if todos.is_empty() {
        return "░".repeat(width);
    }
    let weights = todos
        .iter()
        .map(|todo| {
            if todo.metadata.effective_weight <= 0.0 {
                1.0
            } else {
                todo.metadata.effective_weight
            }
        })
        .collect::<Vec<_>>();
    let total_weight = weights.iter().sum::<f64>();
    if total_weight <= 0.0 {
        return "░".repeat(width);
    }

    let mut boundaries = BTreeSet::new();
    let mut cumulative = 0.0;
    for weight in weights.iter().take(weights.len().saturating_sub(1)) {
        cumulative += weight;
        let col = ((cumulative / total_weight) * width as f64).round() as isize - 1;
        if col >= 0 && (col as usize) < width {
            boundaries.insert(col as usize);
        }
    }

    let mut out = String::with_capacity(width);
    let mut task_index = 0usize;
    let mut segment_end = weights[0];
    for col in 0..width {
        let position = (col as f64 + 0.5) / width as f64 * total_weight;
        while task_index < todos.len() - 1 && position > segment_end {
            task_index += 1;
            segment_end += weights[task_index];
        }
        if boundaries.contains(&col) {
            out.push_str(&ansi_fg("┆", CAT_SKY));
        } else if todos[task_index].done {
            out.push_str(&ansi_fg("█", CAT_GREEN));
        } else {
            out.push_str(&ansi_fg("░", CAT_OVERLAY));
        }
    }
    out
}

fn todos_update_command(params: mw_notes::TodoUpdateParams) -> Result<()> {
    let cfg = config::load()?;
    let root = Path::new(&cfg.notes_dir);
    if !root.is_dir() {
        bail!("notes directory missing: {}", cfg.notes_dir);
    }
    let updated = mw_notes::update_task_index_todos(root, &cfg.dashboard_path, params)
        .context("update todos")?;
    let ids = updated
        .iter()
        .map(|todo| todo.id.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    println!("✅ updated {} todo(s): {}", updated.len(), ids);
    Ok(())
}

fn todos_set_done_command(id: &str, expected_revision: &str, done: bool, json: bool) -> Result<()> {
    let cfg = config::load()?;
    let task = mw_notes::set_task_done(
        &cfg.notes_dir,
        &cfg.dashboard_path,
        id,
        expected_revision,
        done,
    )
    .context("set todo completion")?;
    if json {
        write_json(&task)
    } else {
        let state = if task.done {
            "done (not yet archived)"
        } else {
            "open"
        };
        println!(
            "{state}: {} ({}:{}, {})",
            task.text, task.source_path, task.line, task.id
        );
        Ok(())
    }
}

fn todos_toggle_command(id: &str, expected_revision: &str) -> Result<()> {
    let cfg = config::load()?;
    let root = Path::new(&cfg.notes_dir);
    if !root.is_dir() {
        bail!("notes directory missing: {}", cfg.notes_dir);
    }
    let (todo, done) =
        mw_notes::toggle_task_index_todo(root, &cfg.dashboard_path, id, expected_revision)
            .context("toggle todo")?;
    let state = if done { "done" } else { "open" };
    println!(
        "✅ toggled todo {:?} to {} ({}:{})",
        todo.text, state, todo.source_path, todo.line
    );
    Ok(())
}

fn todos_inspect_command(id: &str) -> Result<()> {
    let cfg = config::load()?;
    let root = Path::new(&cfg.notes_dir);
    if !root.is_dir() {
        bail!("notes directory missing: {}", cfg.notes_dir);
    }
    let todo = mw_notes::get_active_task_index_todo(root, id).context("inspect todo")?;
    write_json(&todo)
}

fn todos_archive_command(command: ArchiveCommand) -> Result<()> {
    let cfg = config::load()?;
    fn stdin_json() -> Result<Vec<u8>> {
        use std::io::Read;
        let mut bytes = Vec::new();
        std::io::stdin()
            .take(4 * 1024 * 1024 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > 4 * 1024 * 1024 {
            bail!("archive stdin exceeds 4 MiB limit");
        }
        Ok(bytes)
    }
    match command {
        ArchiveCommand::Plan {
            id,
            expected_revision,
            archive_path,
            json: _,
        } => {
            if mw_notes::dashboard_is_legacy(&cfg.notes_dir, &cfg.dashboard_path)? {
                write_json(&mw_notes::plan_archive(
                    &cfg.notes_dir,
                    &cfg.dashboard_path,
                    archive_path,
                    &id,
                    &expected_revision,
                )?)
            } else {
                write_json(&mw_notes::plan_archive_v2(
                    &cfg.notes_dir,
                    &cfg.dashboard_path,
                    archive_path,
                    &id,
                    &expected_revision,
                )?)
            }
        }
        ArchiveCommand::Commit { plan: _ } => {
            let bytes = stdin_json()?;
            let value: serde_json::Value = serde_json::from_slice(&bytes)?;
            if value["schemaVersion"] == "2" {
                let plan: mw_notes::ArchivePlanV2 = serde_json::from_slice(&bytes)?;
                return write_json(&mw_notes::commit_archive_v2(
                    &cfg.notes_dir,
                    &cfg.dashboard_path,
                    &plan,
                )?);
            }
            let plan: mw_notes::ArchivePlan = serde_json::from_slice(&bytes)?;
            write_json(&mw_notes::commit_archive(
                &cfg.notes_dir,
                &cfg.dashboard_path,
                &plan,
            )?)
        }
        ArchiveCommand::Inspect {
            archive_path,
            operation_id,
            json: _,
        } => {
            if mw_notes::is_archive_v2(&archive_path)? {
                write_json(&mw_notes::inspect_archive_v2(
                    &cfg.notes_dir,
                    &cfg.dashboard_path,
                    archive_path,
                    &operation_id,
                )?)
            } else {
                write_json(&mw_notes::inspect_archive(
                    &cfg.notes_dir,
                    &cfg.dashboard_path,
                    archive_path,
                    &operation_id,
                )?)
            }
        }
        ArchiveCommand::Recover { inspection: _ } => {
            let bytes = stdin_json()?;
            let value: serde_json::Value = serde_json::from_slice(&bytes)?;
            if value["schemaVersion"] == "2" {
                let inspection: mw_notes::ArchiveInspectionV2 = serde_json::from_slice(&bytes)?;
                return write_json(&mw_notes::recover_archive_v2(
                    &cfg.notes_dir,
                    &cfg.dashboard_path,
                    &inspection,
                )?);
            }
            let inspection: mw_notes::ArchiveInspection = serde_json::from_slice(&bytes)?;
            write_json(&mw_notes::recover_archive(
                &cfg.notes_dir,
                &cfg.dashboard_path,
                &inspection,
            )?)
        }
    }
}

fn todos_refresh_command(discard: bool) -> Result<()> {
    let cfg = config::load()?;
    let stats = if discard {
        mw_notes::refresh_dashboard_discarding_edits(&cfg.notes_dir, &cfg.dashboard_path)
    } else {
        mw_notes::refresh_dashboard_from_task_index_notes(&cfg.notes_dir, &cfg.dashboard_path)
    }
    .context("refresh dashboard projection")?;
    println!(
        "refreshed {} task(s); source files unchanged",
        stats.synced_tasks
    );
    Ok(())
}

fn todos_sync_command() -> Result<()> {
    let cfg = config::load()?;
    let root = Path::new(&cfg.notes_dir);
    if !root.is_dir() {
        bail!("notes directory missing: {}", cfg.notes_dir);
    }

    let stats = mw_notes::sync_dashboard_from_task_index_notes(root, &cfg.dashboard_path)
        .context("sync dashboard from task notes")?;
    println!(
        "✅ synced {} task(s) from {} active task note(s) ({} markdown note(s) scanned)",
        stats.synced_tasks, stats.active_task_index_notes, stats.scanned_markdown_notes
    );
    for group in [
        "Code",
        "Action",
        "Reading",
        "Amusement",
        "Music",
        "Exercise",
        "Love",
    ] {
        if let Some(n) = stats.tasks_by_area.get(group).filter(|n| **n > 0) {
            println!("  • {group}: {n}");
        }
    }
    if stats.source_writebacks > 0 {
        println!(
            "↩️ applied {} completion update(s) back to {} source note(s)",
            stats.source_writebacks, stats.source_files_updated
        );
    }
    println!("📝 dashboard updated: {}", cfg.dashboard_path);
    Ok(())
}

fn query_command(command: QueryCommand) -> Result<()> {
    match command {
        QueryCommand::Ids { uid, prefix, limit } => query_ids_command(uid, prefix, limit),
        QueryCommand::Notes {
            id,
            uid,
            format,
            view,
            search,
            tags,
            domain,
            status,
            app,
            category,
            limit,
            offset,
        } => query_notes_command(QueryNotesOptions {
            id,
            uid,
            format,
            view,
            search,
            tags,
            domain,
            status,
            app,
            category,
            limit,
            offset,
        }),
        QueryCommand::Domains => query_domains_command(),
        QueryCommand::Todos { format } => query_todos_command(&format),
        QueryCommand::Graph {
            search,
            domain,
            depth,
            limit,
        } => query_graph_command(search, domain, depth, limit),
        QueryCommand::Recipes { scope } => query_recipes_command(scope),
        QueryCommand::Projection { projection, scope } => {
            query_projection_command(&projection, scope)
        }
        QueryCommand::Ingredients {
            mentions,
            unresolved,
        } => query_ingredients_command(mentions, unresolved),
        QueryCommand::Registry => query_registry_command(),
    }
}

fn query_ids_command(
    uid: Option<String>,
    prefix: Option<String>,
    limit: Option<i64>,
) -> Result<()> {
    if uid.as_deref().is_some_and(|uid| uid.trim().is_empty()) {
        bail!("--uid must not be empty or whitespace");
    }
    let cfg = config::load()?;
    let notes_dir = std::env::current_dir()?.join(&cfg.notes_dir);
    let mut db = mw_db::NoteDb::open_read_only(&cfg.db_path)?;
    let result = match (uid, prefix) {
        (Some(uid), None) => db.query_ids_exact(&uid),
        (None, Some(prefix)) => db.query_ids_prefix(&prefix, limit.unwrap_or(50)),
        _ => bail!("exactly one of --uid or --prefix is required"),
    }
    .context("query notes registry index; check index compatibility/integrity and explicitly rebuild it if needed")?;
    #[derive(serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Response {
        schema_version: &'static str,
        source: &'static str,
        notes_dir: PathBuf,
        #[serde(flatten)]
        result: mw_db::IdQueryResult,
    }
    write_json(&Response {
        schema_version: "1",
        source: "indexed-registry",
        notes_dir,
        result,
    })
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct RegistryQueryResult {
    note_ids: Vec<mw_db::RegistryEntryRecord>,
    conflicts: Vec<mw_db::RegistryConflictRecord>,
}

fn query_registry_command() -> Result<()> {
    let cfg = config::load()?;
    let db = mw_db::NoteDb::open(&cfg.db_path, Some(&cfg.notes_schema_path))?;
    write_json(&RegistryQueryResult {
        note_ids: db.list_registry_entries()?,
        conflicts: db.list_registry_conflicts()?,
    })
}

fn query_graph_command(
    search: Option<String>,
    domain: Option<String>,
    depth: i64,
    limit: i64,
) -> Result<()> {
    let cfg = config::load()?;
    let db = mw_db::NoteDb::open(&cfg.db_path, Some(&cfg.notes_schema_path))?;
    write_json(&db.query_graph(
        &search.unwrap_or_default(),
        &domain.unwrap_or_default(),
        depth,
        limit,
    )?)
}

fn query_projection_command(projection: &str, scope: Vec<String>) -> Result<()> {
    match projection.trim().to_ascii_lowercase().as_str() {
        "recipe" | "recipes" => query_recipes_command(scope),
        "" => bail!(
            "projection name is required (example: mw query projection recipe --scope cooking)"
        ),
        other => bail!("unsupported projection {other:?}"),
    }
}

fn query_recipes_command(scope: Vec<String>) -> Result<()> {
    let cfg = config::load()?;
    let db = mw_db::NoteDb::open(&cfg.db_path, Some(&cfg.notes_schema_path))?;
    write_json(&db.list_recipes(&split_repeated_csv(scope))?)
}

fn query_ingredients_command(mentions: bool, unresolved: bool) -> Result<()> {
    let cfg = config::load()?;
    let db = mw_db::NoteDb::open(&cfg.db_path, Some(&cfg.notes_schema_path))?;
    if mentions || unresolved {
        return write_json(&db.list_ingredient_mentions(unresolved)?);
    }
    write_json(&db.list_ingredients()?)
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct TodoResult {
    id: String,
    stable_id: Option<String>,
    identity_kind: String,
    source_revision: String,
    #[serde(rename = "noteID")]
    note_id: String,
    note_title: String,
    path: String,
    #[serde(rename = "sourceID")]
    source_id: String,
    task_scope: String,
    todo_section: String,
    title: String,
    is_done: bool,
    status: String,
    raw_status: String,
    section: String,
    #[serde(rename = "taskGroupID")]
    task_group_id: String,
    depth: i32,
    line_number: usize,
    metadata: mw_notes::TodoMetadata,
    area: String,
    priority: String,
    energy: String,
    weight_override: String,
    due: String,
    start: String,
    estimate: String,
    effective_weight: f64,
}

fn query_todos_command(format: &str) -> Result<()> {
    let cfg = config::load()?;
    let root = Path::new(&cfg.notes_dir);
    if !root.is_dir() {
        bail!("notes directory missing: {}", cfg.notes_dir);
    }

    let (todos, _) =
        mw_notes::list_active_task_index_todos(root).context("list active task todos")?;
    let db = mw_db::NoteDb::open(&cfg.db_path, Some(&cfg.notes_schema_path))?;
    let mut results = Vec::with_capacity(todos.len());

    for todo in todos {
        let metadata = todo.metadata.clone();
        let mut status = metadata.status.trim().to_string();
        if status.is_empty() {
            status = todo.todo_section.clone();
        }
        if status.trim().is_empty() {
            status = "Inbox".to_string();
        }
        let raw_status = if todo.done {
            status = "Done".to_string();
            "x".to_string()
        } else {
            " ".to_string()
        };
        let note_id = db
            .note_id_by_path(&todo.source_path)?
            .map(|id| id.to_string())
            .unwrap_or_default();

        results.push(TodoResult {
            id: todo.id,
            stable_id: todo.stable_id,
            identity_kind: todo.identity_kind,
            source_revision: todo.source_revision,
            note_id,
            note_title: todo.note_title,
            path: todo.source_path.clone(),
            source_id: todo.source_id,
            task_scope: todo.task_scope,
            todo_section: todo.todo_section.clone(),
            title: todo.text,
            is_done: todo.done,
            status,
            raw_status,
            section: todo.area.clone(),
            task_group_id: todo.area,
            depth: 0,
            line_number: todo.line,
            area: metadata.area.clone(),
            priority: metadata.priority.clone(),
            energy: metadata.energy.clone(),
            weight_override: metadata.weight_override.clone(),
            due: metadata.due.clone(),
            start: metadata.start.clone(),
            estimate: metadata.estimate.clone(),
            effective_weight: metadata.effective_weight,
            metadata,
        });
    }

    if format.trim().eq_ignore_ascii_case("text") {
        for todo in results {
            let checkbox = if todo.is_done { "x" } else { " " };
            println!(
                "- [{checkbox}] {} ({}, {}, {}, {})",
                todo.title, todo.area, todo.status, todo.priority, todo.path
            );
        }
        return Ok(());
    }
    write_json(&results)
}

fn query_domains_command() -> Result<()> {
    let cfg = config::load()?;
    let db = mw_db::NoteDb::open(&cfg.db_path, Some(&cfg.notes_schema_path))?;
    write_json(&db.list_domains()?)
}

struct QueryNotesOptions {
    id: Option<i64>,
    uid: Option<String>,
    format: String,
    view: Option<String>,
    search: Option<String>,
    tags: Option<String>,
    domain: Option<String>,
    status: Vec<String>,
    app: Vec<String>,
    category: Option<String>,
    limit: i64,
    offset: i64,
}

#[derive(Debug, serde::Serialize)]
struct QueryNoteResult<'a> {
    id: i64,
    #[serde(skip_serializing_if = "String::is_empty")]
    uid: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    path: String,
    title: String,
    tags: &'a [String],
    domains: &'a [String],
    links: &'a [mw_notes::Link],
    content: &'a str,
    ast: mw_notes::AstNode,
}

fn query_notes_command(opts: QueryNotesOptions) -> Result<()> {
    let mut domain = trim_non_empty(opts.domain);
    let category = trim_non_empty(opts.category);
    if category.is_some() {
        if domain.is_none() {
            domain = Some("glossary".to_string());
        }
        if !domain
            .as_deref()
            .is_some_and(|d| d.eq_ignore_ascii_case("glossary"))
        {
            bail!("--category is only supported for domain=glossary");
        }
    }

    if opts.id.is_none() && opts.uid.is_none() && opts.view.is_some() {
        bail!("--view is only supported for single-note --uid/--id lookups");
    }
    if opts.uid.as_ref().is_some_and(|uid| uid.trim().is_empty()) {
        bail!("--uid must not be empty");
    }
    let mut metadata = Vec::new();
    for (key, values, list) in [("status", opts.status, false), ("apps", opts.app, true)] {
        if values.iter().any(|value| value.trim().is_empty()) {
            bail!("{key} filter values must not be empty");
        }
        if !values.is_empty() {
            metadata.push(if list {
                mw_notes::query::MetadataPredicate::ListContainsAny {
                    key: key.into(),
                    values,
                }
            } else {
                mw_notes::query::MetadataPredicate::ScalarIn {
                    key: key.into(),
                    values,
                }
            });
        }
    }
    let tags = opts.tags.map(|tags| split_csv(&tags));
    if tags.as_ref().is_some_and(Vec::is_empty) {
        bail!("--tags must contain at least one tag");
    }
    let cfg = config::load()?;
    let db = mw_db::NoteDb::open_read_only(&cfg.db_path)?;
    if let Some(uid) = opts.uid {
        let uid = uid.trim();
        let Some(note) = db.get_note_by_uid(uid)? else {
            bail!("No note registered with uid: {uid}");
        };
        return write_note(&note, &opts.format, opts.view.as_deref());
    }

    if let Some(id) = opts.id {
        let Some(note) = db.get_note_by_id(id)? else {
            bail!("No note found with id: {id}");
        };
        return write_note(&note, &opts.format, opts.view.as_deref());
    }

    let notes = db.query_notes(&mw_db::NoteQuery {
        domain,
        title_contains: trim_non_empty(opts.search),
        tags_any: tags.unwrap_or_default(),
        category,
        metadata,
        limit: opts.limit,
        offset: opts.offset,
    })?;
    if opts.format.eq_ignore_ascii_case("text") {
        println!("ID\tSTATUS\tAPPS\tTITLE\tPATH");
        for result in notes {
            let note = result.note;
            let id = if note.uid.is_empty() {
                note.id.to_string()
            } else {
                note.uid
            };
            println!(
                "{}\t{}\t{}\t{}\t{}",
                table_cell(&id),
                table_cell(result.status.as_deref().unwrap_or("-")),
                table_cell(&result.apps.join(",")),
                table_cell(&note.title),
                table_cell(&note.path)
            );
        }
        Ok(())
    } else {
        write_json(&notes)
    }
}

fn table_cell(value: &str) -> String {
    value
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn write_note(note: &mw_db::NoteRecord, format: &str, view: Option<&str>) -> Result<()> {
    if format.trim().eq_ignore_ascii_case("text") {
        let ast = mw_notes::parse_ast(&note.content);
        let text = match view
            .unwrap_or("pretty")
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "commands" => render_note_commands_text(note, &ast),
            "" | "pretty" => render_note_pretty_text(note, &ast),
            other => bail!(
                "unsupported note text view {:?} (expected pretty|commands)",
                other
            ),
        };
        println!("{}", text.trim_end());
        return Ok(());
    }
    let result = QueryNoteResult {
        id: note.id,
        uid: note.uid.clone(),
        path: note.path.clone(),
        title: note.title.clone(),
        tags: &note.tags,
        domains: &note.domains,
        links: &note.links,
        content: &note.content,
        ast: mw_notes::parse_ast(&note.content),
    };
    write_json(&result)
}

fn render_note_commands_text(note: &mw_db::NoteRecord, ast: &mw_notes::AstNode) -> String {
    let mut out = String::new();
    out.push_str(if note.title.trim().is_empty() {
        "(untitled)"
    } else {
        note.title.trim()
    });
    if !note.uid.trim().is_empty() {
        out.push_str("  [");
        out.push_str(note.uid.trim());
        out.push(']');
    }
    out.push_str("\n\n");

    let Some(commands) = mw_notes::find_heading(ast, 1, "Commands") else {
        out.push_str("No Commands section.");
        return out;
    };

    for child in &commands.children {
        if child.node_type != "heading" || child.level != 2 || child.text.trim().is_empty() {
            continue;
        }
        out.push_str("• ");
        out.push_str(child.text.trim());
        out.push('\n');
        let template = ast_bullet_value(child, "template");
        let description = ast_bullet_value(child, "description");
        let notes = ast_bullet_value(child, "notes");
        if !template.is_empty() {
            out.push_str("  ");
            out.push_str(&template);
            out.push('\n');
        }
        if !description.is_empty() {
            out.push_str("  - ");
            out.push_str(&description);
            out.push('\n');
        }
        if !notes.is_empty() {
            out.push_str("  - notes: ");
            out.push_str(&notes);
            out.push('\n');
        }
        for example in ast_example_lines(child, 2) {
            out.push_str("  - ex: ");
            out.push_str(&example);
            out.push('\n');
        }
        out.push('\n');
    }

    out.trim_end().to_string()
}

fn render_note_pretty_text(note: &mw_db::NoteRecord, ast: &mw_notes::AstNode) -> String {
    let mut out = String::new();
    out.push_str(if note.title.trim().is_empty() {
        "(untitled)"
    } else {
        note.title.trim()
    });
    if !note.uid.trim().is_empty() {
        out.push_str("  [");
        out.push_str(note.uid.trim());
        out.push(']');
    }
    out.push('\n');
    if !note.path.trim().is_empty() {
        out.push_str(note.path.trim());
        out.push('\n');
    }
    out.push('\n');
    render_ast_pretty(&mut out, ast, 0);
    out.trim_end().to_string()
}

fn render_ast_pretty(out: &mut String, node: &mw_notes::AstNode, indent: usize) {
    match node.node_type.as_str() {
        "root" => {
            for child in &node.children {
                render_ast_pretty(out, child, indent);
            }
        }
        "heading" => {
            if !out.ends_with("\n\n") {
                out.push('\n');
            }
            out.push_str(&"#".repeat(node.level));
            out.push(' ');
            out.push_str(node.text.trim());
            out.push('\n');
            for child in &node.children {
                render_ast_pretty(out, child, indent + 2);
            }
        }
        "bullet" => {
            out.push_str(&" ".repeat(indent));
            out.push_str("- ");
            out.push_str(node.text.trim());
            out.push('\n');
        }
        "paragraph" => {
            if !node.text.trim().is_empty() {
                out.push_str(&" ".repeat(indent));
                out.push_str(node.text.trim());
                out.push('\n');
            }
        }
        "code" => {
            out.push_str(&" ".repeat(indent));
            out.push_str("@code");
            if !node.lang.trim().is_empty() {
                out.push(' ');
                out.push_str(node.lang.trim());
            }
            out.push('\n');
            out.push_str(&node.code);
            out.push_str("\n@end\n");
        }
        _ => {}
    }
}

fn ast_bullet_value(node: &mw_notes::AstNode, key: &str) -> String {
    let prefix = format!("{key}:");
    node.children
        .iter()
        .filter(|child| child.node_type == "bullet")
        .find_map(|child| {
            child
                .text
                .trim()
                .strip_prefix(&prefix)
                .map(|value| value.trim().to_string())
        })
        .unwrap_or_default()
}

fn ast_example_lines(node: &mw_notes::AstNode, max: usize) -> Vec<String> {
    let mut out = Vec::new();
    collect_ast_example_lines(node, max, &mut out);
    out
}

fn collect_ast_example_lines(node: &mw_notes::AstNode, max: usize, out: &mut Vec<String>) {
    if out.len() >= max {
        return;
    }
    if node.node_type == "paragraph" && node.text.trim().starts_with("{ example:") {
        out.push(node.text.trim().to_string());
    }
    for child in &node.children {
        collect_ast_example_lines(child, max, out);
        if out.len() >= max {
            break;
        }
    }
}

fn write_json(value: &impl serde::Serialize) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn trim_non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn split_csv(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(|part| part.trim().to_string())
        .filter(|part| !part.is_empty())
        .collect()
}

fn split_repeated_csv(values: Vec<String>) -> Vec<String> {
    values.iter().flat_map(|value| split_csv(value)).collect()
}

fn notes_command(command: NotesCommand) -> Result<()> {
    match command {
        NotesCommand::Sync => sync_notes_command(),
        NotesCommand::Get { id, search, tags } => notes_get_command(id, search, tags),
        NotesCommand::Format { all } => format_notes_command(all),
        NotesCommand::Ingest { prune } => ingest_notes_command(prune),
        NotesCommand::Watch {
            fg,
            foreground_worker,
            status,
            stop,
            restart,
            format,
            interval,
        } => notes_watch_command(
            fg,
            foreground_worker,
            status,
            stop,
            restart,
            format,
            interval,
        ),
        NotesCommand::Register => register_notes_command(),
        NotesCommand::Validate { all, domain } => validate_notes_command(all, domain),
        NotesCommand::ValidateRegistry => validate_registry_command(),
        NotesCommand::Issues { all, json, cached } => notes_issues_command(all, json, cached),
        NotesCommand::Graph {
            search,
            domain,
            depth,
            limit,
        } => notes_graph_command(search, domain, depth, limit),
    }
}

fn notes_graph_command(
    search: Option<String>,
    domain: Option<String>,
    depth: i64,
    limit: i64,
) -> Result<()> {
    let cfg = config::load()?;
    let db = mw_db::NoteDb::open(&cfg.db_path, Some(&cfg.notes_schema_path))?;
    let graph = db.query_graph(
        &search.clone().unwrap_or_default(),
        &domain.clone().unwrap_or_default(),
        depth,
        limit,
    )?;
    mw_tui::run_graph_browser(mw_tui::GraphBrowserData {
        nodes: graph
            .nodes
            .into_iter()
            .map(|node| mw_tui::GraphBrowserNode {
                id: node.id,
                label: node.label,
                title: node.title,
                path: node.path,
                tags: node.tags,
                domains: node.domains,
                matched: node.matched,
                unknown: node.unknown,
            })
            .collect(),
        edges: graph
            .edges
            .into_iter()
            .map(|edge| mw_tui::GraphBrowserEdge {
                source: edge.source,
                target: edge.target,
                label: edge.label,
                kind: edge.kind,
            })
            .collect(),
        search: search.unwrap_or_default(),
        domain: domain.unwrap_or_default(),
        depth,
    })
}

fn notes_get_command(id: Option<i64>, search: Option<String>, tags: Option<String>) -> Result<()> {
    let cfg = config::load()?;
    let db = mw_db::NoteDb::open(&cfg.db_path, Some(&cfg.notes_schema_path))?;

    if let Some(id) = id.filter(|id| *id != 0) {
        let notes = db.get_note_by_id(id)?.into_iter().collect::<Vec<_>>();
        return write_get_notes_pretty(&notes);
    }

    if let Some(search) = trim_non_empty(search) {
        return write_get_notes_pretty(&db.search_notes_by_title(&search)?);
    }

    if let Some(tags) = trim_non_empty(tags) {
        return write_get_notes_pretty(&db.list_notes_by_tags(&split_csv(&tags))?);
    }

    write_get_notes_pretty(&db.list_notes(50, 0)?)
}

fn write_get_notes_pretty(notes: &[mw_db::NoteRecord]) -> Result<()> {
    for note in notes {
        println!("📄 {}", note.title);
        println!("Path: {}", note.path);
        if !note.uid.is_empty() {
            println!("UID: {}", note.uid);
        }
        println!("Tags: {:?}", note.tags);
        let links = note
            .links
            .iter()
            .map(|link| link.target.as_str())
            .collect::<Vec<_>>();
        println!("Links: {:?}", links);
        println!("---");
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct IngestStats {
    ingested: usize,
    pruned: usize,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct RegistryStats {
    registered: usize,
    conflicts: usize,
    blocking_conflicts: usize,
}

fn sync_notes_command() -> Result<()> {
    let cfg = config::load()?;
    let root = Path::new(&cfg.notes_dir);
    if !root.is_dir() {
        bail!("notes directory missing: {}", cfg.notes_dir);
    }

    println!("🧙 Running notes pipeline: format → ingest → register → validate-registry");

    let format = format_notes(&cfg, true)?;
    println!(
        "✅ Done. Updated {} hub file(s) and {} note file(s).",
        format.hub_files_updated, format.note_files_updated
    );
    for issue in format.issues {
        println!("⚠️  {issue}");
    }

    let ingest = ingest_notes(&cfg, true)?;
    println!("✅ Pruned {} notes", ingest.pruned);
    println!("✅ ingested {} notes", ingest.ingested);

    let registry = register_notes(&cfg)?;
    println!(
        "✅ Registry updated: {} registered, {} conflict(s)",
        registry.registered, registry.conflicts
    );
    validate_registry_stats(registry)?;
    println!("✅ Notes have been ingested, registered, and registry-validated");
    Ok(())
}

fn format_notes_command(all: bool) -> Result<()> {
    let cfg = config::load()?;
    let stats = format_notes(&cfg, all)?;
    if all {
        println!(
            "✅ Done. Updated {} hub file(s) and {} note file(s).",
            stats.hub_files_updated, stats.note_files_updated
        );
    } else {
        println!("✅ Done. Updated {} hub file(s).", stats.hub_files_updated);
    }
    for issue in stats.issues {
        println!("⚠️  {issue}");
    }
    Ok(())
}

fn format_notes(cfg: &mw_core::config::Config, all: bool) -> Result<mw_notes::FormatStats> {
    let root = Path::new(&cfg.notes_dir);
    if !root.is_dir() {
        bail!("notes directory missing: {}", cfg.notes_dir);
    }
    mw_notes::format_notes(root, all).context("format notes")
}

fn validate_registry_stats(stats: RegistryStats) -> Result<()> {
    if stats.blocking_conflicts > 0 {
        bail!(
            "registry validation failed: {} blocking conflict(s)",
            stats.blocking_conflicts
        );
    }
    println!("✅ Registry validation passed");
    Ok(())
}

fn validate_notes_command(_all: bool, domain: Option<String>) -> Result<()> {
    let cfg = config::load()?;
    let root = Path::new(&cfg.notes_dir);
    if !root.is_dir() {
        bail!("notes directory missing: {}", cfg.notes_dir);
    }

    println!("🧪 Validating notes...");
    let result = mw_notes::build_registry(root).context("scan notes on disk")?;
    let mut has_error = false;
    for rel in &result.missing_hub {
        has_error = true;
        println!("[ERROR] {rel}  MISSING_HUB_ID");
    }
    for duplicate in &result.duplicates {
        has_error = true;
        for rel in &duplicate.paths {
            println!("[ERROR] {rel}  DUPLICATE_ID {}", duplicate.id);
        }
    }

    if let Some(domain) = trim_non_empty(domain) {
        let canonical_domain = mw_notes::canonical_domain_name(&domain)
            .map_err(|err| anyhow::anyhow!(err))
            .with_context(|| format!("load domain schema {domain:?}"))?;
        let db = mw_db::NoteDb::open(&cfg.db_path, Some(&cfg.notes_schema_path))?;
        let notes = db
            .list_notes_by_domain(&canonical_domain)
            .with_context(|| format!("query notes for domain {canonical_domain:?}"))?;
        let result = mw_notes::validate_domain_notes(
            &domain,
            notes
                .iter()
                .map(|note| (note.path.as_str(), note.content.as_str())),
        )
        .map_err(|err| anyhow::anyhow!(err))
        .with_context(|| format!("validate domain {domain:?}"))?;
        if !result.violations.is_empty() {
            write_json(&result.violations)?;
        }
        if result.has_errors {
            has_error = true;
        }
        println!(
            "🧪 Domain validation: {} note(s) checked for {}",
            result.checked, result.domain
        );
    }

    finish_validation(has_error)
}

fn validate_registry_command() -> Result<()> {
    let cfg = config::load()?;
    let db = mw_db::NoteDb::open(&cfg.db_path, Some(&cfg.notes_schema_path))?;
    println!("🧪 Validating registry conflicts...");
    let conflicts = db.list_registry_conflicts()?;
    let mut has_error = false;
    for conflict in &conflicts {
        let severity = registry_conflict_severity(&conflict.reason);
        if severity == "ERROR" {
            has_error = true;
        }
        let uid = conflict.uid.clone().unwrap_or_default();
        println!(
            "[{severity}] {}  {} {}",
            conflict.path, conflict.reason, uid
        );
    }
    finish_validation(has_error)
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct NoteIssue {
    path: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    uid: String,
    reason: String,
    severity: String,
    source: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct NotesIssuesPayload {
    schema_version: String,
    generated_at: String,
    notes_dir: String,
    items: Vec<NoteIssue>,
}

fn notes_issues_command(include_warn: bool, output_json: bool, cached: bool) -> Result<()> {
    let cfg = config::load()?;
    let root = Path::new(&cfg.notes_dir);
    if !root.is_dir() {
        bail!("notes directory missing: {}", cfg.notes_dir);
    }

    let payload = if cached {
        read_notes_issues_cache(root).context("read cached notes issues")?
    } else {
        let db = mw_db::NoteDb::open(&cfg.db_path, Some(&cfg.notes_schema_path))?;
        let items = collect_note_issues(root, &db, include_warn).context("collect note issues")?;
        let payload = NotesIssuesPayload {
            schema_version: "1".to_string(),
            generated_at: unix_timestamp_string(),
            notes_dir: cfg.notes_dir.clone(),
            items,
        };
        write_notes_issues_cache(root, &payload).context("write notes issues cache")?;
        payload
    };

    if output_json {
        return write_json(&payload);
    }

    if payload.items.is_empty() {
        println!("✅ No note issues found.");
        println!("cache: {}", notes_issues_cache_path(root).display());
        return Ok(());
    }

    for issue in &payload.items {
        let uid = if issue.uid.is_empty() {
            String::new()
        } else {
            format!(" ({})", issue.uid)
        };
        println!(
            "[{}] {}  {}{} [{}]",
            issue.severity, issue.path, issue.reason, uid, issue.source
        );
    }
    println!("cache: {}", notes_issues_cache_path(root).display());
    Ok(())
}

fn notes_watch_command(
    foreground: bool,
    foreground_worker: bool,
    status: bool,
    stop: bool,
    restart: bool,
    format: bool,
    interval: u64,
) -> Result<()> {
    let cfg = config::load()?;
    let root = Path::new(&cfg.notes_dir);
    if !root.is_dir() {
        bail!("notes directory missing: {}", cfg.notes_dir);
    }
    let interval = Duration::from_secs(interval.max(1));

    if status {
        return notes_watch_status(&cfg);
    }
    if foreground_worker {
        return run_notes_watch_foreground(&cfg, format, interval);
    }
    if foreground {
        stop_notes_watch_daemon(&cfg)?;
        return run_notes_watch_foreground(&cfg, format, interval);
    }
    if stop || restart {
        stop_notes_watch_daemon(&cfg)?;
        if !restart {
            return Ok(());
        }
    }
    spawn_notes_watch_daemon(&cfg, format, interval)
}

fn run_notes_watch_foreground(
    cfg: &mw_core::config::Config,
    format: bool,
    interval: Duration,
) -> Result<()> {
    let root = Path::new(&cfg.notes_dir);
    println!("👀 Watching for note changes in: {}", root.display());
    println!(
        "pipeline: {}ingest --prune → register → validate-registry",
        if format { "format → " } else { "" }
    );

    let mut previous = markdown_snapshot(root)?;
    loop {
        thread::sleep(interval);
        let current = match markdown_snapshot(root) {
            Ok(snapshot) => snapshot,
            Err(err) => {
                eprintln!("⚠️ watch scan failed: {err:#}");
                continue;
            }
        };
        if current == previous {
            continue;
        }
        println!("🔁 note change detected; refreshing projections");
        if let Err(err) = run_notes_watch_pipeline(cfg, format) {
            eprintln!("❌ watch refresh failed: {err:#}");
        }
        previous = current;
    }
}

fn run_notes_watch_pipeline(cfg: &mw_core::config::Config, format: bool) -> Result<()> {
    if format {
        let stats = mw_notes::format_notes(&cfg.notes_dir, true).context("format notes")?;
        println!(
            "  formatted: {} hub(s), {} regular note(s)",
            stats.hub_files_updated, stats.note_files_updated
        );
    }
    let ingest_stats = ingest_notes(cfg, true).context("ingest notes")?;
    println!(
        "  ingested: {}, pruned: {}",
        ingest_stats.ingested, ingest_stats.pruned
    );
    let registry_stats = register_notes(cfg).context("register notes")?;
    println!(
        "  registered: {}, conflicts: {}",
        registry_stats.registered, registry_stats.conflicts
    );
    if registry_stats.blocking_conflicts > 0 {
        bail!(
            "registry validation failed: {} blocking conflict(s)",
            registry_stats.blocking_conflicts
        );
    }
    println!("✅ watch refresh complete");
    Ok(())
}

fn markdown_snapshot(root: &Path) -> Result<BTreeMap<String, (u64, u64)>> {
    let mut snapshot = BTreeMap::new();
    for path in collect_markdown_files(root)? {
        let rel = relative_slash_path(root, &path)?;
        if rel.starts_with(".git/") || rel.starts_with(".mw/") {
            continue;
        }
        let metadata = fs::metadata(&path).with_context(|| format!("stat {rel}"))?;
        let modified = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        snapshot.insert(rel, (metadata.len(), modified));
    }
    Ok(snapshot)
}

fn notes_watch_status(cfg: &mw_core::config::Config) -> Result<()> {
    let (pid_path, log_path) = notes_watch_paths(cfg)?;
    let Some(pid) = read_pid_file(&pid_path)? else {
        println!("notes watch: stopped");
        println!("pid: {}", pid_path.display());
        println!("log: {}", log_path.display());
        return Ok(());
    };
    let running = process_running(pid);
    println!(
        "notes watch: {} (pid {pid})",
        if running { "running" } else { "stale pid" }
    );
    println!("pid: {}", pid_path.display());
    println!("log: {}", log_path.display());
    Ok(())
}

fn spawn_notes_watch_daemon(
    cfg: &mw_core::config::Config,
    format: bool,
    interval: Duration,
) -> Result<()> {
    let (pid_path, log_path) = notes_watch_paths(cfg)?;
    if let Some(pid) = read_pid_file(&pid_path)? {
        if process_running(pid) {
            bail!("notes watch is already running with pid {pid}");
        }
        let _ = fs::remove_file(&pid_path);
    }
    if let Some(parent) = log_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create watch state directory {}", parent.display()))?;
    }
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("open watch log {}", log_path.display()))?;
    let log_err = log.try_clone().context("clone watch log handle")?;
    let mut command = ProcessCommand::new(std::env::current_exe().context("current executable")?);
    command
        .arg("notes")
        .arg("watch")
        .arg("--foreground-worker")
        .arg("--interval")
        .arg(interval.as_secs().to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err));
    if format {
        command.arg("--format");
    }
    let child = command.spawn().context("spawn notes watch daemon")?;
    fs::write(&pid_path, child.id().to_string())
        .with_context(|| format!("write pid file {}", pid_path.display()))?;
    println!("notes watch started with pid {}", child.id());
    println!("pid: {}", pid_path.display());
    println!("log: {}", log_path.display());
    Ok(())
}

fn stop_notes_watch_daemon(cfg: &mw_core::config::Config) -> Result<()> {
    let (pid_path, _) = notes_watch_paths(cfg)?;
    let Some(pid) = read_pid_file(&pid_path)? else {
        println!("notes watch is not running");
        return Ok(());
    };
    if process_running(pid) {
        terminate_process(pid).with_context(|| format!("stop notes watch pid {pid}"))?;
        println!("stopped notes watch pid {pid}");
    } else {
        println!("removed stale notes watch pid {pid}");
    }
    let _ = fs::remove_file(pid_path);
    Ok(())
}

fn notes_watch_paths(cfg: &mw_core::config::Config) -> Result<(PathBuf, PathBuf)> {
    let db_path = Path::new(&cfg.db_path);
    let state_dir = db_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    fs::create_dir_all(&state_dir)
        .with_context(|| format!("create watch state directory {}", state_dir.display()))?;
    Ok((state_dir.join("watch.pid"), state_dir.join("watch.log")))
}

fn read_pid_file(path: &Path) -> Result<Option<u32>> {
    if !path.exists() {
        return Ok(None);
    }
    let raw = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let pid = raw
        .trim()
        .parse::<u32>()
        .with_context(|| format!("parse pid file {}", path.display()))?;
    Ok(Some(pid))
}

#[cfg(unix)]
fn process_running(pid: u32) -> bool {
    ProcessCommand::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(not(unix))]
fn process_running(_pid: u32) -> bool {
    false
}

#[cfg(unix)]
fn terminate_process(pid: u32) -> Result<()> {
    let status = ProcessCommand::new("kill")
        .arg(pid.to_string())
        .status()
        .context("run kill")?;
    if !status.success() {
        bail!("kill exited with status {status}");
    }
    Ok(())
}

#[cfg(not(unix))]
fn terminate_process(_pid: u32) -> Result<()> {
    bail!("stopping background watch is not supported on this platform yet")
}

fn collect_note_issues(
    root: &Path,
    db: &mw_db::NoteDb,
    include_warn: bool,
) -> Result<Vec<NoteIssue>> {
    let registry = mw_notes::build_registry(root).context("scan notes on disk")?;
    let mut issues = Vec::new();
    let mut seen = BTreeSet::new();

    let mut add = |issue: NoteIssue| {
        let key = format!("{}\0{}\0{}", issue.path, issue.reason, issue.source);
        if issue.path.trim().is_empty() || issue.reason.trim().is_empty() || seen.contains(&key) {
            return;
        }
        seen.insert(key);
        issues.push(issue);
    };

    for path in registry.missing_hub {
        add(NoteIssue {
            path,
            uid: String::new(),
            reason: "MISSING_HUB_ID".to_string(),
            severity: "ERROR".to_string(),
            source: "filesystem".to_string(),
        });
    }
    for duplicate in registry.duplicates {
        for path in duplicate.paths {
            add(NoteIssue {
                path,
                uid: duplicate.id.clone(),
                reason: "DUPLICATE_ID".to_string(),
                severity: "ERROR".to_string(),
                source: "filesystem".to_string(),
            });
        }
    }

    for conflict in db.list_registry_conflicts()? {
        let severity = registry_conflict_severity(&conflict.reason).to_string();
        if !include_warn && severity != "ERROR" {
            continue;
        }
        add(NoteIssue {
            path: conflict.path,
            uid: conflict.uid.unwrap_or_default(),
            reason: conflict.reason,
            severity,
            source: "registry".to_string(),
        });
    }

    issues.sort_by(|a, b| a.path.cmp(&b.path).then(a.reason.cmp(&b.reason)));
    Ok(issues)
}

fn notes_issues_cache_path(root: &Path) -> std::path::PathBuf {
    root.join(".mw").join("cache").join("notes-issues.json")
}

fn write_notes_issues_cache(root: &Path, payload: &NotesIssuesPayload) -> Result<()> {
    let path = notes_issues_cache_path(root);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create cache directory {}", parent.display()))?;
    }
    let json = serde_json::to_string_pretty(payload)?;
    fs::write(&path, json).with_context(|| format!("write {}", path.display()))
}

fn read_notes_issues_cache(root: &Path) -> Result<NotesIssuesPayload> {
    let path = notes_issues_cache_path(root);
    let data = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    serde_json::from_str(&data).with_context(|| format!("parse {}", path.display()))
}

fn unix_timestamp_string() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs().to_string())
        .unwrap_or_else(|_| "0".to_string())
}

fn registry_conflict_severity(reason: &str) -> &'static str {
    match reason.trim() {
        "MISSING_HUB_ID" | "DUPLICATE_ID" => "ERROR",
        _ => "WARN",
    }
}

fn finish_validation(has_error: bool) -> Result<()> {
    if has_error {
        bail!("❌ Validation failed");
    }
    println!("✅ Validation passed.");
    Ok(())
}

fn register_notes_command() -> Result<()> {
    let cfg = config::load()?;
    let stats = register_notes(&cfg)?;
    println!(
        "✅ Registry updated: {} registered, {} conflict(s)",
        stats.registered, stats.conflicts
    );
    Ok(())
}

fn register_notes(cfg: &mw_core::config::Config) -> Result<RegistryStats> {
    let root = Path::new(&cfg.notes_dir);
    if !root.is_dir() {
        bail!("notes directory missing: {}", cfg.notes_dir);
    }

    let mut db = mw_db::NoteDb::open(&cfg.db_path, Some(&cfg.notes_schema_path))?;
    let result = mw_notes::build_registry(root).context("build registry")?;

    let mut entries = Vec::new();
    let mut conflicts = Vec::new();

    for rel in &result.missing_hub {
        conflicts.push(mw_db::RegistryConflict {
            note_id: db.note_id_by_path(rel)?,
            uid: None,
            path: rel.clone(),
            is_hub: true,
            reason: "MISSING_HUB_ID".to_string(),
        });
    }

    for duplicate in &result.duplicates {
        for rel in &duplicate.paths {
            conflicts.push(mw_db::RegistryConflict {
                note_id: db.note_id_by_path(rel)?,
                uid: Some(duplicate.id.clone()),
                path: rel.clone(),
                is_hub: mw_notes::is_hub_note_path(rel),
                reason: "DUPLICATE_ID".to_string(),
            });
        }
    }

    for entry in result.registry.entries.values() {
        let note_id = db.note_id_by_path(&entry.path)?;
        let is_hub = mw_notes::is_hub_note_path(&entry.path);
        if note_id.is_none() {
            conflicts.push(mw_db::RegistryConflict {
                note_id: None,
                uid: Some(entry.id.clone()),
                path: entry.path.clone(),
                is_hub,
                reason: "NOTE_NOT_IN_DB".to_string(),
            });
            continue;
        }
        entries.push(mw_db::RegisteredNoteId {
            note_id,
            uid: entry.id.clone(),
            path: entry.path.clone(),
            is_hub,
        });
    }

    db.replace_registry(&entries, &conflicts)?;
    let blocking_conflicts = conflicts
        .iter()
        .filter(|conflict| matches!(conflict.reason.as_str(), "MISSING_HUB_ID" | "DUPLICATE_ID"))
        .count();
    Ok(RegistryStats {
        registered: entries.len(),
        conflicts: conflicts.len(),
        blocking_conflicts,
    })
}

fn ingest_notes_command(prune: bool) -> Result<()> {
    let cfg = config::load()?;
    let stats = ingest_notes(&cfg, prune)?;
    println!("✅ Pruned {} notes", stats.pruned);
    println!("✅ ingested {} notes", stats.ingested);
    Ok(())
}

fn ingest_notes(cfg: &mw_core::config::Config, prune: bool) -> Result<IngestStats> {
    let root = Path::new(&cfg.notes_dir);
    if !root.is_dir() {
        bail!("notes directory missing: {}", cfg.notes_dir);
    }

    let mut db = mw_db::NoteDb::open(&cfg.db_path, Some(&cfg.notes_schema_path))?;
    let markdown_files = collect_markdown_files(root)?;
    let mut disk_paths = BTreeSet::new();
    let mut count = 0usize;

    for path in markdown_files {
        let rel = relative_slash_path(root, &path)?;
        if rel.starts_with(".git/") {
            continue;
        }
        disk_paths.insert(rel.clone());

        let content = fs::read_to_string(&path).with_context(|| format!("read {rel}"))?;
        let parsed = mw_notes::parse_note_with_context(
            &content,
            &ParseContext {
                source_rel_path: rel.clone(),
                notes_root_abs: cfg.notes_dir.clone(),
            },
        );
        db.upsert_parsed_note(&rel, &parsed)
            .with_context(|| format!("upsert {rel}"))?;
        count += 1;
    }

    let mut pruned = 0usize;
    if prune {
        for path in db.all_note_paths()? {
            if !disk_paths.contains(&path) {
                db.delete_note_by_path(&path)
                    .with_context(|| format!("prune {path}"))?;
                pruned += 1;
            }
        }
    }

    Ok(IngestStats {
        ingested: count,
        pruned,
    })
}

fn collect_markdown_files(root: &Path) -> Result<Vec<std::path::PathBuf>> {
    let mut out = Vec::new();
    collect_markdown_files_into(root, &mut out)?;
    out.sort();
    Ok(out)
}

fn collect_markdown_files_into(dir: &Path, out: &mut Vec<std::path::PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("read directory {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            if entry.file_name() == ".git" {
                continue;
            }
            collect_markdown_files_into(&path, out)?;
            continue;
        }
        if file_type.is_file()
            && path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
        {
            out.push(path);
        }
    }
    Ok(())
}

fn relative_slash_path(root: &Path, path: &Path) -> Result<String> {
    let rel = path
        .strip_prefix(root)
        .with_context(|| format!("make {} relative to {}", path.display(), root.display()))?;
    Ok(rel.to_string_lossy().replace('\\', "/"))
}

fn db_command(command: DbCommand) -> Result<()> {
    let cfg = config::load()?;
    match command {
        DbCommand::Init => {
            let report = mw_db::initialize_from_config(&cfg)?;
            println!("✅ SQLite databases initialized");
            println!("notes:    {}", report.notes_db_path);
            println!("commands: {}", report.commands_db_path);
        }
        DbCommand::Check => {
            mw_db::validate_from_config(&cfg)?;
            println!("✅ SQLite databases are ready");
            println!("notes:    {}", cfg.db_path);
            println!("commands: {}", cfg.commands_db_path);
        }
    }
    Ok(())
}

fn init_command(
    config_path: Option<String>,
    notes_dir: Option<String>,
    db_path: Option<String>,
    inbox_path: Option<String>,
    force: bool,
) -> Result<()> {
    let cfg = config::init(InitOptions {
        config_path,
        notes_dir,
        db_path,
        inbox_path,
        force,
    })?;

    println!("✅ MindWeaver initialized");
    println!("config: {}", cfg.config_path);
    println!("notes:  {}", cfg.notes_dir);
    println!("db:     {}", cfg.db_path);
    println!();
    println!("Next steps:");
    println!("  1. Add markdown notes under {}", cfg.notes_dir);
    println!("  2. Run `mw doctor`");
    println!("  3. Run `mw notes ingest` when ready");
    Ok(())
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct ConfigJson {
    schema_version: &'static str,
    notes_dir: PathBuf,
    inbox_path: PathBuf,
    dashboard_path: PathBuf,
}

fn config_command(command: ConfigCommand) -> Result<()> {
    match command {
        ConfigCommand::Path => {
            println!("{}", config::active_config_path());
            Ok(())
        }
        ConfigCommand::Show => {
            let cfg = config::load()?;
            print!("{}", config::format_config(&cfg));
            Ok(())
        }
        ConfigCommand::Json => {
            let cfg = config::load()?;
            let cwd = std::env::current_dir().context("resolve current directory")?;
            write_json(&ConfigJson {
                schema_version: "1",
                notes_dir: cwd.join(&cfg.notes_dir),
                inbox_path: cwd.join(&cfg.inbox_path),
                dashboard_path: cwd.join(&cfg.dashboard_path),
            })
        }
    }
}

fn doctor_command() -> Result<()> {
    let loaded = config::load();
    let (cfg, load_err) = match loaded {
        Ok(cfg) => (cfg, None),
        Err(err) => {
            let mut cfg = config::Config::default();
            cfg.config_path = config::active_config_path();
            (cfg, Some(err))
        }
    };

    let checks = config::doctor(cfg, load_err.as_ref());
    let mut failed = false;
    for check in checks {
        if check.status == CheckStatus::Fail {
            failed = true;
        }
        println!(
            "{} {:<20} {}",
            status_label(check.status),
            format!("{}:", check.name),
            check.message
        );
    }
    if failed {
        bail!("MindWeaver doctor found blocking issues");
    }
    Ok(())
}

fn status_label(status: CheckStatus) -> &'static str {
    match status {
        CheckStatus::Ok => "✅",
        CheckStatus::Warn => "⚠️ ",
        CheckStatus::Fail => "❌",
    }
}
