# Checked ticket archive — implementation contract

Status: implemented and tested on disposable vaults; not installed. No live vault
relocation or completion-date backfill has been performed.
Ticket archival is a one-note-per-ticket move, not the checkbox-task archive ledger.
Do not change todo archive V1 or reinterpret its receipts.

## User contract

The only public archival action is `mw tickets archive [--archive-root PATH] [--json]`.
There is no public plan, commit, inspect, recover, dry-run, approval file, or required
ticket selector. The user's command authorizes archiving all eligible closed work.
Internal staging/backup/inspection structures remain implementation safeguards,
not a workflow the user must operate.

- Add `ticket_archive_root` to core config, default `introspection/life-log`, with
  optional `MW_TICKET_ARCHIVE_ROOT` and one-off `--archive-root` override. This is
  relative to the configured notes root; never write machine configuration here.
- Discover all ticket notes with `done`, `completed`, or `closed` status
  (case-insensitive after trimming, preserving original bytes). Do not include
  cancelled work implicitly. Ignore already archived `yYYYY/completed-tickets`
  records during selection, but retain them in namespace/link analysis.
- Dates remain explicit: skip undated/invalid-date closed tickets with a clear
  concise reason; archive eligible tickets without guessing historical dates.
  Missing explicit IDs, mixed task sources and structural sources are also reported
  as skipped; ambiguous identities, unsafe metadata, path/link conflicts are fatal.
- Freeze the initial eligible set; simulate all <=32-ticket batches in memory
  against evolving snapshots before fresh note writes. Later collisions must not
  be discovered only after the first batch has archived. Execution uses fresh
  canonical images and existing checked publication guards.
- Missing archive-root directories are planned internally and safely created along
  with years/collections; refuse file/symlink prefixes before fresh publication.
  No eligible work and no interrupted work means no directories/locks/journals.
- Validate pending operations before fresh work; resume verified known steps
  internally. Conflicts stop the command without adopting unfamiliar file images.
  Completed history is classified by immutable completion proof, not current hub
  postimages or mutable flags; later archives legitimately change shared hubs.
- Acquire shared locks once for an active run and use private locked helpers;
  do not deadlock by recursively calling lock-taking wrappers. Preserve legacy
  private receipt decoding and proof boundaries.
- Human-readable summary by default. `--json` emits summary metadata only, never
  source images, internal plans or inspections. Public types:
  `ArchiveSkip { ticket_id: Option<String>, path: String, reason: String }`,
  `ArchiveAllResult { version: u32, archived: Vec<TicketMove>, skipped: Vec<ArchiveSkip>,
  resumed_operations: usize, index_refresh_required: bool }`.
  Public library action: `archive_all(&ArchiveContext, archive_root: &str)`.
- Internal faults/conflicts explain what stopped and advise resolving the reported
  conflict and rerunning `mw tickets archive`; never suggest removed commands.
- Keep date provenance, modes/IDs/statuses, link repair, journals, no-overwrite,
  original-removal-last and current no-DB/no-format/no-dashboard policies.

The remaining sections describe internal implementation mechanics, not additional
commands or files the user must operate.

## Scope

- Archive only uniquely identified `domains: [ticket]` terminal-status
  notes with an explicit, valid Gregorian `completed_at: YYYY-MM-DD` (years
  0001..9999). No timestamp/timezone inference, mtime/current-date fallback, automatic
  completion, or automatic backdating. Ordinary tickets may omit the date; archival
  may not. Preserve original metadata bytes, ID, status, apps, parent, depends_on.
- The effective archive root is notes-root-relative and must name or safely create
  an ordinary directory beneath the configured root. No personal absolute path hardcoded into
  the engine. Destination: `<archive-root>/yYYYY/completed-tickets/<source-basename>`.
- Internal batches contain at most 32 tickets, but a run processes the whole
  initial eligible set. Refuse relevant ID ambiguity, actual case-folded destination
  collisions, occupied destinations, traversal and unsafe filesystem aliases.
  Identical basenames in different completion years are not collisions. Structural
  and mixed task sources are skipped; true archived collections are excluded.
- Select the nearest existing ancestor `hub.md` for project context; fail if none.
  Create missing year/collection hubs as checked writes, preserving existing hub
  IDs and authored content. New year ID `Y<year>` and collection ID
  `completed-tickets-<year>` must be unique in the snapshot; refuse collisions.
