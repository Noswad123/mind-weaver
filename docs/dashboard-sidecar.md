# Dashboard sidecar and checked writeback

## Overview

The Rust dashboard redesign separates a human-readable projection from its
portable synchronization state:

- `dashboard.md`: ordinary Markdown headings, checkboxes, and source links, with
  no inline dashboard protocol comments.
- `.dashboard.md.mw.json`: an adjacent manifest containing the writeback baseline.
  For another dashboard filename, the name is `.FILENAME.mw.json`.

Source notes remain authoritative. The manifest records what was rendered so a
changed checkbox can be distinguished from a newer source edit. It is **essential
synchronization state, not a disposable cache**: rebuilding it from current
checkboxes would lose pending user intent.

Track and transport the dashboard and manifest together, including in Git. Check
that hidden files are actually included. The notes repository's `.mw` directory
is currently ignored; an adjacent manifest deliberately does not live there.
Back up recovery journals and conversion backups separately from routine Git
history when an operation is unfinished.

Existing inline dashboards remain inline until explicit conversion; a previously
absent dashboard defaults to the clean format. Building, installing, or publishing
the binary does **not** migrate live notes or convert an existing dashboard.

The reserved YAML field `mw_dashboard_generation` binds the Markdown to its
manifest. It is a quoted, deterministic 32-character lowercase hexadecimal token
derived from the serialized manifest, not a random task ID. Readers validate the
manifest and this binding **before reading checkbox intent**. Other frontmatter
remains editable; do not edit, remove, or copy the reserved field independently.
This is an engine contract, not a claim that live notes or editor clients have
already been converted/deployed.

## API / Interfaces

### Explicit dashboard conversion

| Command | Contract |
| --- | --- |
| `mw todos dashboard plan --json` | Read-only conversion preview, bound to the dashboard, manifest, and saved source observations. Pending checkbox edits must be resolved first. |
| `mw todos dashboard plan --external-v1-archives-reviewed [--archive-path PATH ...] --json` | Attest that historical external V1 operations have been reviewed/completed; additionally validate and hash each explicitly listed ledger. Required confirmation for committing an inline-to-clean conversion. |
| `mw todos dashboard commit --plan -` | Read the reviewed JSON plan from stdin, rederive and compare it, back up existing dashboard/manifest state, and publish that exact conversion. A stale or altered plan is rejected. |
| `mw todos dashboard recover --json` | Mutating, explicit roll-forward of an unfinished publication using its journal; not a recovery preview. |
| `mw todos dashboard recover --json --archive-path PATH` | As above, explicitly authorizing the matching archive destination. Required when a journal includes an archive outside the notes root; not permission to select a different destination. |

The conversion plan includes canonical notes-root/dashboard identities, observed
dashboard and manifest revisions, source observations, and proposed Markdown and
manifest content. It also records `externalV1ArchivesReviewed`,
`externalArchiveObservations` (canonical paths to revisions), and
`externalV1ArchivePolicy`. Review both proposed files, not just a success indicator.
Commit reports the backup directory. Plan/commit are dashboard-format operations,
not source-task migration or archive-ledger conversion commands.

A default plan is preview-only for inline conversion: commit refuses it without
the explicit external-V1 review attestation. Root-managed archives are checked
automatically; reviewed archive revisions are rechecked at commit and retained
as bounded read-only guards in publication intent. Recovery rechecks those guards
too, including when only the root journal survives. These paths are observations,
not new write targets. The attestation does not assert that the engine discovered all
historical destinations. `--archive-path` is repeatable and requires
`--external-v1-archives-reviewed`. The CLI uses
`DashboardPlan::plan_with_archive_review` for that attestation; older builds may
expose only default preview/commit/recover.

### Checkbox writeback and projection refresh

- `mw todos sync --require-task-safety-v1` retains checked checkbox writeback.
  The existing flag is a task-safety capability fence, **not** a new sidecar or
  archive V2 capability guarantee.
- `mw todos refresh` regenerates a valid clean projection but refuses pending
  checkbox intent; it does not write that intent to sources.
