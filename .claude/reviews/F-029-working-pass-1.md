# F-029 working review, pass 1 (implementer)

Reviewer: DeepSeek (owner `deepseek`), implementer. Reviewed: the uncommitted working tree on `sprint/s05` against `.claude/plans/F-029-design.md`, the S5 rulings (S5-R1, S5-R2, S5-R3, S5-R4, S5-R7, S5-R8), the acceptance entry and the existing F-023/F-026/F-028 code. No sub-agents and no writing Git commands were used. The pre-existing edits to `docs/sprints/BACKLOG.md` and `docs/sprints/CURRENT_SPRINT.md` were not touched. All data is synthetic and disposable; no live channel, real credential, identity provider or paid host was contacted.

## Scope

The full story diff, including new files:

| Area | Files |
|---|---|
| Server schema and migration | `src/server/schema/007_uploads.sql`, `src/server/migrate.rs` |
| Server upload logic and routes | `src/server/uploads.rs`, `src/server/routes/uploads.rs`, `src/server/http.rs`, `src/server/db.rs`, `src/server/error.rs`, `src/server/mod.rs` |
| Publish and page JSON | `src/server/messages.rs`, `src/server/routes/messages.rs`, `src/server/membership.rs`, `src/server/sync.rs` |
| Local schema and journal | `src/schema_009.sql`, `src/journal.rs` |
| Client transport | `src/client/http.rs`, `src/workers.rs`, `src/file_io.rs` |
| Client state machine | `src/service.rs`, `src/messages.rs` |
| Codes and CLI/help | `src/domain.rs`, `src/cli.rs` |
| Tests | `tests/server_uploads.rs`, `tests/support/proxy.rs`, `tests/support/server.rs`, `tests/server.rs`, `tests/auth.rs`, `tests/journal_schema.rs`, `tests/service.rs` |
| Docs | `README.md`, `docs/system.md`, `docs/digitalocean.md`, `docs/agents.md`, `docs/experience.md`, `docs/retention.md`, `docs/removal.md` |

Out of scope and unchanged: F-030's `agent attachment` command, explicit hydration, verification-state exposure and corrupt quarantine; F-031's deployment package and full-disk runbook; F-032 backup/restore; S07 archive/purge; S08 retention; encryption at rest.

## Acceptance trace

- **Two-phase send (S5-R2).** `service::tests::a_remote_send_with_attachments_commits_uploading_before_any_transfer` proves the command commits one outbox row, one spool row and one `upload_progress` row, writes no local message and answers `state:"uploading"`, exit 0, with `operation_id`, `message_id` and `upload:{offset,size}` before any network call. `a_remote_send_with_attachments_without_consent_is_refused_before_any_copy` proves a known-offline profile without `allow_queue` is refused `remote_unavailable` with no spool, outbox or progress.
- **Resume after a broken chunk (S5-R2/S5-R3).** `service::tests::a_remote_upload_resumes_after_a_broken_chunk_and_deletes_the_spool_on_accept` drives `PendingUpload` through a mock `RemoteApi`: one forced chunk transport failure, resume through `GET /v1/uploads/{id}`, completion and publish. It asserts the durable offset, the publish manifest, the accepted outbox, and the deletion of the spool row/file and progress only after the accept.
- **Restart after the final chunk.** `a_restart_after_every_chunk_still_schedules_the_publish` covers the crash window after all entries complete but before the publish: `pending_upload_operations` now includes a queued row with complete progress, so the daemon publishes on restart.
- **Barriers and held drafts (S5-R2/S5-R4).** `a_barrier_before_the_first_chunk_holds_the_upload_with_its_progress` sets `channels.observed_state='membership_revoked'` before the first chunk and proves `held_drafts`, the spool copy and `upload_progress` survive. `messages::tests::a_held_attachment_draft_keeps_its_spool_copy_and_upload_progress` proves the same at the journal layer and that an attachment resubmit keeps the original operation ID and durable offset so the daemon resumes instead of re-sending.
- **Spool lifetime (S5-R4).** `a_failed_upload_deletes_its_spool_copy_and_progress` and `an_expired_queued_upload_releases_its_spool_copy_and_progress` prove deletion on failure and expiry; the accept path is covered by the resume test; discard is covered by the existing held-draft test.
- **Premature reconciliation.** `reconciliation_waits_until_every_attachment_entry_is_complete` proves a queued attachment row is not replayed as an empty manifest before its uploads finish.
- **Server offsets and caps (S5-R1).** `tests/server_uploads.rs::offset_checked_upload_publish_and_download` proves one 1 MiB chunk is accepted, 1 MiB + 1 byte is 413 `request_too_large` with no stage growth, an offset mismatch is 409 `upload_offset_mismatch` with the current offset, a lost response is repaired by `GET`, the JSON 128 KiB cap is unchanged, a complete upload cannot be cancelled, an expired reservation is 410 for chunk and completion, cancellation removes the stage, a foreign account gets the uniform 404, a single Range is 206 and a multi-range is 416.
- **Digest failure.** `a_digest_mismatch_discards_the_stage_and_commits_no_blob` proves 400 `upload_digest_mismatch`, a `failed` upload row, no stage file, no blob and no attachment row.
- **150 MiB demonstration.** `a_150_mib_upload_resumes_over_a_broken_link_and_a_revoked_download_stops` runs the real server behind a byte-counting proxy that cuts the upload at 70 MiB, asserts only 70 MiB is committed, resumes, completes, publishes and downloads the full 150 MiB with the size and SHA-256 verified, then revokes the device during an open download and proves the stream stops at the next recheck.
- **Per-chunk and per-stream authorisation (S5-R8).** `src/server/uploads.rs::a_chunk_rechecks_the_channel_generation_and_state` proves a stale generation or archived channel refuses a chunk without moving the durable offset. `a_stream_recheck_fails_after_the_access_token_is_revoked` proves the token row is rechecked, not just its expiry; the existing device/membership revocation test remains green.
- **Migration numbers (S5-R7).** Server schema 7 and local schema 9 are fixed; migration tests cover a real version-6 server and a real version-8 journal, incomplete/newer refusal, failed-migration rollback, immutability triggers and `upload_progress` bounds/cascade.
- **Publish and page JSON.** `insert_published_attachments` verifies the caller, channel, generation, operation, message, manifest index, `complete` state and manifest content inside the message transaction; the events page carries `file_id`, name, size, sha256 and `verified:true`. Unit tests cover incomplete/foreign/mismatched references and duplicate names.

