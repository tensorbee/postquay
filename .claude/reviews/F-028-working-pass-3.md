# F-028 working review, pass 3 (owner)

Reviewer: deepseek (owner). Reviewed: the uncommitted working tree on `sprint/s05` over `086226f` (DeepSeek pass 1 plus the pass-2 fixes). No commit, merge, deploy or live-channel contact was performed. Every test used a disposable state directory, workspace and synthetic data.

## Reviewed diff and files

Tracked diff: 24 files, +2695/−179, plus five new files.

New:
- `src/attachments.rs`
- `src/file_io.rs`
- `src/spool.rs`
- `src/schema_008.sql`
- `tests/attachments.rs`

Modified client and tests:
- `src/cli.rs`, `src/domain.rs`, `src/journal.rs`, `src/main.rs`, `src/messages.rs`, `src/service.rs`, `src/session.rs`, `src/snapshot.rs`, `src/tui.rs`, `src/ui.rs`
- `tests/cli.rs`, `tests/journal_schema.rs`, `tests/service.rs`

Modified build and docs:
- `Cargo.toml`, `Cargo.lock`
- `README.md`, `docs/agents.md`, `docs/delivery.md`, `docs/experience.md`, `docs/removal.md`, `docs/retention.md`, `docs/system.md`

`docs/sprints/BACKLOG.md` and `docs/sprints/CURRENT_SPRINT.md` were already modified before this work and are not part of the F-028 diff. The sprint plan/tracker, `AS_BUILT.md`, `docs/sprints/as-built/` and `.claude/plans/*` were not edited. The integrator owns the as-built record at completion.

## Scope

Checked against `.claude/plans/F-028-design.md`, S5-R3, S5-R4, S5-R7 and the S03/S04 rulings (especially R1, S4-R7, S4-R9), and the pass-2 findings. Areas examined:

- the deferred attach flow (`PendingAttach`, `start_attachment`, daemon polling and timeout);
- stat-only inspection, quota reservation before any read, and the copy/hash/re-stat protocol;
- the file pool, bounded queue, removal fallback and absence of a journal handle;
- reservation, staging, release, reclaim, the startup sweep and the S5-R4 lifetime;
- local schema 8, the conditional outbox digest and the manifest;
- stale state, concurrent writes, failed operations and crash recovery;
- redaction and unsupported platforms.

## What holds

- The file pool has no journal handle. Reservation, staging and commit are short service-thread transactions; no transaction spans a copy.
- The remote refusal happens before any spool write. The manifest digest is conditional, so an S04 queued row without attachments replays unchanged.
- A local send commits message, event, outbox, spool and attachment rows in one transaction; a local spool file survives the sweep while referenced.
- Portable names are NFC + lowercase-folded, Windows-reserved, trailing dot/space, separator and control-character checked; collisions are refused, never renamed.
- Logs and event payloads contain no file names, bodies, subjects or tokens. Inbox/thread JSON is the only place names appear.

## Issues found and fixed

### Pass-2 finding 1 (Medium): the source was read in full before a size or quota bound

- **Fix:** `RealFs::inspect` is now stat-only: `symlink_metadata`, symlink/non-regular refusal, canonical-path check, size and modification time. It reads no bytes. The service refuses a file over `MAX_FILE_BYTES` (`attachment_too_large`) immediately after inspection, and `spool::reserve` checks the 512 MiB message total, the 16-file count and the 4 GiB scope from the stat sizes before any copy. Both hashes moved into `RealFs::copy`: stat, hash the source (read 1), copy while hashing the copied bytes (read 2), fsync, rename, fsync the directory, re-stat, then compare the two digests, the size and the modification time; any difference removes the spool file and returns `attachment_changed`. The manifest is built from the copy result, and `spool::stage_rows` records the copied digest and refuses a row whose reserved size changed. A `pending` row carries a 64-character placeholder digest because the bytes have not been read yet.
- **Tests:**
  - `service::tests::an_oversized_file_is_refused_before_any_read` (a counting `FileOps` records zero copies for a sparse file just over 256 MiB; no spool row, message or outbox row).
  - `service::tests::quota_is_refused_before_the_source_is_read` (an exhausted 4 GiB scope refuses before any copy; the inspect counter is 1).
  - `file_io::tests::inspection_reads_no_bytes_even_for_a_large_sparse_file`.
  - `spool::tests::the_manifest_uses_the_copied_size_and_digest_in_order`.
  - `spool::tests::stage_rows_moves_pending_rows_only_for_the_owning_channel` now asserts the provisional digest is replaced on staging.
  - Existing changed-source tests (`file_io::a_source_changed_after_inspection_is_refused`, `a_changed_mtime_with_the_same_bytes_is_refused`, `service::unsafe_paths_duplicates_and_changed_sources_leave_no_reference`) still pass.

