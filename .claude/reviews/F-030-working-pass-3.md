# F-030 working review, pass 3 (DeepSeek microscope)

Reviewed: the working tree on `sprint/s05` over `15bb817`, including the pass-3 fixes. The full story diff covers 30 tracked files (+5365/−172). This pass changed:
- `src/server/uploads.rs`: lease-gated sweep plan, reclaimed-upload expiry, `expired` publish refusal, sweep tests;
- `src/server/db.rs`: the writer sweep request carries the lease decision;
- `src/server/mod.rs`: lease read before the plan, fail-closed on a failed lease read;
- `src/service.rs`: publish-expiry manifest reset, publish fixtures and tests;
- `src/file_io.rs`: blocking cache submissions for the worker, service-thread `try_send` retained, tests;
- `src/workers.rs`: worker cache calls use the blocking submissions, saturated-queue hydration test;
- `README.md`, `docs/system.md`, `docs/agents.md`, `docs/digitalocean.md`, `docs/retention.md`: sweep, publish-refusal and re-reserve wording.

No new source files. `docs/sprints/as-built/S05/F-030.md` was not edited in this pass (the integrator owns it).

Scope: the F-030 acceptance entry, the two pass-2 findings, S5-R3, S5-R5, S5-R6, S5-R7 and S5-R8, plus stale state, concurrent writes, failed operations, crash recovery, redaction and unsupported platforms across the full diff.

## Findings fixed

