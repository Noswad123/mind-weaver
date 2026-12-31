# MindWeaver

![Mind Weaver](img/mind-weaver.png)

## What is MindWeaver?
MindWeaver is a local-first notes system that:
- Syncs structured notes into a SQLite database
- Enables querying and tagging
- Visualizes relationships between notes (not implemented yet)

## CLI Overview

MindWeaver is currently being ported from Go to Rust. The root workspace now
contains the Rust implementation, while the previous Go implementation remains
available under `legacy/go` as a buildable fallback.

Build/check the Rust workspace:

```bash
cargo check --workspace
cargo run -p mw -- version
cargo run -p mw -- version --short
cargo run -p mw -- init --notes-dir ~/Notes
cargo run -p mw -- doctor
cargo run -p mw -- config show
cargo run -p mw -- db init
cargo run -p mw -- db check
cargo run -p mw -- notes sync
cargo run -p mw -- notes format --all
cargo run -p mw -- notes ingest --prune
cargo run -p mw -- notes register
cargo run -p mw -- notes validate
cargo run -p mw -- notes validate-registry
cargo run -p mw -- notes get --search dataclass
cargo run -p mw -- query notes
cargo run -p mw -- query registry
cargo run -p mw -- query domains
cargo run -p mw -- query todos
cargo run -p mw -- todos sync
cargo run -p mw -- todos snapshot --json
cargo run -p mw -- todos add "Call dentist" --json
cargo run -p mw -- todos toggle --id '<todo-id>' --expected-revision '<observed-sourceRevision>'
cargo run -p mw -- todos inspect --id '<todo-id>'
cargo run -p mw -- todos update --id '<todo-id>' --expected-revision '<observed-sourceRevision>' --priority p1 --due 2026-08-01
cargo run -p mw -- todos migrate plan --json
cargo run -p mw -- query recipes
cargo run -p mw -- query ingredients
cargo run -p mw -- query graph --search dataclass --depth 1
cargo run -p mw -- notes graph --search dataclass
cargo run -p mw -- tui notes
cargo run -p mw -- tui todos
cargo run -p mw -- tui
```

Run the legacy Go CLI while porting:

```bash
cd legacy/go
go run ./cmd/mw --help
```

See `PORTING_CHECKLIST.md` for the active migration checklist.

Rust `mw notes sync` runs the local notes pipeline: format, ingest, register,
and registry validation.

Running `mw` with no subcommand launches the TUI. Use `mw tui notes` or
`mw tui todos` to open a specific workspace tab.

### Install From Source

Install the current Rust release into a scoped development root, separate from
Arcana-managed commands:

```bash
cargo install --path crates/mw --root "$HOME/.local/libexec/arcana-dev/mw" --force --locked --target-dir target
```

The binary is `~/.local/libexec/arcana-dev/mw/bin/mw`. Alternatively, `make install`
builds and installs the debug binary to the same directory. Override that destination
with `make install INSTALL_DIR="/your/dev/bin"` (an environment `INSTALL_DIR` is also
honored). These commands do not add the development directory to `PATH`; use the
full binary path to select it explicitly.

### Homebrew tap transition

The canonical tap is `Noswad123/arcana` (`homebrew-arcana` on GitHub).
New installations can use
`brew install --HEAD Noswad123/arcana/mw` for upstream `main`.
Existing users of `Noswad123/jamal-arcana` must follow the tap's rename procedure
before adding the destination tap; pre-tapping it can prevent automatic migration.
The repository rename does not migrate installed packages by itself.
The current Homebrew formula builds Rust, not the legacy Go CLI.

### Legacy Go install

The Go CLI is not a compatible fallback for migrated task sources. Its local
installer is isolated from the Rust development binary:

```bash
make -C legacy/go build install
```

This defaults to `~/.local/libexec/arcana-dev/mw-legacy/bin/mw`; explicit `PREFIX`
and `INSTALL_DIR` overrides remain supported. The commands below are legacy Go
installation options, not instructions for installing the current Rust CLI.

Install the legacy Go CLI from source with:

```bash
go install github.com/Noswad123/mind-weaver/cmd/mw@latest
```

For local development from a checkout:

```bash
go build -o ./bin/mw ./cmd/mw
./bin/mw --help
```

If newer query commands are missing, verify that your shell is using the updated
binary:

```bash
which mw
mw query help
```

```bash For full CLI details
mw -help
```

See also: `docs/cli.md`

For the current domain/projection architecture and future direction, see
`docs/projections.md`.

### Core Workflows

```bash Initialize a local config
mw init --notes-dir ~/Notes
mw doctor
mw config show
```

``` bash Ingest and register notes into the database
mw notes sync
# shortcut: mw seal
# nested alias: mw notes seal
```

```bash Query notes
mw query notes --uid dataclass
```