- `mw todos refresh --discard-dashboard-edits` is an explicit destructive reset
  of dashboard intent, with backup. It is not normal conversion or recovery and
  must not be used to make an unexplained conflict disappear.
- Revision-checked source mutations still require the caller's observed source
  revision and dashboard preflight. They do not implicitly consume pending
  dashboard checkbox edits.

The manifest binds the canonical notes root and dashboard path, baseline task
identities, source paths/IDs/revisions, baseline completion/text, area grouping,
and layout integrity. Relocation to a different canonical root or dashboard path
requires an explicit reviewed, backed-up reset, never automatic rebinding.
The baseline travels across same-canonical-path clones. Different-path relocation
requires reconciling pending intent first, then approving the backed-up reset
that discards dashboard intent. It is not effortless relocation or silent
rewriting of path bindings on another machine.

### Archive version boundary

Frozen archive V1 receipts and task-context schemas remain historical contracts;
they must not change when live task types change. The sidecar-aware workflow
requires a **new V2 ledger**, not rewriting or appending V2 data into V1 history
or an ordinary note. Completion remains distinct from archival.

The existing `mw todos archive plan|commit|inspect|recover` command family handles
both versions. Planning selects V1 for an inline dashboard and V2 for a clean or
absent dashboard. V1 ledgers remain usable with the inline workflow; select a
distinct V2 artifact after conversion. Inspection dispatches by ledger format;
commit/recover dispatch by the submitted JSON version.

V2 plans have `schemaVersion: "2"`, `kind: "task-archive-plan"`, a nested V1-shaped
`operation`, and `manifestRevision`, `postDashboardRevision`, and
`postManifestRevision`. Reusing frozen source-selection/context types does not
make the enclosing plan V1. Copy-first publication records `archiveCopied`, then
prunes the one source and publishes the pair; only after verifying all post-states
does it mark the receipt `completed`. V2 has no `sourcePruned` receipt phase.

V2 inspections have `schemaVersion: "2"`, `kind: "task-archive-inspection"`, `plan`,
`archiveRevision`, `sourceRevision`, `dashboardRevision`, `manifestRevision`,
`phase`, `sourceState`, `nextAction`, required nullable `blockedReason`, and
`projectionStatus`:

| Field | Values / meaning |
| --- | --- |
| `phase` | `archiveCopied` or `completed` |
| `sourceState` | `pre`, `post`, `missing`, or `changed` relative to the receipt |
| `projectionStatus` | `interrupted`, `blocked`, `pending`, `current`, `missing`, or `stale` |
| `nextAction` | `recoverPublication` for unfinished journal intent; `refreshOnly` for a repairable projection after completed/post-source verification; otherwise `none` |

Always inspect `blockedReason`: `none` is not proof of success if a reason is
present. Copy-only receipts without the original recoverable journal are blocked,
not authority to re-prune by old task IDs. Changed, missing, or restored pre-state
sources cannot be pruned by V2 archive recovery. Pending dashboard edits block
recovery; missing/corrupt/mismatched halves of a pair are not auto-adopted. A
missing pair may be regenerated only after completed/post-source verification.

Archive recovery requires exact equality with the reviewed inspection under
locks. `recoverPublication` requires `todos dashboard recover`, not a forced
archive recovery. With no blocker, archive recovery either does nothing for
`none` or publishes a checked projection for `refreshOnly`; it never re-prunes.

V2 commit/recover results have `schemaVersion: "2"`, `kind: "task-archive-result"`,
`operationId`, `phase: "completed"`, `sourcePruned`, `projectionUpdated`,
`archivePath`, `sourcePath`, `alreadyComplete`, `taskCount`, `rawByteCount`, and
the four current revisions: `sourceRevision`, `archiveRevision`,
`dashboardRevision`, `manifestRevision`. Boolean write indicators describe this
invocation; an already-complete recovery reports no prune or projection write.

Clients must version-dispatch plans, inspections, and results, including the
nested operation shape. Older Neovim archive adapters that assume V1 must be
updated before clean-format use; adapter deployment is coordinated separately.

## Data Flow

