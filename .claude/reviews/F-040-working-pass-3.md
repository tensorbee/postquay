# F-040 working review, pass 3 (DeepSeek fix pass)

Reviewed: the working tree on `sprint/s07` over `d246b46` (F-039), against `.claude/plans/F-040-design.md`, the binding S07 rulings S7-R1, S7-R3, S7-R4, S7-R8, S7-R9 and S7-R11, `.claude/reviews/F-040-working-pass-2.md`, `docs/removal.md` § Production procedure steps 1 to 4 and step 8, `docs/retention.md` § Decide what qualifies, `docs/system.md` § Durable records and § Publish and replay, `docs/agents.md` § Portable command surface, `docs/experience.md` § Day-to-day controls and § Terminal specification, and `docs/hld/16-development-backlog.md` § F-040.

Scope of this pass: the three pass-2 findings only. No new migration (S7-R1); the local journal stays at 11 and server 011 stays F-040's. No ledger, `docs/sprints/` or `.claude/plans/` file was edited, and no `.claude/sprints/as-built/` note was touched.

Files changed in this fix pass (the rest of the F-040 tree is the pass-1 change set):
- `src/server/schema/010_transitions.sql` — reverted to its shipped bytes (no diff against HEAD).
- `src/server/sync.rs`, `src/server/routes/channels.rs`, `src/server/membership.rs` — snapshot lifecycle phase.
- `src/sync.rs` — ordered lifecycle events and snapshot phase handling.
- `src/messages.rs` — archived barrier and archive-hold helper.
- `src/workers.rs` — `channel_not_open` refusal mapping and the archived hold flag.
- `src/service.rs` — queue-outcome and upload refusal handling.
- `tests/server_sync.rs`, `tests/server_lifecycle.rs` — route-level phase assertions.
- `README.md`, `docs/agents.md`, `docs/experience.md`, `docs/removal.md`, `docs/system.md`, `docs/hld/16-development-backlog.md` — the implemented hold and snapshot behaviour.

## Findings from pass 2 and their fixes

**1. Medium — an offline device's queued work was marked failed, not held, when it reconnected to an archived channel.**

Fixed exactly as requested:
- `src/workers.rs`: `held_reason` now maps a `channel_not_open` refusal to the channel-scoped hold reason `stale_generation`; `archived_refusal` recognises the same code. `QueueOutcome::Held` carries `archived: bool`, and `queue_reconcile` marks the channel blocked and archived after the first such refusal, so later rows for that channel are held without another receipt lookup or publish.
- `src/messages.rs`: `barrier_for` treats an observed `archived` channel as a `stale_generation` barrier (the rest of the queue is held locally before any request), and the new `hold_draft_archived` moves one row to `held_drafts` as `stale_generation` and records `desired_state='stopped'`, `observed_state='archived'` in the same transaction via `mark_archived_in_transaction`. `hold_draft` and its reasons are unchanged, so local schema 11 still has no archive reason (S7-R1).
- `src/service.rs`: `apply_queue_outcomes` uses `hold_draft_archived` for an archived refusal; the plain publish, resubmit and attachment upload paths (`handle_failure`, now taking the archived flag) do the same, so an attachment publish refused `channel_not_open` keeps its `upload_progress` and spool copy and is never marked `failed`.

Tests (written first and observed red before the fix):
- `workers::tests::a_channel_not_open_refusal_holds_the_channel_queue_as_stale_generation` — both queued rows end `Held { reason: "stale_generation", archived: true }`, one publish and one receipt lookup only, status `Connected`.
- `service::tests::an_archived_refusal_holds_the_queue_and_never_fails_it` — a queued and an uncertain row end in `held_drafts` as `stale_generation`, the channel is `stopped`/`archived`, no outbox row is left or failed, and a simulated restore (new generation, `observed_state='stopped'`) leaves the held rows unreplayed.
- `service::tests::a_publish_refused_channel_not_open_holds_the_attachment_and_keeps_its_spool` — the upload completes but the publish is refused once; the row is held `stale_generation`, `upload_progress` and spool survive, nothing is `failed` or published, the channel records the archive, and a later restore does not replay it. The synthetic server gained a test-only `not_open_publishes` counter in `UploadRemote` (inside `#[cfg(test)]`; no production hook, R1).
- `messages::tests::an_observed_archive_is_a_local_stale_generation_barrier` — the barrier holds the queue before any request and `hold_draft_archived` records the phase and holds the row in one transaction.

