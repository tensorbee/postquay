# F-029 working review, pass 3 (DeepSeek implementer, self-review)

Reviewed: working tree on `sprint/s05` over `a2b0ed1` (F-028). This is the pass-1 implementation plus the fixes for `.claude/reviews/F-029-working-pass-2.md` and the issues found in this pass. The tracked diff is 43 files, +7082/−2367 (most of the `src/service.rs` deletions are code moved from the pass-1 layout, and its unit-test count rose again). New files: `src/server/uploads.rs`, `src/server/routes/uploads.rs`, `src/server/schema/007_uploads.sql`, `src/schema_009.sql`, `tests/server_uploads.rs`. Review records `F-029-working-pass-1.md` and `-2.md` are untracked process files, not story code. Server schema 7 and local schema 9 are not yet committed and were adjusted within their fixed numbers (S5-R7); local schema 8 is untouched.

Scope: the whole story diff, including the new files. Traced every acceptance clause in `.claude/plans/F-029-design.md` and docs/hld/16-development-backlog.md § S05 F-029, against S5-R1 to S5-R4, S5-R7 and S5-R8, and the S03/S04 rulings (R1 no test hooks, S4-R3 barriers, S4-R7 no encryption, S4-R9 deferred budget). Areas covered: server reservation, chunk, status, completion, cancellation and download; per-upload locking; bounds, expiry and disk headroom; publish references and digest; page JSON and the page bound; client two-phase send, chunking, progress, barriers, failure mapping, resume and spool lifetime; migrations 007 and 9; response caps; redaction; unsupported platforms.

## Findings from pass 2 and their fixes

1. **Medium: a reservation that expired by elapsed time could never be used again.** Fixed in `src/server/uploads.rs:287` (a `reserved`/`uploading` row whose `expires_at <= now` takes the reset branch: offset 0, fresh expiry, `reset_stage`), `src/server/routes/uploads.rs:76` (the reset clears the stage under the per-upload lock) and `src/service.rs:2706` `reset_expired` (an `upload_expired` chunk, completion or status re-reserves that entry once at offset 0; a second expiry or an expired outbox row fails the send and releases the spool copy). Journal helpers in `src/messages.rs:884` (`reset_progress`) and `:907` (`queue_expired`).
   Tests: `server::uploads::tests::a_reservation_expired_by_time_is_reset_on_replay_and_the_next_chunk_succeeds`; `service::tests::an_expired_upload_reservation_is_reset_once_and_the_send_completes`; `service::tests::a_second_expiry_fails_the_send_and_releases_the_spool_copy`; `service::tests::an_expired_outbox_row_fails_the_upload_instead_of_resetting_it`; and in `tests/server_uploads.rs` the elapsed-expiry block inside `offset_checked_upload_publish_and_download` (real binary: replay returns offset 0, the stage is gone, the next chunk is accepted).
2. **Medium: completed but unpublished uploads escaped the channel bound.** Fixed in `src/server/uploads.rs:356`: the 1 GiB in-flight sum now also counts a `complete` upload whose `blob_id` has no `message_attachments` row (the `UNIQUE(channel_id, blob_id)` index serves the `NOT EXISTS`). No schema change was needed.
   Test: `server::uploads::tests::a_completed_but_unpublished_upload_still_counts_against_the_channel_bound` (four 256 MiB reservations fill the bound, completing one keeps it full, publishing it frees the bound; direct rows, no 1 GiB of data).
3. **Low: a lost worker channel permanently failed a consented send.** Fixed in `src/service.rs:2142`: a disconnected reply channel now goes through `resume_after_break` (phase `Status`, capped attempts, spool copy and progress kept) instead of `fail`.
   Test: `service::tests::a_dropped_worker_channel_resumes_the_upload_instead_of_failing_it`.
4. **Low: `UploadLocks` never removed entries.** Fixed in `src/server/uploads.rs:1073`: the map is now `Arc<Mutex<HashMap<..>>>` and `lock` returns an owning `UploadLockGuard` whose `Drop` removes the entry once no other holder or waiter remains. The four route call sites use the async guard directly.
   Test: `server::uploads::tests::upload_locks_are_removed_once_no_holder_remains`.

## Issues found in this pass and fixed

5. **Medium: a zero-byte attachment could never complete.** `complete_upload` wrote the empty stage and renamed it into `files/<channel>/`, but nothing created `stage/<channel>/` and `files/<channel>/` when no chunk had ever been sent, so the request failed 500. Fixed in `src/server/routes/uploads.rs:332` by calling `uploads::prepare_channel_dirs` before the empty-stage write and rename. Reproducer: reserve a 0-byte upload on a fresh channel and `POST /complete` without a chunk (500 before, 200 after). Verified by temporarily removing the fix: the new real-binary block in `tests/server_uploads.rs` failed with `{"error":{"code":"internal_error"}}` and passes with it.
6. **Medium: a reset replay could delete a stage after a concurrent chunk committed.** `create_upload` removed the stage unconditionally when `reset_stage` was set. With the new elapsed-expiry reset, a chunk that committed between the reset transaction and the stage clear would lose its durable bytes. Fixed in `src/server/routes/uploads.rs:76`: after taking the per-upload lock the route re-reads the status and clears the stage only when the offset is still the reset offset; otherwise the chunk's bytes are kept and the normal truncate-to-durable-offset rule applies.
7. **Low: a repeated queued attachment send leaked its fresh spool copies.** `send --attach` with an operation ID that already exists copies the sources again, commits nothing new and returns the stored manifest and progress; the fresh copies were unreferenced until the startup sweep. Fixed in `src/service.rs:1881`: when the stored manifest's spool IDs differ from the fresh ones, the fresh copies are released immediately.
   Test: `service::tests::a_repeated_queued_attachment_send_keeps_one_spool_copy`.
