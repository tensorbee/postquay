# F-046 working review, pass 1 (DeepSeek implementation review)

Reviewed: the working tree on `sprint/s08` against `.claude/plans/F-046-design.md`,
the binding S08 rulings (S8-R1 to S8-R12), the F-044/F-045 code and schemas,
`docs/retention.md`, `docs/removal.md`, `docs/system.md`, `docs/agents.md`,
`docs/experience.md`, `docs/coordination.md`,
`docs/hld/16-development-backlog.md` § S08 F-046 and `README.md`.

Changed files (36 tracked modified plus 4 new):
- Server schema and migration: `src/server/schema/014_retention_jobs.sql` (new),
  `src/server/migrate.rs`.
- Trim engine and wiring: `src/server/retention.rs`, `src/server/db.rs`,
  `src/server/mod.rs`, `src/server/http.rs`, `src/server/routes/retention.rs`,
  `src/server/routes/lifecycle.rs`, `src/server/events.rs`,
  `src/server/purge.rs`, `src/server/error.rs`.
- Message and sync surface: `src/server/messages.rs`,
  `src/server/membership.rs`, `src/server/sync.rs`, `src/sync.rs`,
  `src/client/http.rs`.
- CLI, daemon and workers: `src/cli.rs`, `src/service.rs`, `src/workers.rs`.
- Tests: `tests/server_trim.rs` (new), `tests/trim_job.rs` (new),
  `tests/server_messages.rs`, `tests/server_purge.rs`, `tests/backup.rs`,
  `tests/server.rs`, `tests/auth.rs`, `tests/support/server.rs`,
  `tests/server_account_leave.rs`, `tests/server_leave.rs`,
  `tests/server_lifecycle.rs`, `tests/server_transfers.rs`.
- Docs: `README.md`, `docs/agents.md`, `docs/coordination.md`,
  `docs/experience.md`, `docs/hld/16-development-backlog.md`,
  `docs/removal.md`, `docs/retention.md`, `docs/system.md`, and the new
  `docs/sprints/as-built/S08/F-046.md`.
- `docs/sprints/BACKLOG.md` and `docs/sprints/CURRENT_SPRINT.md` were already
  modified by the sprint claim before this story and were not edited here.
  `.claude/plans/`, `SPRINT_PLAN.md`, `SPRINT_TRACKER.md`, `AS_BUILT.md` and the
  other as-built files were not edited.

Confirmed sound:
- **Ownership and migration (S8-R1).** F-046 owns server schema 014 only.
  `SCHEMA_VERSION` is 14, migrations 1–13 are untouched, the local journal stays
  at 13, and migration 014 runs inside the one migration transaction. A failed
  014 leaves 13 intact and an incomplete 014 is refused (unit tests).
- **FK enumeration and plan trace (S8-R6).** Every foreign key that references
  `messages`, `message_attachments` or `blobs` was enumerated with
  `PRAGMA foreign_key_list` across schemas 006 to 013 and recorded in the 014
  header as three treatments:
  - **(a) rebuilt without the FK, content-free and durable:**
    `message_receipts` (replay receipts) and `claim_fencing_counters` (a fencing
    number is never reused). Both keep every column, key and index; the migration
    test compares row counts before and after and asserts no FK to `messages`.
  - **(b) deleted for a retired thread in FK-safe order:** `claim_effects`, then
    non-active `claims`, then the thread root's `work_assignments`, then
    `message_attachments`, then replies before the root `messages`; in
    `reclaiming`, an owning `uploads` row is expired (`state='expired'`,
    `blob_id=NULL`) before its `blobs` row is deleted. A new unit test seeds
    every one of these row types and asserts deletion, row preservation,
    retirement rows and the `uploads`/`blobs` ordering.
  - **(c) no FK or never an eligible thread:** `messages` self references
    (handled by reply-before-root), `proposal_items.item_id`,
    `transfer_proposals.handover_ref` and `override_audit.scope_json` name work
    IDs without a foreign key, and eligibility excludes every thread named by a
    pending/approved proposal, a current handover reference or an override scope.
    The F-035 override cycle tables are content-free and kept.
