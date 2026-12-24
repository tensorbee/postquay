# F-039 working review, pass 3 (DeepSeek fix pass)

Reviewed: the working tree on `sprint/s07` over `df7870b`, uncommitted, after pass 2 (`.claude/reviews/F-039-working-pass-2.md`, Verdict: changes requested). Read against `.claude/plans/F-039-design.md`, S7-R1, S7-R5, S7-R7, S7-R11, `docs/removal.md` § Production procedure steps 1, 2 and 8, `docs/retention.md` § Decide what qualifies and § Synchronisation and recovery, `docs/agents.md` § Operator workflow and § Portable command surface, and the pass 1 review.

Files reviewed in this pass (all changed and new files of the story, with the pass-3 deltas called out):

- `src/bindings.rs` — new `channel_detached` guard (1512).
- `src/sync.rs` — `Detached` variants in `IngestResult`/`SnapshotResult` (101, 116), guards in `ingest_events` (717) and `ingest_snapshot` (861), plus a unit test.
- `src/attachments.rs` — new `reset_hydration` (234).
- `src/service.rs` — `settle_hydration` (2674), `PendingHydration::apply`/`fail_download`, `channel_detach` handler (4670), `session_background_for` (10940), `release_leases_for` (11072), `apply_events_page` (11251), `apply_snapshot_page` (11347), `drain_worker_events` (11457), and four new unit tests.
- `tests/detach.rs` — new Linux acceptance test `detach_releases_a_held_claim_and_succeeds_offline` (1396).
- `docs/removal.md`, `docs/agents.md` — export semantics.
- The remaining story files from pass 1 (`src/schema_011.sql`, `src/journal.rs`, `src/messages.rs`, `src/cli.rs`, `src/domain.rs`, `src/client/http.rs`, `src/workers.rs`, `src/server/*`, `src/server/account_leave.rs`, `tests/server_account_leave.rs`, `tests/cli.rs`, `tests/journal_schema.rs`, `tests/service.rs`, `README.md`, `docs/coordination.md`, `docs/experience.md`, `docs/retention.md`, `docs/system.md`, `docs/hld/16-development-backlog.md`) were re-read for interactions with the fix and are unchanged in this pass.

Scope: fix pass only. The three pass-2 findings, plus the stale-state details they expose; no widening into F-040 to F-043.

## Findings and fixes

### 1. Medium — an in-flight sync or hydration result was applied after detach

**Fix.** A detached channel now accepts no server result.

- `bindings::channel_detached` reads `channels.detached_at` and is safe inside a writer transaction.
- `sync::ingest_events` and `sync::ingest_snapshot` return the new `Detached` result and write nothing, with a precheck and a recheck inside the applying transaction (`BEGIN`/`IMMEDIATE` boundary of the ingest transaction). The cursor, messages, events and channel generation stay untouched.
- `apply_events_page`/`apply_snapshot_page` check `detached_at` before any status handling, so a 200 page is discarded and a 409/410/429 cannot write cursor state either; the runtime's pending hint and follow-up are dropped.
- `PendingHydration` settles through `settle_hydration`, which checks `detached_at` and performs the state write in one short `BEGIN IMMEDIATE` transaction. On a detached channel the optimistic `hydrating` row returns to `remote` (retryable after reattach) and the downloaded cache file (verified path or quarantine path) is removed on the file pool. A failed or timed-out hydration is treated the same way. `WorkerEvent::DownloadProgress` writes only while the channel is attached.
- `drain_worker_events` drops hints and ready rows for a detached channel, so no fetch is scheduled for a channel that has stopped syncing.

Tests (written first, then the fix):

- `sync::tests::a_detached_channel_discards_an_in_flight_events_or_snapshot_page` (src/sync.rs:1865): a detached channel returns `Detached` for both page kinds, stores no event or message and keeps the cursor and state.
- `service::tests::a_detached_channel_discards_an_in_flight_sync_page_with_or_without_cache_removal` (src/service.rs:19864): a full events page delivered after detach writes nothing and keeps `last_seq`/`state` both with the cache-removal cursor (`2`, `snapshot`) and without it (`5`, `idle`); the hint is dropped.
- `service::tests::a_detached_channel_discards_a_hydration_result_and_removes_the_cache_file` (src/service.rs:19425): a verified result resets the row to `remote`, stores no cache path, returns `channel_detached` and deletes the cache file; a corrupt result on a `--remove-cache`-deleted row also deletes the quarantined file and repopulates no row.