- Evidence/assets remain in their projects. Rebase note links to them; don't move
  assets or edit shell commands/code examples to disguise a relocation.
- No SQLite refresh, formatting, todo/dashboard writeback or watcher/service actions.
  Discovery and simulation are read-only; there is no public preview workflow.
  Report index refresh requirements in the result.
- Managed todo ledger documents stay opaque. Refuse edits to configured dashboard
  or operational `task`/legacy task-index notes instead of corrupting their projection
  contracts. Ticket archives do not silently expand into daily-task mutation.

## Internal checked-engine seam (not user commands)

The existing pure derivation and checked transaction types below are private
implementation inputs/receipts. Their serialization remains bounded and strict;
there is no public JSON-input/file ceremony or automatic archive on marking Done.

`mw_notes::tickets` exposes one action and summary/context types:

```text
ArchiveContext { notes_root: String, protected_paths: Vec<String> }
ArchiveContext::new(notes_root: &Path, dashboard_path: &Path) -> Result<Self>
ArchiveSkip { ticket_id: Option<String>, path: String, reason: String }
ArchiveAllResult { version: u32, archived: Vec<TicketMove>, skipped: Vec<ArchiveSkip>,
                   resumed_operations: usize, index_refresh_required: bool }
archive_all(context: &ArchiveContext, archive_root: &str) -> Result<ArchiveAllResult>
```

Context comes from current engine config, never a caller-supplied transaction
image. Fresh writes and pending resumption bind the configured root/protected paths
to checked internal state. Completed histories are validated without reading old
recorded filesystem roots or demanding shared hubs retain their old postimages.

For implementation coordination, common types live in `tickets/types.rs`:

```text
FileImage { content: String, mode: u32 }
VaultSnapshot { notes: BTreeMap<String, FileImage>, directories: BTreeSet<String> }
NoteStamp { path: String, digest: String, mode: u32 }
TicketMove { ticket_id, completed_at, source, destination, project_hub: String }
FileChange { path: String, before: Option<FileImage>, after: Option<FileImage>, reasons: Vec<String> }
ArchivePlan { version: u32, operation_id: String, context: ArchiveContext,
              request: ArchiveRequest, inventory: Vec<NoteStamp>,
              inventory_directories: Vec<String>, moves: Vec<TicketMove>,
              directories: Vec<String>, changes: Vec<FileChange>, plan_digest: String }
```

JSON DTOs use snake_case and deny unknown fields at every level. Dates and paths
are strings; root-relative snapshot/change paths always use `/`. Digest spelling
is `sha256:<64 lowercase hex>`. Plan digest hashes deterministic JSON with its own
digest field cleared. Operation ID is 32 random lowercase hex; derive it without
creating files. Internal staging includes private before/after images; those stay
in protected backup/journal state and are never returned in CLI summaries.

Planner seam (pure, including recovery reconstruction):

`tickets::plan::build(context: &ArchiveContext, request: &ArchiveRequest,
operation_id: &str, snapshot: &VaultSnapshot) -> Result<ArchivePlan>`.

`storage/all.rs` coordinates discovery, whole-run simulation, pending evidence,
locking and evolving checked batches. Storage owns guarded filesystem publication
and journals; pure derivation owns metadata/navigation/link changes. This separation
keeps user-facing simplicity independent of data-protection checks.

Link seam:

`tickets::links::Namespace { note_ids: BTreeMap<String, Vec<String>>,
note_paths: BTreeSet<String> }` and
`tickets::links::rewrite(content: &str, source_before: &str, source_after: &str,
moves: &BTreeMap<String, String>, before: &Namespace, after: &Namespace) -> Result<String>`.

Here namespace IDs map literal explicit IDs to root-relative paths. Resolution
uses the original namespace and complete move map; shadow validation uses the full
planned namespace, including generated hub IDs/paths, before rendering a destination
against post-move paths. Context is confined to the vault; outside-root
or ambiguous affected path links fail closed. Absolute outside-root links and URLs
are unchanged. Do not guess `~` or filesystem-root paths from a pure helper; support
those only when the planner supplies a proven mapping or report an affected case.

Link namespaces mirror registry identity, including ordinary filename/directory
fallbacks and opaque ledger header IDs; README IDs are excluded. These fallback
identities never authorize ticket selection. Selected tickets and project hubs
still require explicit valid metadata IDs, and disagreement between strict YAML
identity and the current registry interpretation is refused before mutation.