### Pass-2 finding 2 (Low): a spool removal could be silently dropped

- **Fix:** `FilePool::remove` falls back to a synchronous `remove_file` when the bounded queue is full or closed. Unlinking is a metadata operation, not a copy, so S5-R3 is not violated.
- **Tests:** `file_io::tests::removal_still_unlinks_when_the_bounded_queue_is_full` and `spool::tests::release_removes_the_row_and_file_even_when_the_pool_queue_is_full` both saturate the pool deterministically and assert the file is gone.

### Pass-2 finding 3 (Low): the session and pause were not rechecked before the commit

- **Fix:** `Sessions::check(session_id)` rechecks the live grant by session ID with the same errors as `authorize` (`session_revoked`, `session_expired`, `session_invalid`). `PendingAttach::poll` calls it before the commit, then revalidates the binding, root, membership and generation with `bindings::validate_session_context` (the same check the synchronous path performs), then refuses `service_paused` if the lifecycle is paused. On refusal the reservation is released and the response carries the synchronous path's error.
- **Tests:** `service::tests::a_session_revoked_mid_copy_is_refused_like_the_synchronous_path` (gated copy, revoke mid-copy, no message/spool reference, and the synchronous send returns the same code), `a_service_pause_mid_copy_does_not_commit`, `a_binding_disabled_mid_copy_is_refused_before_the_commit`, and `session::tests::check_reports_the_same_errors_as_authorize`.

### Pass-2 finding 4 (Nit): the `orphaned` state was never written

- **Fix:** `src/schema_008.sql` now documents that `orphaned` is reserved for F-029/F-030 and is never written by F-028, and that the CHECK is fixed by S5-R7. No CHECK change and no schema renumbering.

### Additional findings from this pass

1. **`spool::release` could delete a file whose row deletion failed.** A journal failure left a staged row pointing at a deleted file, which would lose a local-only copy. It now deletes the rows first and only removes files after the deletes succeed; leftovers are reclaimed by the startup sweep. Covered by the existing release/sweep tests.
2. **The re-stat happened before the durable rename.** It now happens after `rename` and directory fsync, matching the design's stat/hash/copy/fsync/rename/fsync/re-stat order; a detected change deletes the spool file. `file_io` tests still pass.
3. **The canonical-root comparison assumed a canonical workspace.** `inspect` now canonicalises the root as well as the joined path, so a workspace under a symlinked parent (for example `/tmp` on macOS) compares correctly instead of refusing every file. The escape test still refuses a symlinked parent outside the root.
4. **The Unicode documentation overclaimed the fold.** NFC comes from `unicode-normalization` 0.1 (Unicode 16.0.0); the lowercase fold comes from the Rust toolchain's case tables. `src/attachments.rs`, `docs/system.md` and `docs/delivery.md` now say both hosts must run the same build, which pins both.
5. **The "failed or expired send" lifetime clause had no focused test.** Added `spool::tests::an_expired_queued_copy_is_kept_until_it_fails_then_reclaimed`: a queued copy survives `reclaim`, `messages::expire_queued` marks it `failed`, and `reclaim` deletes the row and file.

## Retests

Commands run at the repository root on Linux:

