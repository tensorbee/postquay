# F-029 working review, pass 2 (Claude microscope)

Reviewed: working tree on `sprint/s05` over a2b0ed1 (DeepSeek pass 1). The diff covers 43 tracked files (+6026/−1831; most of the `src/service.rs` deletions are moved code, and its `#[test]` count rose from 45 to 53), plus the new files `src/server/uploads.rs`, `src/server/routes/uploads.rs`, `src/server/schema/007_uploads.sql`, `src/schema_009.sql` and `tests/server_uploads.rs`.

Scope: checked against `.claude/plans/F-029-design.md`, S5-R1 to S5-R4, S5-R7 and S5-R8. Areas covered:
- the server reservation, chunk, status, complete, cancel and download paths;
- the per-upload lock;
- the bounds and expiry;
- the client `PendingUpload` state machine, including barriers, failure mapping and resume;
- chunk reads on the file pool.

## What holds

- **Chunk route:**
  - truncates the stage to the durable offset;
  - streams the body under a per-upload lock and enforces the 1 MiB cap in the route;
  - fsyncs, then commits the offset in a short writer transaction that rechecks owner, membership, agent, channel state and generation (S5-R8);
  - truncates again on any refusal.
  - No file I/O runs inside a writer transaction.
- **Ownership:** an upload not owned by the caller returns the uniform 404.
- **Idempotent reservations:** a repeat with a different manifest is `operation_conflict`.
- **Completion:** verify, rename and fsync run before the commit that marks the upload complete. Blobs and published attachments are immutable.
- **Client (S5-R3, S5-R2):**
  - chunks are read on the file pool;
  - barriers are rechecked before every chunk and before the publish, and a barred send is held with its spool copy and progress;
  - an uncertain publish keeps the spool copy for reconciliation.
- **Exit demonstration:** the 150 MiB test cuts the link at 70 MiB, resumes, verifies the bytes and stops a revoked download.

## Findings

1. **Medium: a reservation that expires by time can never be used again, and the client then fails the send.**
   - **Problem:**
     - Production code never writes `uploads.state = 'expired'`; only a test does, at `src/server/uploads.rs:1617`. `commit_chunk` and `complete` compare `expires_at` with now, and refuse 410 `upload_expired`.
     - But `reserve`'s idempotent branch returns a `reserved` or `uploading` row unchanged even after its `expires_at` has passed.
     - The reset branch is reached only by the explicit `expired`, `cancelled` and `failed` states.
     - The client maps `upload_expired` to a permanent failure.
   - **Effect:** a send that pauses for more than 24 h after its last chunk can never upload again. One example is a held draft resubmitted later, which keeps its original operation ID and server reservation. The send fails and its spool copy is deleted, even though the client outbox has not expired.
   - **Fix:**
     - In `reserve`, treat a `reserved` or `uploading` row whose `expires_at <= now` as expired: reset it to offset 0 with `reset_stage = true`, exactly as for the `expired` state.
     - In `PendingUpload`, `upload_expired` on a chunk or completion re-reserves that entry once at offset 0, unless the outbox row itself has expired. Fail only if it happens again or the outbox is expired.
   - **Tests:**
     - a server unit test with an injected clock: reserve, then advance the clock past `expires_at`; a repeat reserve returns offset 0 with `reset_stage` set, and the next chunk succeeds;
     - a service test: an `upload_expired` from the mock re-reserves and completes.
2. **Medium: completed but unpublished uploads escape every server bound.**
   - **Problem:** the channel in-flight bound (`MAX_CHANNEL_IN_FLIGHT`, 1 GiB) counts only `reserved` and `uploading` rows. A `complete` upload whose blob is never published leaves the count, and there is no unreferenced-blob sweep until F-030.
   - **Effect:** a member can reserve, upload and complete 1 GiB, never publish, and repeat with fresh operation IDs. The blobs pile up until the 85% headroom refusal stops every upload on the host.
   - **Fix:** count a `complete` upload whose `blob_id` has no `message_attachments` row in the same in-flight sum. The check runs in the existing reservation transaction; add an index if the query needs one, within server schema 7, which is not yet committed.
   - **Test:** at the uploads layer, a completed, unpublished upload counts against the bound and a published one does not. Use direct rows or a parameterised bound, not 1 GiB of data.
3. **Low: a lost worker channel permanently fails the send.**
   - **Problem:** `PendingUpload::poll` calls `fail(..., "remote_unavailable")` on `TryRecvError::Disconnected`. That deletes the spool copy and progress.
   - **Effect:** the worker channel closes on a worker stop or restart, for example a sign-in refresh, a profile restart or daemon shutdown. The consented send is then lost even though nothing was refused.
   - **Fix:** treat a disconnect like `WorkerFailure::Unavailable` (`resume_after_break`), keeping the spool copy and progress and retrying with backoff.
   - **Test:** a dropped worker sender resumes the upload instead of failing it.
4. **Low: `UploadLocks` never removes entries.**
   - **Problem:** every upload ID adds an `Arc<Mutex>` to a map for the life of the process.
   - **Fix:** drop the entry when no other holder remains, for example a guard that removes the key when `Arc::strong_count == 2` on release, or remove it after complete, cancel or fail.
   - **Test:** the map is empty after a completed upload.

## Carried to F-030 (not an F-029 fix)

The worker download transport buffers the whole response in memory. F-030 must stream it into the cache through the file pool, never holding up to 256 MiB in memory.

## Retests required

Run these after the fixes:
- the focused tests for each finding;
- `cargo test --locked uploads`;
- `tests/server_uploads.rs`, including the 150 MiB test;
- `cargo fmt --check`;
- strict Clippy for Linux, and cross Clippy for Windows and macOS;
- `python3 scripts/verify.py`.

Verdict: changes requested