8. **Low (docs): the README carried the same macOS/Windows deferral sentence twice.** Removed the duplicate; no claim changed.

## What holds (rechecked)

- **Reservation:** idempotent on `(channel, sender agent, operation, manifest index)`; changed manifest is `operation_conflict`; complete returns its blob; expired/cancelled/failed/elapsed rows reset in place. Per-file 256 MiB, per-message 512 MiB and 16 files, channel 1 GiB over reserved, uploading and completed-unpublished bytes; 85% headroom refusal and 70% alert; generation, session, membership, agent and channel-state checks inside the writer transaction.
- **Chunk:** own 1 MiB route limit enforced before and during the stream (413 `request_too_large`, stage truncated, no growth); truncate-to-durable-offset on every request; fsync before the short commit; the commit rechecks owner, membership, agent, channel state and generation (S5-R8); no file I/O inside a writer transaction.
- **Completion:** verify size and SHA-256 on a blocking task, fsync, rename into `files/`, fsync the parent, then commit the blob and the reference; a size or digest mismatch deletes the stage, marks `failed` and commits no blob; a rollback leaves the renamed file for F-030's grace-period sweep.
- **Publish:** references validated inside the message transaction (owner, channel, generation, operation, message, index, `complete`, manifest match); a foreign or unknown upload is the uniform 404, an incomplete one 409; message, event, receipt and attachment rows commit together; the digest is the S04 digest plus NUL and the manifest digest only when attachments exist.
- **Download:** tenant extractor, org scope, active membership with `visible_from_seq <= seq`, committed attachment row; another organisation, a non-member or a revoked membership is 404; one `Range` gives 206 with `Content-Range`, an invalid or multi-range is 416 with `bytes */size`; 64 KiB chunks, `Cache-Control: no-store`, no JSON response cap; the stream rechecks the token row, device grant, org membership and channel membership at least every 16 MiB or 30 s and ends the stream on failure.
- **Client:** the command returns `uploading` (exit 0) with `operation_id`, `message_id` and `upload {offset, size}` before any network call; one chunk job at a time; the read and hash run on the file pool; progress is persisted before the next chunk; barriers are rechecked before every chunk and before the publish; a barred row moves to `held_drafts` with its spool copy and progress; resume after a broken link, worker stop or restart goes through `GET /v1/uploads/{id}`; the spool copy is deleted only on accept, discard, failure or expiry; a resubmit of an attachment keeps its operation ID and durable offset.
- **Caps:** 128 KiB JSON request and 64 KiB JSON response caps unchanged; the catch-up page keeps 1 MiB; the PATCH exemption is per route only.
- **Redaction:** logs carry only method, route template, status and latency; the new server errors log no file name, path, body, token or query string. The upload routes log no identifiers.
- **Unsupported platforms:** `headroom` reports `None` off Unix, so the pilot disk rule is Linux-only; directory modes and directory fsync are Unix-only with no-op or inherited-ACL behaviour elsewhere; all code compiles for Windows GNU and macOS ARM64 under strict Clippy.

## Retests

- Focused tests (all pass): the seven tests named above, plus `cargo test --locked --bin postquay` (625 unit tests) and `cargo test --locked uploads` (22 upload-layer unit tests).
- `cargo test --locked --test server_uploads`: 3 passed, including the 150 MiB cut-at-70-MiB resume and the revoked-download stop (42 s).
- `cargo test --locked`: 783 passed, 0 failed (625 unit + 158 integration).
- `cargo fmt --check`: clean.
- `cargo clippy --locked --all-targets -- -D warnings`: clean.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -- -D warnings`: clean.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -- -D warnings`: clean.
- `python3 scripts/verify.py`: exit 0; unit and integration suites OK (783 passed, 0 failed), ledger, skill-drift, Python preview, formatting, Clippy, build and diff checks OK; one opt-in native check reported `OK (skipped=1)` as designed.

## Platform limits

- Linux is the only platform with native transport evidence: the real-binary acceptance runs a real `postquay serve` behind the byte-counting fault proxy with synthetic accounts, devices and an in-test OIDC issuer, on a disposable data directory. No live channel, real credential, real identity provider, paid host or production database is contacted.
- macOS ARM64 and Windows GNU pass strict cross Clippy only; no native upload/download or credential-store acceptance was run. That remains F-065.
- The full-disk guard is exercised by refusal at the 85% threshold and the 70% alert in unit tests; the real full-disk pilot run belongs to F-031's runbook.

## Residual risks (outside this story)

- F-030 owns hydration, the streaming download cache writer (the current client transport buffers the response), corrupt quarantine and the abandoned-upload sweep.
- S07/S08 own archive/restore generation fencing, purge and retention; the immutability triggers on `blobs` and `message_attachments` must be dropped and recreated by S07's migration before it deletes rows.
- Attachments are stored unencrypted (S4-R7); encryption at rest remains optional future work and is not claimed.
- A reserve replay racing a chunk for the same operation ID is serialised by the per-upload lock and the offset re-read; a remaining crash window leaves bytes beyond the durable offset, which every chunk truncates and completion verifies, so it can only produce a detected digest failure, never a served corrupt blob.

Verdict: clean
