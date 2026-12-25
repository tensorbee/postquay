# F-047 working review, pass 1 (DeepSeek implementation review)

Reviewed: the working tree on `sprint/s08` against `.claude/plans/F-047-design.md`,
the binding S08 rulings (S8-R1 to S8-R12, especially S8-R1, S8-R7, S8-R8,
S8-R9 and S8-R12), the F-042/F-045/F-046 code and schemas, `docs/retention.md`,
`docs/removal.md`, `docs/system.md`, `docs/agents.md`, `docs/experience.md`,
`docs/hld/16-development-backlog.md` § F-047 and `README.md`.

Changed files (28 tracked modified plus 2 new; 2906 insertions, 124 deletions):
- Local schema and migration: `src/schema_014.sql` (new), `src/journal.rs`.
- Client retirement path: `src/sync.rs`, `src/messages.rs`, `src/domain.rs`,
  `src/service.rs`, `src/workers.rs`, `src/client/http.rs`, `src/cli.rs`.
- Server feed and restore: `src/server/retention.rs`,
  `src/server/routes/retention.rs`, `src/server/http.rs`,
  `src/server/purge.rs`.
- Deletion log: `src/backup.rs`.
- Tests: `tests/retirement_convergence.rs` (new), `tests/server_deletions.rs`,
  `tests/restore_regression.rs`, `tests/backup.rs` (via `src/backup.rs` unit
  tests), `tests/journal_schema.rs`, `tests/sync.rs`, `tests/service.rs`,
  `tests/lifecycle_admin.rs`.
- Docs: `README.md`, `docs/agents.md`, `docs/experience.md`,
  `docs/hld/16-development-backlog.md`, `docs/removal.md`,
  `docs/retention.md`, `docs/system.md`.
- `docs/sprints/BACKLOG.md` and `docs/sprints/CURRENT_SPRINT.md` were already
  modified by the sprint claim before this story and were not edited here.
  `.claude/plans/`, `SPRINT_PLAN.md`, `SPRINT_TRACKER.md`, `AS_BUILT.md`,
  `docs/sprints/as-built/` and the other as-built notes were not edited.

Confirmed sound:
- **Ownership and migration (S8-R1).** F-047 owns local schema 14 only and adds
  no server migration. `SCHEMA_VERSION` is 14, local 13 and server 013/014 are
  byte-identical, and migration 14 runs in one transaction. `src/schema_014.sql`
  rebuilds `held_drafts` with the durable `thread_retired` reason, copying every
  row, keeping `upload_progress` and spool references, and recreating
  `held_drafts_by_channel`; it adds `channels.retirement_applied_revision`
  (`NOT NULL DEFAULT 0`). Unit tests prove the row copy, the reason CHECK, the
  index, and a failed 14 leaving 13 intact. `tests/journal_schema.rs` proves
  13→14, the new reason and column, and refusal of a newer 15.
- **Server feed.** `GET /v1/channels/{channel_id}/retirements?after_revision=N`
  is Tenant-class, member-only and content-free, returning
  `{channel_id, retention_revision, records:[{message_id, thread_id, retired_at}],
  next_after_revision, has_more}`. A non-member, another organisation, a revoked
  membership or an unknown channel is the uniform 404. Records are ordered by
  `(retention_revision, message_id)` and bounded to 100 records or 512 KiB. A
  page stops only at a revision boundary, so a same-job revision group is
  returned whole and the `> next_after_revision` cursor never skips a record; a
  single oversized group may exceed the byte target, as documented in the code.
  Unit tests and `tests/server_deletions.rs` cover the gate, 404, content-free
  page and malformed query.
- **Apply order.** On start, reconnect, re-login and explicit `channel start`
  the daemon owes the tombstone probe, then the retirement feed, then replay,
  hydration and snapshot. The feed is fetched only after `purge_checked`, and
  replay requires `purge_checked && retirement_applied`. An events or snapshot
  page whose `retention_revision` is above the fully applied cursor is discarded,
  the feed is re-marked due, and `continue_with` refetches the page after the
  feed completes. The barrier compares against `retirement_applied_revision`,
  not the mirrored `retention_revision`, so a partial feed page cannot let a
  page be ingested before the rest of its revision group has been applied.
- **Apply transaction.** `sync::apply_retirements` clears `subject`, `body` and
  `manifest_digest`, sets `evicted_at` and `eviction_reason='server_retirement'`,
  deletes `message_attachments` rows and hands cache and quarantine files to the
  file pool only after commit. Events, receipts, actor columns, thread and parent
  links and the cursor stay; the generation does not change. It advances
  `retirement_applied_revision` only on `has_more:false`; a partial page is
  applied, the in-run `retirement_cursor` advances, and the remainder is
  refetched with zero delay. Re-applying a record is idempotent (`MAX` on both
  cursors).
- **Held drafts.** `messages::hold_retired_in_transaction` moves queued,
  uncertain and held replies whose own message, parent or parent's thread is
  retired to `held_drafts` with `thread_retired`, keeping payload,
  `staged_files`, `upload_progress` and spool copy; a row already held for
  another reason is re-reasoned in place, never duplicated. `queue resubmit`
  refuses `thread_retired` (exit 2) and `queue discard` removes the row with its
  `upload_progress`. Nothing is failed or dropped.
- **No resurrection (S8-R8).** A retired marker for a message this device never
  cached becomes a content-free placeholder with `INSERT OR IGNORE`, which never
  overwrites an existing row; only an explicit `history retrieve` rehydrates.
  `tests/sync.rs` keeps its placeholder and exactly-once evidence, and
  `tests/retirement_convergence.rs` proves a snapshot rebuild delivers a new
  message once without resurrecting the retired body.