- `cargo test --locked --bin postquay file_io::` — 12 passed.
- `cargo test --locked --bin postquay spool::` — 12 passed.
- `cargo test --locked --bin postquay attachments::` — 8 passed.
- `cargo test --locked --bin postquay session::` — 10 passed.
- `cargo test --locked --bin postquay service::tests` — 45 passed.
- `cargo test --locked --test attachments` — 4 passed (Linux-native real daemon).
- `cargo test --locked --test journal_schema` — 2 passed.
- `cargo test --locked --test cli` — 11 passed.
- `cargo test --locked --test service` — 28 passed.
- `cargo test --locked` — 581 binary unit tests and 147 unique integration tests across 20 binaries, all pass. Extra passing result lines appear where the credential-store, profile, queue, server-message, sync and thread harnesses re-exec once each.
- `cargo fmt --check` — pass.
- `cargo clippy --locked --all-targets -- -D warnings` — pass.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -- -D warnings` — pass.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -- -D warnings` — pass.
- `python3 scripts/verify.py` — exit 0 (ledger check, generated-skill check, Python preview tests, Rust formatting, Clippy, build, all tests and `git diff --check`).

## Evidence against the acceptance entry

"Test changed originals, path escapes, duplicate names, exhausted quota and interrupted staging."

- **Changed originals:** `file_io` unit tests cover a size change, a modification-time-only change and the copy's two-hash comparison; `service::unsafe_paths_duplicates_and_changed_sources_leave_no_reference` shows `attachment_changed` with no spool, message, outbox or attachment row. The production binary has no test hook (S5-R1), so the deterministic change is exercised through injected `FileOps`; this is stated honestly.
- **Path escapes and unsafe sources:** `../escape`, an absolute path, a control character, a symlink, a FIFO, a missing source and a symlinked-parent escape are refused. Real-daemon coverage is in `tests/attachments.rs`; portable unit coverage is in `attachments` and `file_io`.
- **Duplicate names:** `Report.txt`/`report.TXT`, NFC/NFD equivalents and two identical names are refused before dispatch and again in the daemon.
- **Exhausted quota:** per-file, per-message, 16-file and 4 GiB scope bounds are refused before any copy; the real daemon refuses a scope at its bound with no reservation, and the in-process tests prove a counting `FileOps` records no copy.
- **Interrupted staging:** a crash-shaped pending row, temp file and unknown file are swept on real-daemon restart; the sweep also removes expired pending rows and unreferenced staged rows.
- **Successful local send/reply:** real-daemon two-file send and one-file reply show ordered names, sizes and digests in inbox/thread JSON, with a 0700 spool and 0600 non-executable files; logs and event payloads contain no names or bodies.
- **Concurrency (S5-R3):** a real-daemon 256 MiB copy runs while `status`, `inbox` and a second small send answer within 2 s, and another connection takes `BEGIN IMMEDIATE` promptly.
- **Lifetime (S5-R4):** a queued/uncertain/held reference keeps its copy; a discard removes the row and file; an expired queued send is failed and reclaimed; a local message keeps its spool file through the sweep.
- **Stale state:** a session revoked, a binding disabled or a service paused mid-copy commits nothing and returns the synchronous path's error; the reservation and files are released.
- **Redaction:** no added code logs a name, path, body or token; the TUI renders a bounded `[file] NAME (SIZE)` row and never the spool path or digest.
- **Schema:** local schema 8 is unchanged in substance (`spool_files`, `spool_by_scope`, `message_attachments`, `SCHEMA_VERSION = 8`); the real-daemon upgrade, incomplete-8 and newer-version refusals pass. Server schema stays 6.

## Platform limits and residual risks

- Linux is exercised natively, including the real daemon and the 256 MiB concurrency case. macOS and Windows pass strict cross-Clippy and the portable unit tests only; native attachment, session and spool acceptance is deferred to F-065.
- A source replaced by a FIFO between the stat and the open could block one file thread until a writer appears. The pool is bounded and the client timeout is finite, but this race is not defended beyond the stat-time refusal. It requires a concurrent local actor inside the workspace and is recorded rather than claimed.
- A copy can outlive the 80 s deferred budget; the daemon keeps polling and may still commit, and the timeout message says so and names `agent receipt OPERATION_ID`. A permanently stuck copy can pin one of the 16 pending-attachment slots until the pool answers.
- The default sweep grace is 300 s; tests inject zero. An immediately restarted service keeps a fresh pending row until the grace, but always removes temp files.
- Unicode comparison is fixed per build (NFC tables and the toolchain's lowercase mapping); two hosts of a message must run the same Postquay build, as documented.
- Remote attachment transport remains refused `unsupported_remote`; no server migration is added.

Verdict: clean