```bash Query available domains and projections
mw query domains
mw query todos
mw query projection recipe
mw query ingredients
```

```bash Query glossary notes by category
mw query notes --domain glossary --category biology
```

```bash Query abbreviation index notes
mw query notes --domain abbreviation-index
```

```bash Query vocabulary index notes
mw query notes --domain vocabulary-index
```

```bash Retrieve Notes
mw notes get --search "dataclass"
# shortcut: mw get --search "dataclass" or mw summon --search "dataclass"
```

```bash Watch Mode
mw notes watch
mw notes watch --fg
mw notes watch --status
mw notes watch --stop
```

Watch mode runs in the background by default. `--fg` stops any background watcher
and runs the watcher in the foreground. It polls Markdown files and refreshes the
local projection after changes with `ingest --prune → register → validate-registry`.
Add `--format` if you want the watcher to run formatting as part of that refresh
pipeline.

### Local task workflow

**Historical source-vocabulary cutover — 2026-10-30:** The Rust CLI, Neovim integration,
and reviewed real-source migration were deployed. The migration changed 12 sources
plus the dashboard; the subsequent default plan proposed zero changes with no blockers.
Rust supports canonical `domains: [task]`
sources, configured-Inbox capture, explicit completion/reopening, and backed-up migration tooling. Active
sources still require `task_active: true`; domain membership alone is insufficient.
Use `## Todo` with `### Do Now`, `### Inbox`, and `### Blocked`. Only Do Now projects
onto the dashboard. This historical record does not imply live clean-dashboard
conversion or deployment of sidecar-aware editor clients. Legacy active domains/headings are rejected with migration
guidance, not supported as runtime aliases. Six backed-up preparatory repairs preceded
the successful cutover. Neovim capture is one prompt without metadata; Done/Reopen
pickers carry observed revisions. Mappings: `<leader>nc` capture, `<leader>nx` done,
`<leader>nr` review, `<leader>na` archive. Done/Reopen success only notifies; errors
and conflicts retain raw output. Completion never auto-archives.

```sh
mw todos add "Call dentist" --capture-id 0123456789abcdef0123456789abcdef --json
mw todos snapshot --json
mw todos migrate plan --json > reviewed-task-migration.json
# Review replacements and resolve every blocker before committing:
mw todos migrate commit --plan - < reviewed-task-migration.json
```

Capture uses configured `inbox_path` / `INBOX_PATH` (`MW_INBOX_PATH` takes
precedence), under the notes root. Parents must exist; a missing/empty source gets
a canonical scaffold. Existing sources must already be active with unique canonical
sections. Same capture ID, literal title, and destination retries do not duplicate;
different IDs allow identical titles. Managed history under the notes root blocks
archived IDs, but external ledgers are not checked and deleting history loses receipts.