## Lossless links and navigation

- Support destination-span repair for inline Markdown links/images, reference
  definition destinations, path wiki links/embeds, and existing root-relative
  `{:path:}[label]` / `[label]{:path:}` syntax. Preserve labels, aliases, titles,
  query/fragment suffixes, extension style, CRLF/BOM, and unrelated bytes.
- Skip frontmatter, fenced/indented/inline code, HTML comments, escaped examples,
  and legacy `@code` blocks. Unsupported/ambiguous potentially affected live syntax
  blocks fresh archival with a location/reason; do not silently claim complete repair.
- Bare unique-ID wiki references remain bytes unchanged only when pre/post path
  shadowing and case-fold ambiguity cannot change meaning. Do not convert existing
  path references into ID syntax or trust stale SQLite graph edges.
- URI percent decoding is specific to Markdown destinations. Wiki/root-custom
  percent spellings are literal, matching the existing consumers; unsupported
  grammar characters in new targets cause refusal, not invented URL/backslash escapes.
- Repair inbound links in all ordinary Markdown notes, including README files;
  rebase all supported relative outgoing links in moved tickets. Mutual selected
  ticket links use the complete move map, not sequential ad-hoc replacements.
- Add versioned managed navigation blocks, without replacing authored sections:
  project hub ↔ year hub ↔ completed-ticket collection ↔ archived ticket, plus
  archived ticket → original project hub. Existing links are retargeted in place;
  don't erase project/epic context just because a ticket completed.
- Use paired comment markers `<!-- mw-ticket-archive-navigation:v1 -->` and
  `<!-- /mw-ticket-archive-navigation:v1 -->`; actual Markdown links sit between
  them, not inside comments. Preserve other block entries and reject malformed,
  duplicate or unrecognizable managed blocks rather than overwriting them.

CommonMark context/source spans come from `pulldown-cmark` with default features
disabled. This dependency is intentional: the old graph extractor loses spans and
does not distinguish nested lists, reference titles, nested images, or code. The
archive editor remains separate from that existing graph parser. Navigation markers
must be recognized as live standalone comments, never fenced examples or a larger
comment; candidate append contexts are validated before publication.

## Checked transaction and recovery

Suggested bounds: 10,000 scanned Markdown files, 64 MiB total source text, 8 MiB
per file, 256 changed paths, 16 MiB serialized plan; fail before mutation on limits.
Internal transaction data is bounded at 16 MiB; internal inspections use a separate
32 MiB limit and reserve bookkeeping headroom before mutation. Neither is a public
CLI input/output. Copy-first
Markdown count/byte growth and filesystem-entry staging headroom are also checked
before mutation, so an initially valid vault cannot strand its own recovery by
temporarily retaining both ticket copies.
All paths/images/modes are checked; no replacing unknown destinations or symlink/
hardlink participants. Scan excludes `.git` and `.mw`; operation backup images use
non-Markdown extensions so generic note ingestion cannot invent duplicate IDs.

- Discovery and simulation are read-only: no mkdir, lock, journal, DB or format action.
- An active run takes a process-released ticket lock and cooperates with existing
  `.mw/todos.lock` mutations. Don't refactor task safety modules. Own stale
  compatibility-lock cleanup requires exclusive ticket-lock proof and a strict
  ticket-owned marker; never remove another todo operation's lock.
- Rewalk and rederive internal changes under lock, including inventory membership,
  before/after images and absence predicates. Changed/new/deleted in-scope notes
  cause refusal rather than adopting unverified images.
- Journal at `.mw/ticket-archive/<operation-id>/`, private directories/files,
  immutable pre/post `.bin` images, strict manifest and syncs. Publish/sync journal
  evidence before notes change. Initialize in the bounded private
  `.mw/ticket-archive-preparing` slot and atomically publish the complete journal;
  interrupted preparation is not published history. Stage all outputs before
  destructive removal, using deterministic slots inside the private journal rather
  than anonymous files in scanned note directories. The journal and all output
  directories must share a filesystem; reject other layouts before note writes.
- Create all destination tickets first, checked link/hub replacements next, verify
  all required postimages, remove original tickets LAST, then mark completed.
  Fsync file and parent-directory publication boundaries where supported.
- This is NOT a globally atomic transaction against arbitrary editors. Require a
  quiet/cooperating vault; a watcher can observe duplicate IDs during copy-first
  publication. Do not auto-sync an index during a partially visible operation.
