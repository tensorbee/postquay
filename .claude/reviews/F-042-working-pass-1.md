# F-042 working review, pass 1 (DeepSeek implementation review)

Reviewed: the working tree on `sprint/s07` over `4d3ed06` (F-041), against
`.claude/plans/F-042-design.md`, the binding S07 rulings (S7-R1, S7-R2 decisions
17–23, S7-R6, S7-R7, S7-R8, S7-R9, S7-R10, S7-R11), `docs/removal.md` § Production
procedure steps 7 and 8, `docs/retention.md` § Decide what qualifies and
§ Synchronisation and recovery, `docs/system.md` § Durable records and § Publish
and replay, `docs/agents.md` § Operator workflow and § Portable command surface,
`docs/experience.md` § Day-to-day controls and § Terminal specification,
`docs/digitalocean.md` § Backup and restore runbook, and
`docs/hld/16-development-backlog.md` § F-042.

Changed files (32 tracked modified plus 4 new):
- Local journal: `src/schema_012.sql` (new), `src/sync_quarantine.rs` (new),
  `src/journal.rs`.
- Client: `src/sync.rs`, `src/service.rs`, `src/bindings.rs`, `src/messages.rs`,
  `src/domain.rs`, `src/cli.rs`, `src/client/http.rs`, `src/main.rs`,
  `src/workers.rs`.
- Backup and server: `src/backup.rs`, `src/server/purge.rs`, `src/server/mod.rs`,
  `src/server/routes/channels.rs`, `src/server/http.rs`.
- Tests: `tests/server_deletions.rs` (new), `tests/restore_regression.rs` (new),
  `tests/backup.rs`, `tests/cli.rs`, `tests/journal_schema.rs`,
  `tests/lifecycle_admin.rs`, `tests/queue.rs`, `tests/server_purge.rs`,
  `tests/service.rs`, `tests/support/server.rs`, `tests/sync.rs`.
- Docs: `README.md`, `docs/agents.md`, `docs/digitalocean.md`,
  `docs/experience.md`, `docs/hld/16-development-backlog.md`, `docs/removal.md`,
  `docs/retention.md`, `docs/system.md`.
- `docs/sprints/BACKLOG.md` and `docs/sprints/CURRENT_SPRINT.md` were already
  modified by the sprint claim before this story and were not edited here.
  `docs/sprints/as-built/` and `.claude/plans/` were not edited (integrator-owned).

Confirmed sound:
- **Local schema 12 only, no server migration (S7-R1).** `src/schema_012.sql`
  adds `sync_quarantine` (PK `(channel_id, operation_id)`, sender/operation/message
  IDs, generation, digest, replay payload, staged manifest, original queue state
  and reason, quarantine reason `server_regression|generation_regression|channel_purged`)
  and `sync_quarantine_by_channel`; it recreates `channels_generation_monotonic` so
  only a statement carrying `last_error='server_regression'` may lower a
  generation. The local journal moves 11→12; server schema stays 12 from F-041 and
  migrations 001–012 are untouched. `tests/journal_schema.rs` proves a schema-1
  fixture upgrades to 12 and stays there across restarts; unit tests cover an
  incomplete 12 and the trigger.
- **Deletion records and backup reconciliation (S7-R2 decisions 18–20, S7-R10).**
  `backup create` exports the durable `channel_tombstones` as a versioned
  `deletions.jsonl` and records `deletions_available` and `deletions_count` in
  `manifest.json`; `deletions_available:true` even for a version-only log makes an
  empty log authoritative for that snapshot. `postquay backup deletions --config
  PATH --out FILE` writes the same log from a read-only connection at mode 0600.
  `backup restore --deletions PATH` verifies both version headers and digests,
  merges the independent log over the set's log, refuses `deletions_unavailable`
  (exit 2) when the set has unknown history and no independent log, refuses
  `deletions_invalid` for a malformed record or a leftover row/file, reports
  `deletions`, `deletions_available` and `deletions_pending`, and writes
  `pending-deletions.jsonl` (0600) into the restored tree before the rename. A
  pre-012 set still restores and migrates.