These operations do not sync the database. Dashboard preflight and stale-edit
checks remain mandatory: resolve pending edits with a compatible old engine before
cutover, rather than silently discarding them. Migration backs up to
`.mw/task-migration-*`, writes guarded sources, then projects last; partial failures
are not an atomic rollback. See [API, data flow, and edge cases](docs/cli.md#local-task-workflow).
For an unversioned generated dashboard, `migrate plan --bootstrap-legacy-dashboard`
offers a source-checked upgrade: every existing row must match exactly, including
checkbox state. This is only for genuinely unversioned dashboards without a
sidecar or `mw_dashboard_generation`; it cannot adopt checkboxes after a clean
dashboard loses its manifest. It publishes checked inline V1 state, not an
implicit clean-format conversion, and never discards edits.

The cutover snapshot contained 11 tasks (7 Do Now, 4 Inbox), none completed or stably
identified; migration does not assign existing task IDs. Its real review sync passed.
Global `notes validate --all` still fails on a pre-existing duplicate
`work-reinvention-pm-enablement` ID; this is **not** an all-validation-passed result.
No broad ingestion, database refresh, or registry rewrite ran; DB-cached note queries
may retain old metadata until a deliberate refresh. See the roadmap's
[cutover record and coordinated rollback guidance](docs/todo-workflow-roadmap.md#completed-local-cutover-2026-10-30).

#### Clean dashboard and portable baseline

New absent dashboards default to ordinary Markdown with no inline protocol
comments, plus essential adjacent `.dashboard.md.mw.json` synchronization state.
Track and transport **both files together** in Git; the manifest is not a cache
that can safely be reconstructed while checkbox intent is pending. The reserved
YAML `mw_dashboard_generation` token binds the pair before checkbox reads; other
frontmatter is editable. Existing inline dashboards stay inline until explicit
conversion. Building, installing, or publishing a binary never migrates live notes.

Start with `mw todos dashboard plan --json` for a read-only preview. Inline
conversion commit requires explicit external-V1 archive review confirmation via
`plan --external-v1-archives-reviewed`, optionally with repeated `--archive-path
PATH` observations. Complete historical external V1 operations first. Root-managed
archives are checked automatically; arbitrary unlisted external destinations
cannot be discovered. Use an updated CLI with those review switches, save the
successful plan to a user-selected disk-backed file, and review it before
`mw todos dashboard commit --plan - < /absolute/path/to/approved-plan.json`.
Keep the returned backup evidence; notes `.mw` is currently ignored.

Checked checkbox writeback remains one-source bounded. Duplicate visible rows
may render but pending changes in a duplicate group are rejected until sources
are disambiguated. Missing/mismatched manifests fail closed, not silent baseline
adoption. Canonical absolute root/dashboard bindings allow same-path clones;
different-path relocation requires reconciling intent and an explicit backed-up
reset. Per-file atomic replacement is not a multi-file transaction or external
editor compare-and-swap. Root-local `.mw/publication.json` plus adjacent publication
intent support exact-state recovery via `mw todos dashboard recover --json`, with
the original `--archive-path PATH` for an external archive journal. Preserve unknown
external edits; do not blindly retry, remove intent, or steal locks.

Coordinate engine, watcher, and client rollout before conversion: arbitrary old
binaries can still overwrite clean state through explicit discard. See the
[sidecar guide](docs/dashboard-sidecar.md) for reviewed backup/recovery examples
and the [format CLI contract](docs/cli.md#dashboard-formats-and-conversion).

Completion and logging are separate. Recommend an explicit daily review action to
select completed tasks for checked archival; there is **no automatic archive** and
bare `mw todos archive` is unsupported. Use an explicit managed ledger path:

```sh
mw todos archive plan --id '<completed-id>' --expected-revision '<observed-sourceRevision>' --archive-path ./life-log.md --json > reviewed-archive.json
mw todos archive commit --plan - < reviewed-archive.json
```

Review plans before commit; partial failures require checked inspect/recover, not
blind retries. Inline dashboards retain the frozen V1 workflow and historical
ledgers; clean dashboards require a distinct V2 ledger, not rewriting V1 history.
V2 uses copy/completed receipt phases and strict publication/inspection recovery.
Clients must version-dispatch plans, inspections, and results, including nested
operations; older Neovim V1 adapters require an update before clean-format archive
use. Adapter deployment is coordinated separately, not claimed here. See the
[checked archive contract](docs/cli.md#checked-archive).
`mw todos done --id ID --expected-revision HASH [--json]` and analogous `reopen`
set completion explicitly without automatic archival. Already-matching state is a
no-write success only after revision and dashboard checks. As with toggle/update,
use the revision actually observed in snapshot/inspect, not a newer revision fetched
for a blind retry.

Hive cutover, Google Tasks/Calendar routing, Android delivery, and native widgets
remain planned, not delivered by this local slice. See the
[workflow roadmap](docs/todo-workflow-roadmap.md) for review recommendations and next steps.

```bash Visualize Graph
mw notes graph
# shortcut: mw graph or mw loom
```

Note workflow shortcuts:

- `mw seal` → `mw notes sync`
- `mw get` / `mw summon` → `mw notes get`
- `mw ingest` / `mw banish` → `mw notes ingest`
- `mw format` / `mw meld` → `mw notes format`
- `mw register`, `mw validate`, `mw validate-registry`, `mw graph` / `mw loom`

Top-level `mw sync` is not supported by the Rust CLI. Use `mw seal` for the
local notes pipeline; Hive Sync remains parked as optional app-suite work.

## Domain note types

MindWeaver supports multiple note shapes through domain schemas in
`legacy/go/internal/schema/templates/*.yaml` (embedded in the Rust engine).

- `glossary`: richer definition-oriented notes with deeper explanation and links.
- `abbreviation-index`: scan-first abbreviation/acronym lists, usually grouped by letter.
- `vocabulary-index`: language-learning vocabulary/phrase banks, usually grouped by topic or letter.
- `recipe`: culinary recipe notes with extracted recipe/ingredient projections.
- `ticket`: one note per cross-app planning ticket, separate from the `task`
  dashboard workflow. See [ticket conventions and validation limits](docs/cli.md#ticket-notes).

Run **`mw tickets archive`** to archive all dated `done`, `completed`, or `closed`
tickets, preserving identity and repairing supported incoming/outgoing links.
Tickets are routed by their explicit `completed_at: YYYY-MM-DD` year; missing or
invalid dates are reported as skips, never guessed. Already archived records stay
put. The default destination root is `introspection/life-log`, configurable with
`ticket_archive_root` or a one-off `--archive-root` option. Missing destination
folders are created as needed. `--json` returns a summary instead of human output.
Safety checks, backups, batching, and safe interruption resumption are internal;
there are no public staging or recovery subcommands. See
[ticket archival](docs/cli.md#ticket-archival) for limits and source-build selection.

Domains can also be composed. Prefer structural domains for shape and scope
domains only where they add useful distinction:

```yaml
domains: [recipe]
domains: [glossary, aviation]
domains: [vocabulary, japanese]
domains: [protocol, biology, mrna]
```

### Projections

Projections are structured SQLite-backed views extracted from Markdown notes and
exposed as JSON commands. Markdown remains the source of truth; SQLite is the
derived projection/cache.

Current projection-oriented commands include:

```bash
mw query todos
mw query recipes
mw query projection recipe
mw query ingredients
mw query ingredients --mentions
```

Projection scope filtering accepts repeated or comma-separated domains:

```bash
mw query projection recipe --scope some-domain
mw query projection recipe --scope domain-a,domain-b
mw query projection recipe --scope domain-a --scope domain-b
```

For current purposes, `recipe` means culinary recipe, so recipe notes use
`domains: [recipe]` and do not need a redundant `cooking` scope domain.

### Glossary category behavior

For `glossary`, the category is derived from the immediate parent folder.

- `autodactyl/computer-science/software/ai/glossary.md` => category `ai`

Use category filtering with:

```bash
mw query notes --domain glossary --category ai
```

### Domain validation

```bash
mw notes validate --all
mw notes validate-registry
mw notes issues

mw notes validate --domain glossary
mw notes validate --domain abbreviation-index
mw notes validate --domain vocabulary-index
```

### Conflict triage workflow

Use `mw notes issues` to triage blocking note ID conflicts and registry issues
quickly. The legacy `mw notes fix` fuzzy/editor workflow is intentionally not
part of the Rust CLI.

```bash
# scan current issues and cache results
mw notes issues

# print JSON payload for editor automation/integration
mw notes issues --json

# reuse the last cached conflict set
mw notes issues --cached
```

`mw notes issues` cache path:

- `<NOTES_DIR>/.mw/cache/notes-issues.json`

## Configuration

MindWeaver uses XDG config/data paths by default:

- `${XDG_CONFIG_HOME:-~/.config}/mind-weaver/config.toml`
- `${XDG_DATA_HOME:-~/.local/share}/mind-weaver/mind-weaver.db`

SQLite schemas are embedded in the binary, so a released `mw` does not need a
checked-out repository or local `db/schema.sql` file to initialize its database.

Create a starter config with:

```bash
mw init --notes-dir ~/Notes
```

Compatibility environment overrides are still supported:

- `NOTES_DIR`
- `NOTES_DB_PATH`
- `COMMANDS_DB_PATH`
- `INBOX_PATH` or `MW_INBOX_PATH`
- `SCHEMA_PATH` or `NOTES_SCHEMA_PATH` for development schema overrides
- `DASHBOARD_PATH`

Neorg integration is no longer supported; MindWeaver targets Markdown notes.

Optional Hive Mind settings can also live in `config.toml`:

```toml
[hive_sync]
enabled = false
endpoint = "http://127.0.0.1:8080"
device_id = ""
device_name = ""
app_version = "mw-dev"
token_from_keychain = false
token_keychain_service = "mw/hive-sync"
conflicts_dir = "~/.local/share/mind-weaver/conflicts"

[hive_pwa]
enabled = false
url = ""
api_url = ""
```

CLI flags and `HIVE_SYNC_*` / `HIVE_PWA_*` environment variables still override
config values for one-off runs.

## Optional Hive Mind components

The Hive Mind implementation is still bundled with this repository as optional,
experimental sync/API/mobile code around MindWeaver. Its docs now live in the
separate `/Users/jdawson/Projects/hive-mind` project. Hive should be treated as
a separate companion, not as required functionality for the local Markdown notes
CLI.

Hive Sync is currently parked while the Rust port focuses on remaining non-Hive
Go features.

- `legacy/go/cmd/hiveSyncAPI`: optional sync API server.
- `apps/hive-pwa`: optional PWA client.
- Long-term command/binary name: `hive`.
- Rust `mw` does not expose top-level `mw sync`; local notes use `mw notes sync`
  or `mw seal` instead. Hive Sync is parked while the Rust port remains focused
  on local notes workflows.

You do not need Hive Mind, Cloud Run, Firebase, or Postgres to use the local
`mw` notes CLI.

The current Hive capability boundary and resume notes now live in the separate
local project:

- `/Users/jdawson/Projects/hive-mind/plan.md`

## Hive Sync Progress

Current implementation status and next steps for Hive Mind sync work are tracked in:

- `/Users/jdawson/Projects/hive-mind/docs/hive-sync-progress.md`

## License

MIT. See `LICENSE`.

## Phase 2 PWA Scaffold

Initial mobile PWA scaffolding now lives in:

- `apps/hive-pwa/`