- **Deletion log.** `DeletionRecord::MessageRetired {channel_id, org_id,
  message_id, thread_id, retention_revision, retired_at, job_id}` is validated
  like `ChannelPurge` (UUIDs, revision at least 1, non-empty timestamps).
  `read_tombstones` reads `channel_tombstones` and, when the backed-up schema
  carries it, `message_retirements`, ordered by time and IDs;
  `deletions_available` stays tied to `channel_tombstones` and
  `deletions_count` counts both. `backup create` writes both variants into
  `deletions.jsonl` and `postquay backup deletions` exports both at 0600. A
  malformed record is `deletions_invalid`; a set predating the tombstone export
  still requires `--deletions`. The merge identity is kind + channel (+ message
  for retirements), so the fresher independent log replaces the set's copy.
  Unit tests cover both variants, the count, the malformed record and merge.
- **Restore (S8-R7).** `pending-deletions.jsonl` carries both variants and is
  applied before readiness. A `channel_purge` reuses F-041's routine; a
  `message_retired` uses a synthetic `trim_jobs` row (`source='restore'`,
  `phase='retiring'`, fresh UUID, the channel's generation, the record's
  revision, a 64-character zero digest, zero high-water and empty cutoff) that
  inserts a `retired` `trim_items` row so the 014 scoped triggers permit
  deletion, deletes effects, claims, the root's work assignment, attachments and
  messages reply-before-root, inserts a `message_retirements` row for every
  local message plus the record's own message, expires owning uploads, deletes
  now-unreferenced blobs and files, bumps `channel_retention.revision` with
  `MAX(current, record revision)`, removes the synthetic job and its items, and
  verifies no retired row or file remains. A missing channel is a no-op; a
  leftover refuses to serve (`deletions_invalid`). Deleting the whole thread is
  safe because F-046 retires whole threads and records every message in one
  transaction, so a consistent backup cannot contain a partially retired thread.
  A real active restored trim job would hit `trim_jobs_one_active` and refuse to
  serve, which is the safe outcome for a pre-trim backup.
- **Regression and revision.** A device whose cursor/head is ahead of a restored
  server still detects `server_regression` and rebuilds; `apply_retirements`
  uses `MAX` on both cursors, so a restored server with a lower retention
  revision never rolls the device's applied cursor back. `tests/restore_regression.rs`
  proves a post-trim backup carries five retirement records, the restored
  pre-trim server applies them before readiness, serves no retired content, and
  publishes the exact records to a reconnecting device.
- **Docs (S8-R9).** `docs/retention.md` states both rules side by side: a
  confirmed purge leaves local history readable (S7-R7/F-042), while a server
  retirement clears the connected device's cached copy through the feed; a
  local-only channel has no feed and is unaffected, and a revoked membership
  performs no cleanup. `docs/removal.md`, `docs/system.md`, `docs/agents.md`,
  `docs/experience.md`, `docs/hld/16-development-backlog.md`, `README.md` and
  `postquay --help` describe the feed, the barrier, `thread_retired`,
  `content_unavailable`, the deletion log, the synthetic restore job and the
  `sync status` fields. The struck plan sentence is not repeated in any
  documentation file; the plan itself was not edited.
- **Agents (S8-R12).** No new history command is added; `thread_retired` (2),
  `content_unavailable` (3), `deletions_invalid`/`deletions_unavailable` (2)
  reuse the documented exits, and every history command stays refused inside an
  approved agent session.

Tests and checks:
- `cargo test --locked --bin postquay` — 957 passed, 0 failed.
- Focused integration: `tests/sync.rs` 4, `tests/backup.rs` 7,
  `tests/journal_schema.rs` 2, `tests/restore_regression.rs` 1,
  `tests/server_deletions.rs` 2, `tests/retirement_convergence.rs` 1,
  `tests/service.rs` 30, `tests/lifecycle_admin.rs` 1 — all passed.
- `cargo fmt --check` — clean.
- Native `cargo clippy --locked --all-targets -- -D warnings` — clean.
- Windows x86_64 cross-Clippy — exit 0.
- macOS ARM64 cross-Clippy — exit 0.
- `python3 scripts/verify.py` — exit 0; 74 `test result: ok` lines, 1301
  passing, 0 failed; `git diff --check` and `git diff --cached --check` clean.
- No temporary diagnostics remain (`grep DBG src tests` is empty), no
  environment-gated clock or test hook was added (R1, S8-R11), and no background
  job outlives the run.

Residual gaps and notes:
- Native macOS and Windows convergence acceptance is deferred to F-065; only
  strict cross-target Clippy ran here.
- The plan asks for an as-built note at `docs/sprints/as-built/S08/F-047.md`;
  it was left to the sprint integrator because this task must not edit
  `docs/sprints/as-built/`.
- `docs/sprints/BACKLOG.md` and `docs/sprints/CURRENT_SPRINT.md` remain modified
  by the sprint claim; this story did not change ledger status.
- A restored backup with a real active `trim_jobs` row refuses to serve rather
  than guessing at a mid-trim state; this is the documented safe outcome and
  targets pre-trim backups.
- `resolve_deferred` gained the file pool (8 arguments); a scoped
  `#[allow(clippy::too_many_arguments)]` with a comment matches the existing
  pattern for transaction helpers.

Verdict: clean