- **Startup reconciliation (S7-R9).** `serve` runs migrations, then
  `purge::reconcile_deletion` for every pending record before printing readiness:
  it sets the lifecycle row to `purging` (inserting it defensively when an old set
  predates 011), reuses F-041's revoke/delete/file routine, verifies zero rows and
  files, inserts the tombstone idempotently and deletes the channel and lifecycle
  rows. `purged` is never stored. The pending file is renamed to
  `deletions-applied.jsonl` (0600); the readiness line carries `deletions_applied`
  and `deletions_unverified:false`. A leftover row or file fails startup with
  `deletions_invalid` instead of serving purged content. `tests/server_deletions.rs`
  proves a real purge reaches a later backup, the restored server applies it
  before readiness, and no channel/message/event/membership/file survives.
- **Proof of purge and 404 handling (S7-R6).** `GET /v1/channels/{id}/tombstone`
  answers an active organisation member with IDs, generation, timestamps and
  `outcome` only; a live channel is `200 present`, a purged channel is
  `200 removed`, and another organisation or an unknown channel is the uniform
  `404`. The daemon treats only `200 removed` as proof. A `404` marks the channel
  `membership_revoked`, stops syncing (`desired_state='stopped'`), moves queued
  and uncertain rows to held drafts with `membership_revoked` (already-held
  drafts keep their reason), and performs no destructive cleanup; bindings and
  history stay. A 401/403/429/5xx or
  transport failure is inconclusive: the probe retries with a 30 s backoff and
  nothing replays. Unit tests cover the 404 hold and each inconclusive status.
- **Local handling of a confirmed purge (S7-R7).** `bindings::apply_purged` runs
  one transaction that stops the channel, deletes its bindings, sets
  `observed_state='purged'` and `last_error='channel_purged'`, raises the
  generation to the tombstone's value and moves every queued, uncertain and held
  row into `sync_quarantine` with `channel_purged`; spool files and
  `upload_progress` are kept, local history stays readable, and notifications are
  suppressed by the stopped channel. `channel start` and reattach refuse
  `channel_purged` (exit 3); F-039 cache removal is allowed only when the
  quarantine count is zero.
- **Regression detection before replay (S7-R8, decisions 22–23).** `src/sync.rs`
  detects a page or snapshot head below the local cursor, or a generation below
  the local generation, before the duplicate and silent-complete branches. The
  daemon quarantines every queued, uncertain and held row, deletes local events
  above the restored head, rewinds the cursor to the member's visible boundary
  but never above the restored head, sets `state='snapshot'`, adopts the restored
  generation in the same transaction as `last_error='server_regression'`, and
  schedules a fixed-head snapshot rebuild. Accepted messages, receipts and
  history are kept. The daemon probes the tombstone and checks the regression on
  start, reconnect and re-login before any queue replay; a channel without a
  probe or a held channel never replays. A purged channel also discards an
  in-flight events or snapshot page, so a stale page cannot resurrect content.
  `tests/restore_regression.rs` proves a restored server reports a head below a
  device cursor and a new message that reuses an already-passed sequence is
  replayed exactly once; the daemon unit test proves the same end-to-end with
  quarantine, event deletion, generation adoption and the snapshot rebuild.
- **Queue surface and exit codes.** `queue list` adds `quarantined` and
  `quarantined_count` with IDs, state, source state and reason only (no body,
  subject or payload); `queue discard` removes a quarantined row and its
  `upload_progress` by full operation ID; `queue resubmit` refuses a quarantined
  row before any remote lookup with `server_regression` (exit 6) or
  `channel_purged` (exit 3). The CLI exit mapping now agrees with
  `ErrorBody::exit_code` for both codes, and `docs/agents.md` records the mapping.
- **Privacy and platform.** Tombstones, deletion records, readiness counts and
  quarantine listings carry IDs, integers, timestamps and state words only; no
  body, subject, name, path or member identity. Tests use synthetic accounts, an
  in-process OIDC issuer, disposable databases and fixture edits on a stopped
  server's SQLite database (S7-R11); no production clock override, environment
  variable or hidden flag exists (R1). Linux is exercised natively; macOS ARM64
  and Windows x64 are strict cross Clippy only, with native acceptance deferred
  to F-065.