- **Scoped delete triggers (S8-R7).** `messages`, `message_attachments` and
  `blobs` delete triggers are recreated: deletion is permitted while the channel
  is `purging`, or narrowly for a message/attachment whose `thread_id` is a
  `pending`/`retired` item of a `retiring` trim job for that channel, and for a
  blob while a trim job for that channel is `reclaiming` and no attachment
  references it. The unit test proves a non-item message, a non-item attachment
  and a blob outside `reclaiming` all still raise the immutable error. The 012
  `events` trigger and every update trigger are unchanged.
- **Authorisation and phrase (S8-R3, S8-R12).** The trim, status and cancel
  routes require an active human channel or organisation administrator with a
  fresh sign-in (≤600 s); a workload account or an agent-session body is
  `operator_forbidden` before any channel lookup. The phrase is exactly
  `TRIM <name> <id8> <count>`; a wrong phrase is `confirmation_required`. Every
  history command and route is refused inside an approved agent session.
- **Preview recheck and refusal.** The request binds the ticket to actor,
  channel, generation, revision, cutoff and high-water mark, recomputes the
  eligible-set digest at job start and refuses a mismatch as `stale_preview`
  `reason:"candidate_changed"`; expired, consumed, revision-changed and
  generation-changed tickets are also `stale_preview`. A legal hold is
  `retention_blocked` `reason:"legal_hold"`. A second active job is
  `trim_in_progress` carrying its `job_id`. All refusals write nothing.
- **Checkpointed job.** `trim_jobs` is distinct from a purge, has no FK to
  `channels` and a partial unique index allows one active job per channel.
  `trim_items` records whole-thread candidates with size, `pending|retired|
  skipped|failed` and a named skip reason. `message_retirements` is the durable
  content-free proof (channel, org, message, thread, job, pre-trim revision,
  timestamp, no FK). The engine runs `requested → retiring → reclaiming →
  verifying → completed|failed|cancelled` in short writer transactions, is
  idempotent by message and thread ID, and resumes a non-terminal job at server
  start. An operator job fails `operator_revoked` if its actor stops qualifying
  (S8-R4). Completion bumps `channel_retention.revision` once, appends one
  `history_retired` event and one `trim_complete` audit row, and publishes one
  hint; a failure or cancellation appends no revision bump.
- **Cancellation and purge (S8-R10).** `history cancel` compare-and-sets a
  non-terminal trim to `cancelled`; a terminal trim and every purge job answer
  `job_not_cancellable` (exit 2). The purge path is unchanged apart from the
  `DELETE_TABLES` additions (`trim_items`, `trim_jobs`,
  `message_retirements`), with `remaining()` and test helpers joining
  `trim_items` to `trim_jobs`.
- **Retired markers and client ingest (S8-R8).** `/events` and `/snapshot` pages
  carry a content-free `retired:true` marker built from the surviving
  `message_published` payload plus event attribution, with IDs, kind, timestamps
  and attribution only, no error and no dropped sequence; the snapshot uses a
  LEFT JOIN. The current client ingests it without failing, advances the cursor,
  never overwrites a placeholder and skips a retired marker whose sender ID is
  unusable. `messages.rs` checks `message_retirements` for a reused ID
  (`operation_conflict`) and a reply parent (`thread_retired`); a byte-identical
  replay still settles from the surviving receipt.
- **Content-free records.** Job checkpoints, counts, reports, audit rows,
  retirement rows, events, receipts and CLI output carry IDs, integers,
  timestamps and state words only; the tests assert no body, subject, name or
  path leaks.
- **CLI and daemon surface.** `history apply --channel --profile --preview
  --confirm --json` (server) is distinguished from the local `--preview`-only
  form; `history status JOB_ID` reuses `job_status` and reports `kind:"trim"`;
  `history cancel JOB_ID` drives the new `history_cancel` IPC and
  `WorkerRequest::HistoryCancel`. Daemon operation IDs, recovery settlement,
  `WorkerOutcome` and `DeferredKind` variants are wired; `job status` now reports
  `kind:"purge"|"trim"` and `postquay --help` documents the new forms.
