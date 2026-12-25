# F-044 working review, pass 1 (DeepSeek implementation review)

Reviewed: the working tree on `sprint/s08` against `.claude/plans/F-044-design.md`,
the binding S08 rulings (S8-R1, S8-R2, S8-R3, S8-R4, S8-R5, S8-R11 and S8-R12),
`docs/retention.md` § Decide what qualifies, § Preview and commit and
§ Synchronisation and recovery, `docs/removal.md` § Production procedure steps 1
and 8, `docs/system.md` § Durable records and § Publish and replay,
`docs/agents.md` § Operator workflow and § Portable command surface,
`docs/experience.md` § Day-to-day controls and § Terminal specification,
`docs/coordination.md` § Handover protocol, and
`docs/hld/16-development-backlog.md` § F-044.

Changed files (26 tracked modified plus 6 new):
- Engine and local adapter: `src/retention.rs` (new).
- Server: `src/server/retention.rs` (new), `src/server/routes/retention.rs`
  (new), `src/server/schema/013_retention.sql` (new), `src/server/migrate.rs`,
  `src/server/db.rs`, `src/server/error.rs`, `src/server/http.rs`,
  `src/server/routes/mod.rs`, `src/server/routes/channels.rs`,
  `src/server/sync.rs`, `src/server/mod.rs`.
- Client and surface: `src/service.rs`, `src/workers.rs`, `src/client/http.rs`,
  `src/sync.rs`, `src/cli.rs`, `src/domain.rs`, `src/tui.rs`, `src/ui.rs`,
  `src/main.rs`, `Cargo.toml`.
- Tests: `tests/server_retention.rs` (new), `tests/retention_eligibility.rs`
  (new), `tests/cli.rs`, `tests/service.rs`, `tests/tui.rs`,
  `tests/server_sync.rs`, `tests/server.rs`, `tests/auth.rs`, `tests/backup.rs`,
  `tests/support/server.rs`, `tests/server_account_leave.rs`,
  `tests/server_leave.rs`, `tests/server_lifecycle.rs`,
  `tests/server_transfers.rs`.
- Docs: `README.md`, `docs/agents.md`, `docs/coordination.md`,
  `docs/experience.md`, `docs/hld/16-development-backlog.md`,
  `docs/removal.md`, `docs/retention.md`, `docs/system.md`.
- `docs/sprints/BACKLOG.md` and `docs/sprints/CURRENT_SPRINT.md` were already
  modified by the sprint claim before this story and were not edited here.
  `docs/sprints/as-built/`, `AS_BUILT.md`, `SPRINT_PLAN.md`,
  `SPRINT_TRACKER.md` and `.claude/plans/` were not edited (integrator-owned);
  the as-built evidence note is left to the integrator.

Confirmed sound:
- **Ownership and migrations (S8-R1).** F-044 owns server 013 and adds no local
  migration. `src/server/schema/013_retention.sql` adds `channel_retention`
  (revision 0 backfilled for every channel and kept by the
  `channels_retention_row` trigger), `retention_previews`, `retention_audit`,
  the two preview indexes and `messages_by_thread`. `SCHEMA_VERSION` is 13, the
  migration list and V13 validation cover the tables, indexes, columns and
  trigger, and a failed 013 leaves 12 intact (unit test). The local journal
  stays at schema 12.
- **Server-assigned commit time (S8-R5).** The server writes
  `messages.created_at` from its injected clock; the sync ingest copies that
  same value into the local `messages.created_at`; the engine compares only
  that column and never a client-supplied time. The relative age is resolved
  once with the server clock.
- **Strict boundaries.** A message at exactly the cutoff is excluded as
  `recent_activity`; a reply at or after the cutoff keeps the whole parent
  chain; a sequence above the high-water mark is excluded. `recent_activity`
  was added as a named reason because a resolution at the cutoff leaves the
  derived state `resolved` while the thread must still not be trimmed.
- **Named reasons and precedence.** One pure engine derives each thread's state
  with `threads::derive_state` and counts each exclusion once in a fixed
  precedence: `legal_hold`, `recent_activity`, the non-resolved states,
  reserved `pinned`/`disputed`, `active_claim`, `effect_in_progress`,
  `effect_uncertain`, `active_transfer`, `unexpired_preview`, `override_scope`,
  `handover_ref`, `requester_departed`, then the local-only reasons. `active_duty`
  and `referenced_file` are reserved at zero for the documented channel-level
  and unique-blob cases.
- **Byte accounting.** Each unique blob, spool or cache key counts once and only
  when no retained message references it; no name, subject, body or path enters
  the count. The eligible set is bound by a SHA-256 digest of the sorted thread
  IDs.