## Issues found and fixed during this pass

1. **A resubmitted attachment row was queued but never scheduled.** `resubmit_commit` originally moved to a fresh operation ID without progress rows, so `resume_uploads` skipped it. It now keeps the original operation ID and durable progress for an attachment row (the server reservation is keyed by it), while a plain row keeps F-026's fresh ID; `queue_resubmit` skips reconciliation for the attachment path. Test: the extended held-draft test.
2. **Reconciliation could publish an empty manifest.** A queued attachment row with incomplete progress was handed to `queue_reconcile`, which builds attachments only from complete progress. `prepare_queue_entries` now skips rows with unfinished entries until `resume_uploads` finishes them. Test: `reconciliation_waits_until_every_attachment_entry_is_complete`.
3. **Expiry leaked the spool copy and progress.** `expire_queued` marked the row failed but nothing released the files. `release_expired_uploads` now deletes the spool rows/files and progress on the daemon tick and on `queue list`; test `an_expired_queued_upload_releases_its_spool_copy_and_progress`.
4. **A revoked access token did not end an open download.** `recheck_stream` only compared `expires_at`. `AuthContext` now carries the token hash from the real extractor, and the stream rechecks the `access_tokens` row (existence, account/device and `revoked_at`) alongside the device grant and membership. Test: `a_stream_recheck_fails_after_the_access_token_is_revoked`.
5. **A chunk did not recheck the channel generation or state.** `commit_chunk` now refuses `stale_generation`/`channel_not_open` before moving the durable offset, with the stage truncated by the route on failure. Test: `a_chunk_rechecks_the_channel_generation_and_state`.
6. **A replay of an expired/cancelled/failed reservation left the old stage.** The reservation result now carries `reset_stage`, and `create_upload` removes the stale stage under the per-upload lock after the reset commits. The expiry test asserts the flag.
7. **A repeated remote attachment send reported `uploading` with no progress.** A settled (accepted/failed) replay now returns its receipt and releases the replay's fresh spool copies. Test: `a_repeated_remote_attachment_send_returns_the_settled_receipt`.
8. **The 150 MiB accept test asserted immediate file deletion.** The file pool removes asynchronously, so the assertion now waits within a bounded deadline instead of racing the pool.

## Residual gaps (accepted or deferred)

- **F-030:** the `agent attachment` command, explicit hydration, corrupt quarantine, verification-state exposure and the client cache orchestration. F-029 provides the Range-capable `DownloadResponse`, the worker download job and `FilePool::write_cache`; the current worker transport buffers the response and does not yet stream into the cache, which is F-030's loop.
- **F-031:** the pilot full-disk runbook. The server refuses at 85% headroom with `insufficient_storage` and logs at 70%; the actual full-disk exercise is deferred.
- **F-032/S07/S08:** backup/restore, archive/restore generation fencing and purge, and retention. The server has no abandoned-stage or unreferenced-blob sweep in F-029; F-030 reclaims them after the grace period.
- **F-065:** native macOS and Windows attachment acceptance. Both targets pass strict cross Clippy; native file/network acceptance is not claimed here.
- **Server expiry sweep:** reservations expire by state and are refused 410, and a reservation replay clears the stale stage; a background sweep of abandoned stages remains F-030.

## Retests

On the settled tree:

1. `cargo test --locked` — 775 passed, 0 failed.
2. `cargo fmt --check` — exit 0.
3. `cargo clippy --locked --all-targets -- -D warnings` — exit 0.
4. `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --target x86_64-pc-windows-gnu --all-targets -- -D warnings` — exit 0.
5. `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --target aarch64-apple-darwin --all-targets -- -D warnings` — exit 0.
6. `python3 scripts/verify.py` — exit 0, 775 test results passed, 0 failed.
7. Focused acceptance runs: `cargo test --locked --test server_uploads` (3 passed), `cargo test --locked --bin postquay a_remote_upload_resumes` (1 passed), `a_barrier_before_the_first_chunk` (1), `a_restart_after_every_chunk` (1), `a_failed_upload_deletes` (1), `an_expired_queued_upload` (1), `reconciliation_waits` (1), `a_repeated_remote_attachment_send` (1), `a_held_attachment_draft` (1), `a_chunk_rechecks` (1), `a_stream_recheck` (2).

Verdict: clean