- **Tests.** `tests/server_trim.rs` (5 Linux real-server tests) covers the
  legal-hold preview/request refusal, a completed trim with content-free records
  and a surviving receipt, stale previews, a restart mid-`retiring` without a
  second event, and a terminal job refused cancellation. `tests/server_messages.rs`
  proves a retired reply, replay and reused ID. `tests/trim_job.rs` runs the real
  binary in a disposable Secret Service and proves `history status`/`history
  cancel`, `kind:"trim"` and no content leakage. The migration test covers the
  13→14 rebuild, row preservation, FK absence, scoped triggers and a failed 014;
  `tests/backup.rs` now migrates a rewritten schema-6 set forward to 14.
  `tests/server_account_leave.rs`, `server_leave.rs`, `server_lifecycle.rs` and
  `server_transfers.rs` assert the current schema 14.

Issues found and fixed during review:
1. **Medium, fixed.** The legal-hold test expected an empty `200` preview, but
  F-044's preview refuses a legal hold with 409 `retention_blocked`; the test now
  asserts the preview and the request refusal with `reason:"legal_hold"`.
2. **Medium, fixed.** The stale-preview test simulated a changed candidate by
  publishing a new message after the preview, which the preview's high-water mark
  correctly excludes; it now seeds an active claim on an eligible thread on a
  stopped server, so the recomputed digest differs (`candidate_changed`) without
  a race.
3. **Low, fixed.** The restart-resume test selected `accounts LIMIT 1`, which is
  ambiguous with two seeded bootstrap admins; it now selects the channel
  organisation's active human admin through `org_memberships`.
4. **Low, fixed.** `tests/backup.rs` rewrote a schema-14 set as schema 6 but left
  the new 014 tables behind, so the forward migration tried to create them
  again; the rewrite drops `trim_items`, `trim_jobs` and `message_retirements`
  and asserts schema 14.
5. **Low, fixed.** Clippy rejected two oversized tuple types in
  `src/server/retention.rs`; they are now named aliases (`PreviewTuple`,
  `TrimJobStatusTuple`).
6. **Low, fixed.** S8-R6 asks for a test seeding every referencing row type and
  row-count preservation; a new retention unit test seeds claims, effects, work
  assignments, attachments, uploads, blobs, receipts and fencing, and the
  migration test compares rebuilt-table row counts before and after.

Retests (mine):
- `cargo test --locked --bin postquay` — 942 passed, 0 failed.
- `cargo test --locked --test server_trim` — 5 passed.
- `cargo test --locked --test server_messages a_retired` — 1 passed.
- `cargo test --locked --test trim_job` — 1 passed.
- `cargo test --locked --test backup an_older_schema` — 1 passed.
- `cargo fmt --check` — exit 0.
- `cargo clippy --locked --all-targets -- -D warnings` — exit 0.
- Windows cross-Clippy — exit 0.
- macOS ARM64 cross-Clippy — exit 0.
- `python3 scripts/verify.py` — exit 0; 1281 passing test results, 0 failed,
  and `git diff --check`/`git diff --cached --check` clean.

Residual gaps, unchanged:
- Native macOS and Windows trim acceptance is deferred to F-065; only strict
  cross-target Clippy ran here.
- Device-side clearing of retired local content is F-047; F-046 only keeps
  current clients ingesting retired markers without failing.
- The terminal never submits a server trim; the job is operated through the CLI,
  which matches the approved plan. A scheduled policy job and the unused
  `source='policy'`/`'restore'` paths remain F-048's scope.
- A legal-hold preview is refused rather than returning an empty preview, which
  follows F-044's shipped behaviour and is reflected in the updated test.
- A trim job that is cancelled after some `retiring` batches leaves the already
  retired content retired; that is the documented no-undo outcome, and the
  content-free retirement rows remain.

Verdict: clean