1. Load the configured canonical root/dashboard context and both dashboard files.
   Unfinished root or dashboard publication intent blocks ordinary mutations,
   including attempts to switch dashboards to bypass unfinished work.
2. Validate the manifest, supported layout, and matching generation binding.
   Compare visible checkboxes with their recorded baselines; do not infer a
   missing baseline from the current display.
3. Scan saved source Markdown. Unchanged dashboard checkboxes do not write source
   state back: newer source changes win when the projection regenerates. A changed
   checkbox requires the unique task and exact recorded provenance/revision.
4. Preflight all pending edits before any source replacement. A checked mutation
   is bounded to **one modified source file**; unchanged rows may span many sources.
5. Prepare outputs and persist bounded publication intent containing exact
   before/after bytes and revisions, first in `<notesRoot>/.mw/publication.json`,
   then in adjacent `.dashboard.md.mw-publication.json`. Publication orders archive
   copy first when applicable, then source changes, dashboard, and manifest. A
    dashboard-only conversion guards source observations without changing source
    content. Its observed archive revisions remain durable read-only guards;
    changed ledgers block recovery rather than being overwritten or adopted.
6. Finish only the known publication sequence, verify final state, complete any V2
   receipt, and remove the journals after completion. On interruption, keep them
   for explicit recovery rather than rerunning the original mutation.

Replacement is atomic **per file**, not across source/dashboard/manifest/ledger.
Cooperative notes-root, dashboard, and applicable archive locks serialize engine
writers; they never steal locks judged stale. Exact-byte rechecks plus rename are
not compare-and-swap against a non-cooperating editor: a last-check/rename race
remains possible. Integrity hashes detect accidental edits, not malicious forgery.

Recovery accepts only journal-bound exact before/after states in a valid ordered
publication sequence and matching configured context. Unknown external edits,
unexpected files, or changed bindings block further writes and preserve evidence;
they are not automatically merged, overwritten, or adopted as a new baseline.

## Edge Cases

- **Missing/corrupt/mismatched state:** a clean dashboard without its manifest,
  an orphan manifest, unsupported versions, inline and sidecar state coexisting,
  or a mismatched generation must fail closed. Restore the matching pair or make
  an explicit backed-up reset decision. Never delete the manifest to force refresh.
- **Supported edits:** only checkbox changes write back. Blank lines, LF/CRLF,
  and ordinary nonreserved frontmatter edits are permitted; generated row text,
  links, membership, order, and area placement are not dashboard writeback APIs.
  Make title/area changes in sources, then deliberately regenerate. Preserve the
  reserved generation token.
- **Visually identical rows:** rendering duplicates is allowed. A duplicate group
  has the same area, visible task text, and source link. Pending checkbox edits in
  such a group are rejected, even if the underlying tasks have distinct IDs.
  Review/restore those checkboxes, disambiguate source titles, then refresh; never
  resolve the ambiguity by occurrence or position guessing.
- **Multiple sources with pending edits:** sync rejects them before source writes.
  Preserve the intended changes and resolve them in reviewed single-source steps;
  do not discard unchecked intent merely to satisfy the bound.
- **Incomplete V1 archives before conversion:** finish receipt-based V1 recovery
  while the original dashboard context still exists. Managed history under the
  notes root can be checked, but arbitrary external archive destinations are not
  discoverable. A successful conversion plan is **not proof** that every external
  V1 operation is complete. Inventory those destinations yourself, complete them
  before conversion, and preserve the original dashboard backup and receipts.
- **Source-vocabulary migration is separate:** `todos migrate plan
  --bootstrap-legacy-dashboard` permits genuinely unversioned dashboards without
  a generation token or sidecar only when each row uniquely matches prospective
  source text, link, Do Now ownership, area, and completion. It cannot adopt a
  generated clean dashboard whose manifest was lost. Bootstrap publishes checked
  inline V1 state; clean-format conversion remains explicit.
- **Old engines:** deploy a coordinated compatible engine and integrations before
  conversion. Arbitrary older engines may overwrite the new format through an
  explicit discard operation. Do not promise full backward compatibility or
  assume the existing task-safety flag proves sidecar support. Stop old watchers
  and other writers; downgrading only the executable is not a safe rollback.
