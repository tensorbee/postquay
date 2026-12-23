# F-028 working review, pass 2 (Claude microscope)

Reviewed: working tree on `sprint/s05` over 086226f, i.e. DeepSeek pass 1. The diff covers 23 tracked files (+2195/−179) and the new files `src/attachments.rs`, `src/file_io.rs`, `src/spool.rs`, `src/schema_008.sql` and `tests/attachments.rs`.

Scope: checked against `.claude/plans/F-028-design.md`, S5-R3, S5-R4 and S5-R7. Areas covered:
- the deferred attach flow (`PendingAttach`, `start_attachment`, the daemon-loop poll and timeout);
- the file pool and copy protocol (`RealFs::inspect` and `RealFs::copy`);
- reservation, staging, release, reclaim and the startup sweep;
- schema 8;
- the conditional outbox digest;
- logging, and the retention and removal docs.

## What holds

- **No journal on the file thread:** the file pool has no journal handle. Reservation, staging and commit are short transactions on the service thread, and no transaction is held across a copy.
- **Copy protocol:**
  - `copy` re-stats the source and hashes the bytes it copies. It refuses a size or mtime change, and a hash that differs from the inspected hash.
  - A symlink swapped in after inspection therefore cannot get different bytes past the hash comparison.
  - `canonicalize` plus `starts_with(root)` catches a parent-directory symlink escape.
- **Remote refusal:** a remote attachment send is refused with `unsupported_remote` before any file job or spool row.
- **Lifetime query (S5-R4):** `unreferenced_staged` keeps a staged row while it has a `message_attachments` reference, an outbox row in queued, uploading or uncertain, or a held draft. Accepted, failed and expired rows become reclaimable.
- **Digest compatibility:** the digest suffix is applied only to a non-empty manifest, and a repeated operation with different content gets `operation_conflict`.
- **No names in logs:** the added code has no logging calls.

## Findings

1. **Medium: the source is read in full before any size or quota bound is checked (design § Quota, S5-R3).**
   - **Problem:** `RealFs::inspect` stream-hashes the whole file before returning. The checks for files over 256 MiB, messages over 512 MiB and the 4 GiB scope quota only run later, in `spool::reserve`.
   - **Effect:** attaching a 40 GiB regular file inside the root ties up a file thread reading 40 GiB before it is refused `attachment_too_large`. Sixteen such paths tie up the whole pool.
   - **Conflicts with the design:** "refuse `attachment_quota_exceeded` before opening the source".
   - **Fix:**
     - Make inspection a stat-only step: the symlink check, file type, canonical-path check, size and mtime. Refuse a single file over `MAX_FILE_BYTES` (`attachment_too_large`), and the message total and count, before any byte is read.
     - Reserve the scope quota from the stat sizes.
     - Move both hashes into the copy job:
       - stat;
       - hash the source (read 1);
       - copy while hashing the copied bytes (read 2);
       - fsync and rename;
       - re-stat;
       - compare the two hashes, size and mtime, and refuse `attachment_changed` on any difference.
     - Build the manifest from the copy result, and stage it only if the size still equals the reserved size.
   - **Tests:**
     - a file just over 256 MiB is refused `attachment_too_large` without being read; prove it with a fault or counting `FileOps` whose read counter stays at zero;
     - an over-quota scope is refused before any read;
     - the existing `attachment_changed` unit coverage still passes.
2. **Low: a spool file removal can be silently dropped (S5-R4).**
   - **Problem:** `FilePool::remove` uses `try_send` and ignores a full queue, while `spool::release` has already deleted the row.
   - **Effect:** when four copies are running and the queue holds 16 jobs, a release or reclaim deletes the row but leaves the file on disk, untracked and outside quota accounting, until the next service start. F-029 relies on this path to delete the remote copy after the publish is accepted.
   - **Fix:** if `try_send` fails, unlink synchronously. An unlink is a metadata operation, not a copy, so S5-R3 is not violated. Alternatively, never drop the job.
   - **Test:** with a saturated pool, a release still removes the file.
3. **Low: the session and pause are not rechecked before the commit.**
   - **Problem:** `PendingAttach` captures `context` and `grant` when the command starts and commits after the copy without rechecking them.
   - **Effect:** a session revoked, or a service paused with `pause`, while a large copy runs still produces a committed local message under the revoked session.
   - **Fix:** recheck that the grant's session is still active and that the lifecycle is not paused before `send_with_attachments` or `reply_with_attachments`. If either check fails, release the reservation and answer with the same error the synchronous path gives.
   - **Test:** revoke the session mid-copy using a delaying `FileOps`. Nothing is committed, the spool rows and files are released, and the error matches the synchronous path's.
4. **Nit: the `orphaned` state is never written.** `spool_files.state` allows `'orphaned'`, but nothing writes it. Either note in `schema_008.sql` that it is reserved for F-029 and F-030, or use it. Do not change the CHECK, because schema 8 is fixed.

## Retests required

Run these after the fixes:
- the focused tests for each finding;
- `cargo test --locked attachments spool file_io service::tests`;
- `tests/attachments.rs`;
- `cargo fmt --check`;
- strict Clippy for Linux, and cross Clippy for Windows and macOS;
- `python3 scripts/verify.py`.

Verdict: changes requested