**2. Medium — the client applied archive and restore by presence, not by order, and a snapshot never carried the phase.**

Fixed:
- `src/sync.rs`: `ingest_events` now records the last lifecycle event in sequence order and applies it once, so a page holding `channel_archived`, `channel_restored`, `channel_archived` leaves the channel archived and stopped. `SnapshotPage` gains `phase`, parsed strictly as `open` or `archived`; on the final snapshot page `ingest_snapshot` records `archived`/`stopped` for an archived phase, clears an observed archive to `stopped` (never `running`) when the snapshot reports `open`, and holds queued/uncertain rows older than the snapshot generation in both cases.
- `src/server/sync.rs`: `SnapshotPage` carries the channel lifecycle phase, read through the existing `COALESCE(l.phase, c.state)` path. `src/server/membership.rs`: `resolve_channel` now selects the phase with a `LEFT JOIN channel_lifecycle`, so the snapshot and every other resolver share one phase read. `src/server/routes/channels.rs`: the snapshot response adds `"phase"`.

Tests:
- `sync::tests::the_last_lifecycle_event_on_a_page_wins` — the three-event page leaves `observed_state='archived'`, `desired_state='stopped'`, the page generation, and the older row held as `stale_generation`.
- `sync::tests::a_snapshot_rebuild_of_an_archived_channel_stops_it_and_holds_old_work` — a snapshot with `phase: "archived"` stops the channel, records the generation and holds the older row.
- `sync::tests::a_snapshot_reporting_open_clears_an_observed_archive_without_starting` — a snapshot with `phase: "open"` clears `observed_state='archived'` to `stopped` and leaves `desired_state='stopped'`.
- `server::sync::tests::a_snapshot_reports_the_channel_lifecycle_phase` — the page reads `open`, then `archived` after a lifecycle phase change.
- `tests/server_sync.rs` asserts `snapshot["phase"] == "open"`; `tests/server_lifecycle.rs` asserts `phase: "archived"` with generation 2 after the real archive and `phase: "open"` with generation 3 after the real restore.

**3. Low — an applied migration file was edited.**

`src/server/schema/010_transitions.sql` is reverted to its shipped bytes; `git diff` against HEAD is empty for that file. Server 011 ownership remains recorded in `011_lifecycle.sql`'s own header.

## Self-review of the fix

Traced every clause of the acceptance text again: archive during upload (server refusal list plus the new attachment-hold test), stale writes after restore (server `stale_generation` plus held rows that are never replayed), isolated channels and no automatic coordinator reinstatement (server lifecycle test, restore vacancy, client stays stopped). Checked the fix for stale state (the archived barrier is read from the journal, not a cached flag), concurrent writes (`hold_draft_archived` is one transaction; the reconcile re-reads each row and blocks the channel after the first refusal), failed operations (a hold error returns the journal error and leaves the row queued for the next pass), crash recovery (the held row and the archived phase commit together), redaction (the new writes are IDs, state words and timestamps only; no body, subject, path, token or secret) and unsupported platforms (local channels never reach these paths). One known limit is recorded below: a future `purging` phase would be refused by the strict client parser as `invalid_remote_response`; F-041 owns that phase and its client handling.

Retests (exact commands and results):
- `cargo fmt --check` — clean.
- `cargo clippy --locked --all-targets -- -D warnings` — exit 0.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -q -- -D warnings` — exit 0.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -q -- -D warnings` — exit 0.
- `cargo test --locked` — exit 0; 54 `test result: ok` lines, 1122 passed, 0 failed. Focused evidence: `cargo test --locked --test server_lifecycle` (7 passed), `cargo test --locked --test server_sync` (2 passed), and the eight new unit tests each passed.
- `python3 scripts/verify.py` — exit 0 (ledger checks, skill drift, workflow unit tests, Python preview tests, formatting, Clippy, build and the full test suite).

Platform limits: Linux is exercised natively, including the real-binary lifecycle flow inside a disposable Secret Service (`tests/lifecycle_admin.rs`). macOS ARM64 and Windows x64 are strict cross Clippy only; native lifecycle and replay acceptance remains F-065. The disposable Secret Service test prints `SKIPPED: no disposable Secret Service` when `dbus-run-session` or `gnome-keyring-daemon` is absent and never touches the developer keyring. No live channel, identity provider, keyring or agent message was contacted; all fixtures are synthetic and disposable.

Verdict: clean