- **Locks and external edits:** inspect lock ownership/PID and confirm the writer
  is stopped before any manual stale-lock removal. Never remove a journal or lock
  merely to retry. Preserve externally changed bytes before recovery decisions.

## Example usage

### Reviewed conversion and backup

First resolve pending checkbox edits with a compatible engine, finish known V1
archive operations (including external ones), and stop competing writers. Back up
the original dashboard, any manifest, affected sources, and archive evidence.

Choose a new, user-controlled filename in an existing, verified disk-backed
directory with enough space, outside automatic notes ingestion. The following
path is a placeholder to replace, not a temporary-directory recommendation:

```sh
plan='/absolute/disk-backed/review/dashboard-conversion-2026-11-25.json'
mw todos dashboard plan --json > "$plan"
```

For inline conversion, inventory and complete historical external operations,
then generate a new plan with the explicit attestation (omit `--archive-path`
only if there are no known external destinations; repeat it for multiple ledgers):

```sh
mw todos dashboard plan --external-v1-archives-reviewed \
  --archive-path '/absolute/path/to/historical-v1-ledger.md' --json > "$plan"
```

Never manually set the JSON confirmation just to bypass review. Check that
planning succeeded. Open the saved JSON in an editor and review its canonical
paths, revisions, source/archive observations, full Markdown, and manifest.
Only after approval, with the same binary/configuration/path context:

```sh
mw todos dashboard commit --plan - < "$plan"
```

Do **not** pipe an unreviewed fresh plan directly into commit. If observations
changed, inspect the changes and review a new plan; do not patch revision fields
or blindly retry. Record the returned `backupPath`; conversion backups are under
`<notesRoot>/.mw/dashboard-backup-*` and include original files when present plus
`states.json` to record absence/revisions. Because `.mw` is ignored, retain a
separate backup of this evidence. Verify the generated pair and track both files
in Git together. Retain the reviewed plan until verification is complete.

### Interrupted publication

Stop writers and preserve current files, backups, the root-local
`<notesRoot>/.mw/publication.json`, and the adjacent
`.dashboard.md.mw-publication.json` journal (or the corresponding name for your
configured dashboard). Inspect the error and the exact before/after evidence.
Keep the original canonical root/dashboard configuration. The root intent permits
recovery even if interruption preceded creation of the adjacent journal; it does
not authorize another dashboard context. The adjacent lock is
`.dashboard.md.mw-publication.lock`; journals are bounded and checked before use.
Recovery **performs writes** to finish known intent; invoke it only after review:

```sh
mw todos dashboard recover --json
```

For a journal that includes an external archive, supply its original reviewed
destination explicitly:

```sh
mw todos dashboard recover --json --archive-path '/absolute/path/to/reviewed-ledger.md'
```

If recovery is blocked by unknown edits, preserve them and reconcile deliberately;
do not edit the journal, blindly restore a backup over newer work, or discard the
dashboard. After successful recovery, inspect source and projection state before
resuming writers. Rollback, if chosen instead, must restore a coherent reviewed
set of files and compatible clients, not just an old binary or dashboard alone.

## Related files

- [Projection and conversion](../crates/mw-notes/src/todos/safety/projection.rs)
- [Publication journal, locks, and recovery](../crates/mw-notes/src/todos/safety/publication.rs)
- [Checked task mutations and legacy inline protocol](../crates/mw-notes/src/todos/safety.rs)
- [Frozen archive V1 types and historical operations](../crates/mw-notes/src/todos/safety/archive.rs)
- [Archive V2](../crates/mw-notes/src/todos/safety/archive/v2.rs)
- [CLI dispatch](../crates/mw/src/main.rs)
- [Projection/writeback tests](../crates/mw-notes/src/todos/safety/projection/tests.rs)

See the [CLI reference](cli.md#dashboard-formats-and-conversion) for command
contracts and the [workflow roadmap](todo-workflow-roadmap.md) for historical
rollout context. No live notes conversion or client installation is implied by
these documentation updates.