- **Server preview (S8-R2, S8-R4, S8-R11).** `POST
  /v1/admin/channels/{channel_id}/history/preview` validates exactly one time
  selector, refuses an agent-session body with `operator_forbidden`, requires an
  active channel or organisation administrator with a sign-in inside 600 s,
  refuses an archived/purging channel with `channel_not_open`, returns the
  uniform 404 across organisations, refuses legal hold with
  `retention_blocked {reason:"legal_hold"}`, and returns `empty:true` with no
  ticket for an empty candidate set. Otherwise one `BEGIN IMMEDIATE` writes one
  ticket row and one content-free `retention_audit` row, binds actor, channel,
  generation, revision, cutoff, high-water mark and digest for 15 minutes, and
  returns the phrase `TRIM <name> <count>` with the content-free impact and
  devices. `GET .../retention` is the admin status read. The route merges the
  backup lease count and reports `backup_expiry:null` /
  `backup_expiry_known:false`.
- **Local preview.** IPC `history_preview` reads the journal in one read
  transaction, runs the same engine, reports counts, reasons, unique bytes and
  the local pending/spool block, and stores a ticket only in the daemon's
  memory for 15 minutes (one per profile and channel, 64 KiB bound), lost on
  restart. A local scope on a local-only channel is `unsupported`, a purged
  channel is `channel_purged` and a revoked membership is
  `membership_revoked`.
- **Command surface and agent refusal (S8-R3, S8-R12).** `postquay history
  preview --channel NAME_OR_ID [--profile NAME] --scope local|server
  (--before UTC | --older-than AGE) [--attachments-only] --json` is routed and
  validated before dispatch; the local form keeps the 2 s budget and the server
  form joins the deferred 80 s budget. Every `history` command is refused in an
  approved agent session with `operator_forbidden`; the CLI unit test and the
  help text cover it. The new codes and exits (`retention_blocked`,
  `trim_in_progress`, `stale_preview`, `thread_retired`, `content_unavailable`,
  `job_not_cancellable`, `preview_too_large`) are mapped in `src/domain.rs`.
- **Terminal.** `Z` opens History and auto-runs a local preview on a remote
  profile channel; `L`, `S`, `R` and `Esc` behave as documented; the screen
  renders only content-free fields and never submits a trim. The unit test and a
  new live-PTY refusal test cover it.
- **Pages.** `/events` and `/snapshot` carry `retention_revision`; the client
  parses it with a default of 0 and bounds a negative value.

Issues found and fixed during review:
1. **Medium, fixed.** The local adapter mapped queued, uncertain and held
   `message_id` values to threads, but a pending reply's own message is not
   committed, so the parent thread was never protected. It now reads the replay
   payload's `parent_id` and maps it to the parent thread; a new assertion in the
   migrated-journal test inserts a queued reply and expects `queued_work:1`.
2. **Low, fixed.** A local scope on a local-only channel returned
   `unsupported_command` (the generic CLI refusal) instead of the documented
   `unsupported` (exit 2). Added `ErrorBody::unsupported_history()` and used it;
   `tests/service.rs` now asserts `unsupported`.
3. **Low, fixed.** Several server-schema assertions in existing tests still
   expected version 12 (`tests/server.rs`, `tests/auth.rs`, `tests/backup.rs`,
   `tests/support/server.rs`, `tests/server_account_leave.rs`,
   `tests/server_leave.rs`, `tests/server_lifecycle.rs`,
   `tests/server_transfers.rs`). They now expect 13, and the backup
   older-schema fixture drops the 013 objects and trigger before setting
   `user_version = 6`.
4. **Low, fixed.** Clippy `too_many_arguments` and `type_complexity` in the new
   code were fixed with targeted `#[allow]` attributes where the shape is
   deliberate (a ticket binding and a table of barrier mutators); the native and
   both cross-target Clippy runs are clean.

Retests (mine):
- `cargo test --locked` — 915 unit tests plus the integration suites, 1236
  passing test results, 0 failed.
- `cargo test --locked --bin postquay retention::` — 11 passed.
- `cargo test --locked --bin postquay migrate::` — 46 passed.
- `cargo test --locked --test server_retention` — 4 passed.
- `cargo test --locked --test retention_eligibility` — 3 passed.
- `cargo test --locked --test cli` — 18 passed.
- `cargo test --locked --test service` — 29 passed.
- `cargo test --locked --test tui` — 11 passed.
- `cargo test --locked --test server_sync` — 2 passed.
- `cargo test --locked --test backup` — 7 passed.
- `cargo fmt --check` — exit 0.
- `cargo clippy --locked --all-targets -- -D warnings` — exit 0.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -- -D warnings` — exit 0.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -- -D warnings` — exit 0.
- `python3 scripts/verify.py` — exit 0; full suite green and
  `git diff --check`/`git diff --cached --check` clean.

Residual gaps, unchanged:
- F-046 owns the trim apply path and the `stale_preview`/`trim_in_progress`
  producers; F-044 only mints the ticket and audit row.
- F-045 owns local cache eviction; F-044 previews only.
- The as-built evidence file under `docs/sprints/as-built/S08/` is
  integrator-owned and was not written here.
- F-065 native macOS and Windows retention, service and PTY acceptance.
- The S5-O1 live pilot and off-host restore remain operator runbook steps.

Verdict: clean