- Internal inspection is read-only. Classify exact pre/post/missing/changed images,
  corrupt/missing backups and invalid progress combinations. A completed receipt
  never authorizes pruning a source that later reappears.
- Valid immutable prune/completion evidence written ahead of mutable progress is
  recognized explicitly. Completion still requires all final participant images;
  an ahead-of-progress prune intent never grants permission to unlink a present or
  restored source. Compatibility-lock markers are complete and synced before atomic
  no-clobber publication; malformed/unknown todo locks are never claimed as ours.
- Pending recovery reconstructs the original snapshot using journal preimages and
  still-unchanged unmodified notes, rebuilds the original canonical plan, compares
  all evidence, and refuses unknown edits or new inbound-note changes. Resume only
  missing known steps; never merge/rollback over an editor's third image.
- Automatic resumption rechecks a frozen internal inspection under lock. Unknown
  states never authorize more writes. Pending inventory overlap is rejected before
  retaining further evidence; aggregate pending evidence is capped at 64 MiB and
  only lightweight fingerprints are kept for locked reload.
- Completed immutable proof grants no new write authority. Later hub evolution is
  normal history, not a reason to replay old work. A restored source is never
  automatically pruned based on a completed receipt; relevant duplicate/collision
  checks still refuse fresh work. Malformed receipts do not count as completion.

## Protected characterization

Date validity/leap days/no fallback; preserve IDs/status/relationships; missing hub
and conflicting IDs; multi-year batch and basename collisions; no-write previews;
inbound/outbound/mutual/evidence and reference/wiki links; code/URL preservation;
new inbound links invalidate checked state; forged internal image rejection; path/symlink/hardlink
refusal; copy-first faults at every publication/prune boundary; corrupt receipt
and unknown edits refuse recovery; complete retry cannot prune restored source;
no SQLite/dashboard/todo-ledger/asset/format mutations. Existing todo archive V1
and schema discovery tests remain protected and unchanged in meaning.

## Post-restoration safety fixes

- CLI-relative dashboard paths use process-CWD config semantics before building the
  archive context, including environment overrides and external dashboards.
- Journal preparation and output staging have real process-exit regressions,
  including partial writes, repeated crashes and entry-headroom checks. Published
  malformed journals and unknown/symlink/hardlink staging entries still fail closed.
- Markdown UID fallback preserves genuine unique-ID references, not ordinary
  path links or images. Existing path destinations continue to rebase; affected
  UID/path shadow ambiguity refuses publication.
- The Markdown parser and archival editor share destination decoding. Encoded
  spaces, Unicode and reserved filename bytes resolve consistently; wiki and
  root-custom percent spellings remain literal. Parser/graph integration tests
  cover repaired links and generated navigation. Affected absolute-path aliases
  containing dot segments are refused before mutation.

Restored-on-`main` validation: `cargo test --workspace --locked --offline` passed
497 tests with zero failures or ignored outer tests. Process-exit helpers run
inside their parent regressions and are not added to that total. Formatting and
whitespace checks pass. Test data and build outputs used unique disk-backed
directories under `~/.cache/agent-test-runs`, with `TMPDIR` and
`CARGO_TARGET_DIR` redirected; owned run directories were cleaned after validation.
An initial new unit fixture had an invalid reference-definition paragraph boundary;
it was corrected before the successful full rerun. No CLI installation, real-vault
archival, database refresh, staging, commits or pushes were performed.

## Earlier implementation verification (historical)

The final locked workspace run passed **400 tests** with zero failures or ignored
outer tests, including fourteen direct archive CLI integration tests, five CLI
unit tests, configuration checks and existing todo/archive/schema safety checks.
Nested process-death helpers are exercised by their parents and are not added to
the passed total. Rust formatting and whitespace checks pass. Strict Clippy remains
blocked by pre-existing workspace lints; introduced ticket diagnostics were fixed,
not suppressed. This is not an all-Clippy-targets-green claim.

Validation used `/tmp/opencode/mw-ticket-archive-target` with two Cargo build jobs
and disposable vaults only. The installed CLI, original checkout, live ticket
completion dates, Life Log records, database, dashboard, and services were not
changed. Outside the isolated implementation checkout, only the planning/execution
guide under Productivity Beast was updated
with the new user workflow. No commits, pushes, or actual ticket archival occurred.