Issues found and fixed during this pass:
1. **High, fixed.** `src/cli.rs` `service_exit_code` did not know
   `server_regression` or `channel_purged`, so `queue resubmit` exited 2 while the
   documented contract and `ErrorBody::exit_code` say 6 and 3. Both codes are now
   mapped; `tests/queue.rs` asserts the process status.
2. **High, fixed.** `apply_tombstone`'s 404 branch only wrote `last_error` on the
   channel and cursor, leaving the channel running and its unsent rows queued
   (violating S7-R6). It now stops the channel and moves queued and uncertain
   rows to held drafts with `membership_revoked`, without deleting bindings,
   history, spool or `upload_progress`.
3. **Medium, fixed.** `sync::ingest_events`/`ingest_snapshot` guarded a detached
   channel but not a purged one, so an in-flight page fetched before the tombstone
   could still store content after the local stop. Both now return `Detached` for
   a purged channel, with a unit test.
4. **Medium, fixed.** `quarantine_regression` rewound the cursor to
   `visible_from_seq - 1` unconditionally; a member who joined after the restored
   snapshot could be left above the restored head and re-trigger a regression
   forever. The rewind is now bounded by the restored head, with a unit test.
5. **Medium, fixed.** `background_queue_reconcile` reinserted `reconcile_due` even
   when a profile had no queued or uncertain rows, keeping it perpetually due.
   It now continues when `entries` is empty and reinserts only when rows exist but
   no channel has been purge-checked.
6. **Low, fixed.** The manifest lacked `deletions_count` and the restore report
   lacked `deletions_pending`; both are now written (the count defaults to zero
   for a pre-S07 manifest) and reported.
7. **Low, fixed.** `purge::reconcile_deletion` updated `channel_lifecycle` without
   creating a missing row; a pre-011 channel would never reach `purging`. It now
   inserts the row defensively with `ON CONFLICT(channel_id) DO UPDATE`.
8. **Low, fixed (test).** The new restore-regression test assumed the channel head
   equalled the number of published messages; the head also counts session events.
   It now reads the pinned head from the live server before the extra publishes.
9. **Low, fixed (test support).** `tests/support/server.rs` now exposes the
   readiness line so the acceptance test can assert `deletions_applied` and
   `deletions_unverified`.
10. **Medium, fixed.** A tombstone probe whose worker reported `Failed` or
    `Panicked` scheduled a retry but did not reinsert the channel into
    `purge_due`, so the probe never ran again until a restart or re-login and
    queue replay stayed blocked. The channel is now kept due, with the same 30 s
    backoff.
11. **Low, added (test).** `tests/cli.rs` now asserts `postquay --help` lists
    `backup deletions` and `--deletions PATH`.

Retests (exact commands and results):
- `cargo fmt --check` — clean.
- `cargo clippy --locked --all-targets -- -D warnings` — exit 0.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -q -- -D warnings` — exit 0.
- `CC_aarch64_apple_darwin=/tmp/opencode/zig-tools/aarch64-apple-darwin-clang AR_aarch64_apple_darwin=/tmp/opencode/zig-tools/aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -q -- -D warnings` — exit 0.
- `cargo test --locked` — exit 0; 1182 passed, 0 failed (884 unit tests in the binary).
- Focused: `cargo test --locked --bin postquay -- sync::` 34 passed;
  `cargo test --locked --test server_deletions` 1 passed;
  `cargo test --locked --test restore_regression` 1 passed;
  `cargo test --locked --test queue` 2 passed;
  `cargo test --locked --test server_purge` 9 passed;
  `cargo test --locked --test backup` 6 passed.
- `python3 scripts/verify.py` — exit 0 (1182 passed, 0 failed; fmt, Clippy,
  build, `git diff --check` and the ledger/skill checks all clean).

Platform limits: Linux is exercised natively, including the real-server purge,
backup and restore flows and the real-binary queue quarantine flow. macOS ARM64
and Windows x64 are strict cross Clippy targets only; native macOS and Windows
acceptance is deferred to F-065. The off-host restore drill and physical-erasure
claims remain operator-run external gaps. The purge tombstone route deliberately
answers active organisation members and does not add a channel-membership check
(S7-R6).

Residual gaps, by design: S08 owns the retention policy for quarantined and
purged local material; F-043 owns the final lifecycle CLI and terminal surface
beyond `backup deletions`.

Verdict: clean