1. **High (pass 2 #1): a reclaimed blob stayed referenceable, so a later publish committed an attachment with no bytes and the channel bound was consumed forever.**
   - **Sweep.** `sweep_plan` now takes the lease decision read before the writer transaction. When reclamation is allowed, the same `BEGIN IMMEDIATE` transaction that selects an unreferenced blob moves every owning `complete` upload to `expired` and sets `blob_id = NULL` (the schema CHECK allows this). The immutable `blobs` row stays. With an unexpired lease, the plan selects the candidates but changes no upload state and removes no file; stage cleanup still runs.
   - **Publish.** `insert_published_attachments` maps a reclaimed upload (`state = 'expired'`) to 410 `upload_expired` before any `message_attachments` row. A publish committed before the plan owns a `message_attachments` row, so the plan never selects its blob; a publish after the plan is refused. The writer order closes the plan/publish window.
   - **Bound.** The channel in-flight query counts only `reserved`/`uploading` and completed-but-unpublished uploads, so reclaimed rows stop consuming capacity.
   - **Client.** A publish answered `upload_expired` re-reserves the whole manifest once (`publish_resets`), keeps the spool copies (S5-R4) and publishes again. A second publish expiry, or an outbox row that has itself expired, fails the send and releases the spool. The per-entry chunk-expiry budget is unchanged.
   - **Lease failure.** A lease read that cannot complete fails closed for blob reclamation on that tick; stage cleanup still runs.
   - **Tests.** `a_reclaimed_complete_upload_is_expired_and_a_publish_is_refused` (four completed 256 MiB uploads fill the bound; the sweep expires them with no blob reference; the publish is 410 with no attachment row; the in-flight sum frees; the blob files are removed), `an_unexpired_lease_preserves_a_complete_upload_and_its_file` (state and file preserved under a lease, reclaimed after it is gone), `a_publish_answered_upload_expired_re_reserves_and_publishes`, `a_second_publish_expiry_fails_the_send_and_releases_the_spool_copy` and `a_publish_expiry_on_an_expired_outbox_row_fails_without_reserving`.
2. **Low (pass 2 #2): hydration aborted when the file-pool queue was momentarily full.**
   - `FilePool` gains `append_cache_blocking` and `finalize_cache_blocking`, which use the blocking `SyncSender::send`; the download worker uses them. The non-blocking cache-writer variants were removed so only worker calls can submit them. `try_send` remains for the service-thread jobs (`inspect`, `copy`, `chunk`, `hash_file`, `quarantine`), which still report retryable `service_busy`. A blocked worker holds no journal transaction, so only that hydration waits.
   - **Tests.** `a_blocking_cache_append_waits_for_a_saturated_queue` (pool-level) and `a_download_succeeds_while_the_file_queue_is_saturated` (the worker downloads, verifies and renames while one job runs and the one-slot queue is full).
3. **Process (pass 2 #3).** `docs/sprints/as-built/` was not edited; the untracked note from pass 1 is left for the integrator.

## Acceptance trace through the full diff

- **Corrupt files.** A downloaded file is hashed and size-checked on the file pool; a mismatch is renamed into `cache/quarantine/` and recorded `corrupt` with `digest_mismatch`/`size_mismatch`; a changed verified cache file is quarantined before the row becomes `corrupt`; `agent attachment` refuses a corrupt row with no `path`. Covered by the worker download tests, the file-pool cache tests and `tests/attachments.rs`.
- **Active reservations.** The sweep expires only `reserved`/`uploading` rows whose sliding `expires_at` has passed; an active reservation and its stage survive, and an unexpired lease leaves a complete upload and its blob intact. Covered by `a_sweep_expires_only_due_reservations_and_removes_their_stages` and the lease tests.
- **Evidence.** The resolving client refuses `evidence_unverified` before any server call unless every reference is `verified` in its own journal; a local spool file is re-hashed on the file pool. The server validates channel, thread and committed state inside the resolution transaction and returns 400 `invalid_evidence` with no resolution row. Covered by the service evidence tests, `tests/threads.rs` and `tests/server_uploads.rs`.
- **Stale state and crash recovery.** A reclaimed upload is `expired` with no blob reference and is reset to offset 0 by an idempotent replay; `upload_progress` persists the reset, so a restart resumes the re-upload. If the process dies after the plan but before deletion, the next tick re-selects the still-unreferenced blob row and retries the unlink. A failed unlink leaves the row for the next tick. Covered by the sweep tests and the daemon publish tests.
- **Concurrency.** The plan and a publish are both writer transactions; whichever commits first closes the race. A second hydration is serialised by the per-attachment lock (pass 1), and a full file queue now delays only the worker. Covered by `a_stage_append_never_holds_the_writer_transaction`, the upload-lock test and the saturated-queue tests.
- **Redaction.** Sweep logs and the `maintenance/sweep.json` checkpoint carry counts and timestamps only; lease logs carry the lease ID only; the client reset logs nothing. Covered by the checkpoint assertion and the pass-1 privacy sweeps.
- **Unsupported platforms.** The changes use portable std APIs; Unix-only permission assertions are `cfg(unix)`. Native macOS and Windows acceptance remains F-065; both targets pass strict cross Clippy. No environment-gated test hook was added (R1).
- **No migration.** Server schema stays 7 and local schema stays 9 (S5-R7).

## Retests and evidence

Focused finding tests:
- `cargo test --locked --bin postquay a_reclaimed_complete_upload` — 1 passed.
- `cargo test --locked --bin postquay unexpired_lease` — 2 passed.
- `cargo test --locked --bin postquay publish_expiry` — 2 passed.
- `cargo test --locked --bin postquay a_publish_answered_upload_expired` — 1 passed.
- `cargo test --locked --bin postquay blocking_cache_append` — 1 passed.
- `cargo test --locked --bin postquay a_download_succeeds_while_the_file_queue_is_saturated` — 1 passed.

Regression and integration:
- `cargo test --locked --bin postquay upload` — 39 passed, 0 failed.
- `cargo test --locked --bin postquay` — 655 passed, 0 failed.
- `cargo test --locked --test server_uploads` — 4 passed, 0 failed (includes the 150 MiB resume and evidence tests).
- `cargo test --locked --test attachments` — 5 passed, 0 failed.

Static and full gate:
- `cargo fmt --check` — clean.
- `cargo clippy --locked --all-targets -- -D warnings` — clean.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -- -D warnings` — clean.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -- -D warnings` — clean.
- `python3 scripts/verify.py` — exit 0, 816 passed, 0 failed.

Before the client fix, `a_publish_answered_upload_expired_re_reserves_and_publishes` failed with one reserve instead of two. The sweep tests were added with the plan change and pass.

## Platform limits and known limits

- Linux native tests and the real-server/real-daemon integration tests are the evidence here. macOS ARM64 and Windows x64 are cross-compiled and Clippy-checked, not run natively; native file/hash and lifecycle acceptance remains F-065.
- The full-disk guard and the backup-lease producer remain F-031/F-032; F-030 consumes the lease and ignores an expired or malformed one.
- The publish reset re-reserves the whole manifest because the 410 refusal does not name the reclaimed entry; the spool copies are still present and the budget is one publish reset per send. This is bounded by the 24 h outbox expiry.
- The stage selection re-reads every terminal `uploads` row each tick; rows are never deleted before S07, so repeated unlinks are `NotFound` no-ops. It is a pilot-scale cost with no correctness effect.

Verdict: clean