### 2. Medium — detach skipped the server cleanup that `channel stop` performs

**Fix.** `channel_detach` captures the remote session target and every active lease **before** its transaction (the transaction deletes the bindings, and `--remove-cache` deletes the local claim rows), replies first, and then queues the same best-effort jobs as `channel stop`:

- `release_leases_for` submits one `ReleaseLease` per captured active lease.
- `session_background_for` submits the `EndSession` job.
- `release_channel_leases` and `session_background` now resolve the target and delegate, so `channel stop` keeps its behaviour.
- The detach reply is sent before the background jobs are queued; a signed-out, locked or offline profile skips both steps, so detach still succeeds immediately with no network and never waits. No network call is made on the detach path itself.

Tests:

- `service::tests::detaching_a_running_channel_queues_the_same_lease_release_and_session_end_as_stop` (src/service.rs:19999): a running remote channel whose agent holds an active claim detaches as `ReplyThenBackground` with one `ReleaseLease` for that lease and one `Session` end; the channel is `stopped`/`detached`. The same test proves a signed-out profile detaches with an empty background set and `observed_state='detached'`.
- `tests/detach.rs::acceptance::detach_releases_a_held_claim_and_succeeds_offline` (tests/detach.rs:1396), Linux only inside a disposable Secret Service and against the real `postquay serve`: after `agent claim`, a raw IPC `channel_detach` succeeds, the local lease reaches `released` (the server accepted the release), the bindings are gone, the server generation is unchanged, and a second running channel detaches after the server is stopped in under the local reply budget.

### 3. Low — export carries the manifest, not the attachment bytes, and the docs did not say so

**Fix.** `docs/removal.md` (choice table and production procedure step 2) and `docs/agents.md` (the `channel_detach` command contract) now state that `--export` writes the send fields and the staged manifest only, never the attachment bytes; `--keep-held` is the choice that preserves spool files, while `--discard-pending` deletes them after the export copy is written. `channel detach --help` is F-043's CLI spelling under S7-R2 (decision 24), so F-039 records the semantics in the shared documentation and the command contract that help text will use rather than adding the CLI in this story.

## Issues found and fixed during this review

- Capturing only the target was not enough: `--remove-cache` deletes `claim_leases` inside the detach transaction, so a post-detach `active_leases` lookup would release nothing. The handler captures the leases before the transaction and passes them to `release_leases_for`.
- Discarding a hydration result while leaving the row `hydrating` would have shown a permanent `hydrating` state after reattach. The detached branch now resets that row to `remote` in the same short transaction.
- `WorkerEvent::DownloadProgress` could still write a progress offset to a `hydrating` row after detach; the update now requires an attached channel.
- Hints and ready rows for a detached channel are dropped, so a stale hint cannot schedule a fetch that would only be discarded.
- The export note is duplicated in the two places an operator reads (removal procedure and command contract) so the two cannot drift.

## Retests and evidence

- `cargo fmt --check` — exit 0.
- `cargo clippy --locked --all-targets -- -D warnings` — exit 0.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -q -- -D warnings` — exit 0.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -q -- -D warnings` — exit 0.
- Focused: `cargo test --locked --bin postquay a_detached_channel_discards` — 3 passed; `cargo test --locked --bin postquay detaching_a_running_channel` — 1 passed; `cargo test --locked --test detach` — 8 passed (including the Linux acceptance test).
- `cargo test --locked` — main binary 824 passed, `tests/detach.rs` 8 passed, all other suites 0 failed.
- `python3 scripts/verify.py` — exit 0 (ledger and skill checks, Python tests, formatting, native Clippy, build, all Rust tests and `git diff --check`).
- No new production environment hooks, flags or clock overrides (R1). No migration change: local 11 and server 010 remain as in pass 1 (S7-R1). No ledger or as-built file was edited.

## Platform limits

Linux is exercised natively, including the real-server detach/claim release acceptance test inside a disposable Secret Service. macOS ARM64 and Windows x64 are strict cross Clippy only; the acceptance module is `cfg(target_os = "linux")` and the production code is platform-neutral. Native macOS and Windows acceptance remains deferred to F-065.

Verdict: clean
