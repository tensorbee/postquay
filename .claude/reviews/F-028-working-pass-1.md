# F-028 working review, pass 1 (owner)

Reviewer: deepseek (owner). Reviewed: `sprint/s05` plus the uncommitted F-028 working-tree diff. No commit, merge, deploy or live-channel contact was performed.

## Scope

F-028 "Bounded file spool and manifests" on branch `sprint/s05`. Binding design: `.claude/plans/F-028-design.md`; S05 rulings S5-O1/O2 and S5-R1..R8, in particular S5-R3 (dedicated file thread/pool that never opens the journal; service thread only short transactions; `send --attach`/`reply --attach` deferred and inside `client_read_timeout`; a 256 MiB copy must not block other IPC), S5-R4 (remote spool lifetime and the local-only copy), S5-R7 (local schema 8 belongs to F-028) and S5-R1 (no environment-gated test hooks in the production binary).

The diff delivers bounded local attachment staging end to end: `send --attach` and `reply --attach` take repeatable workspace-relative paths (or a JSON `attachments` array), validate portable names and lexical paths before dispatch, inspect and hash on a bounded file pool, reserve quota in one short `BEGIN IMMEDIATE` transaction, copy with hash/fsync/rename/fsync-directory/stat-again verification, and commit message, event, outbox manifest, `spool_files` and `message_attachments` in one transaction. Inbox and thread JSON carry ordered attachment metadata; the TUI shows a bounded name/size row. Remote attachment sends are refused `unsupported_remote` before any spool write until F-029. The spool follows S5-R4: remote copies live while the outbox is queued/uploading/uncertain or the draft is held, and are removed on accept/discard/failure/expiry; local copies are the only copy and are never swept while referenced. Local schema 8 adds `spool_files`, `spool_by_scope` and `message_attachments`; server schema stays 6.

Files in the reviewed diff:

- New: `src/attachments.rs`, `src/file_io.rs`, `src/spool.rs`, `src/schema_008.sql`, `tests/attachments.rs`.
- Modified client: `src/journal.rs`, `src/messages.rs`, `src/service.rs`, `src/cli.rs`, `src/domain.rs`, `src/snapshot.rs`, `src/tui.rs`, `src/ui.rs`, `src/main.rs`.
- Modified tests: `tests/cli.rs`, `tests/journal_schema.rs`, `tests/service.rs`.
- Modified build/deps: `Cargo.toml`, `Cargo.lock` (`unicode-normalization` 0.1.25 with `tinyvec`).
- Modified docs: `README.md`, `docs/system.md`, `docs/agents.md`, `docs/experience.md`, `docs/retention.md`, `docs/removal.md`, `docs/delivery.md`, and the `postquay --help` text in `src/cli.rs`.

`docs/sprints/BACKLOG.md` and `docs/sprints/CURRENT_SPRINT.md` were already modified before this work and are not part of the F-028 diff. The sprint plan/tracker, `AS_BUILT.md`, as-built records and `.claude/plans/*` were not edited. The plan asks for evidence in `docs/sprints/as-built/S05/F-028.md`, but the binding instruction forbids editing `docs/sprints/as-built/`; the evidence is recorded here and in `.claude/scratch/F-028-progress.md`, and the integrator owns the as-built record at completion.

## Design decisions and deliberate deviations

1. **Portable-name comparison is pinned.** Names are compared after NFC normalization and Unicode lowercase folding using `unicode-normalization` 0.1 (Unicode 16.0.0), documented in `src/attachments.rs`. A collision is refused `invalid_attachment_name`, never renamed, so two hosts of the same build cannot disagree about which file a manifest entry means.
2. **The manifest digest is explicit and conditional.** SHA-256 runs over per-entry `index`, NFC name, decimal size and hex SHA-256, NUL-separated, in order. `outbox_digest` appends `\0` plus the manifest digest only when the manifest is non-empty, so an attachment-free S04 queued row keeps its exact digest and still replays.
3. **Reservation is a `pending` row, not a byte counter.** The whole message is reserved in one short `BEGIN IMMEDIATE` transaction before a source is opened (256 MiB/file, 512 MiB and 16 files/message, 4 GiB/scope; local channels use the `NULL` profile scope). A crash leaves a pending row and temp file for the startup sweep. A replayed operation releases the fresh reservation with `pending_ids` because its original rows are already staged.
4. **Inspect and copy are separate pool jobs.** Inspect stats the source, rejects symlink/non-regular/escape, canonicalises and hashes. Copy stats, hashes while writing, fsyncs the temp file, renames, fsyncs the directory, stats again and compares size, modification time and digest; a change is `attachment_changed` with no reference. Jobs carry paths and values only and never a journal handle, so the pool cannot open the journal.
5. **A bounded pool applies backpressure.** `sync_channel(16)` with four worker threads; a full queue returns `service_busy` instead of blocking the service thread. The pool closes its sender before joining workers, so dropping a `FilePool` cannot deadlock.
6. **Fault injection is a trait, not an environment hook.** `FileOps` has `RealFs` and test implementations injected through `DaemonTuning.files`; the production binary has no environment-gated branch (S5-R1).
7. **The sweep grace is injected.** `DaemonTuning.sweep_grace` defaults to 300 s and tests use zero; no test-only environment variable.
8. **Held drafts keep their references by merging manifests.** `hold_draft` copies the outbox `staged_files` into `held_drafts.payload`, the sweep treats held-payload manifests as live references, and `resubmit_commit` copies the manifest back into the new outbox row. A discarded draft is reclaimed.
9. **Remote refusal happens before any file work.** The send/reply parser removes and validates the `attachments` field, then checks `remote_profile`; a profile channel returns `unsupported_remote` before `start_attachment` submits an inspect job or `spool::reserve` writes a row.

## Issues found and fixed during the pass

1. **Partial-poll result loss.** The first `PendingAttach::poll` drained a receiver into a local `results` vector and then restored the original receivers on an incomplete poll, so a result that arrived early was lost and the command waited until timeout. Fixed by keeping `receivers: Vec<Option<Receiver<..>>>` plus `results: Vec<Option<Result<..>>>` for both Inspect and Copy; a finished slot is taken out and its result retained. This is the most important correctness fix in the pass.
2. **Copy submission failure left missing slots.** When `files.copy` failed to submit partway through, the copy phase expected a receiver for every source. It now pads with `None` slots, waits for the submitted jobs and returns `service_busy` after they answer.
3. **The test dispatch helper created a disposable spool.** `dispatch` built a `tempfile::tempdir()` per call, so an attachment send followed by an inbox read would reference deleted files. The helper now uses `dispatch_with` for tests with a persistent spool, and `dispatch` keeps the convenience path for non-attachment tests.
4. **The held-draft test initially kept the local attachment rows.** A local send also writes `message_attachments`, so the reclaimed spool file stayed referenced. The test now removes the local message/attachment/event rows before simulating a queued/held remote row, which matches the real remote path (no local message before acceptance).
5. **Asynchronous removal in the assertion.** `spool::release` submits removal to the pool, so the test polls for the file to disappear rather than asserting immediately.
6. **Windows test compile.** A symlink-escape test in `src/file_io.rs` used a root only inside a `cfg(unix)` block and failed `-D warnings` on the Windows target; the test is now `#[cfg(unix)]`.
7. **Clippy.** An identical-branch `map_err` in `RealFs::inspect` and nested `if` statements in `spool::operation_spool_ids` were simplified; the pool-drop test's unused `caller` field was removed.
8. **Schema-version expectations.** Journal unit tests, `tests/service.rs` and `tests/journal_schema.rs` moved from 7 to 8; the newer-version refusal test is now version 9; incomplete-8 and failed-migration-8 tests were added, along with schema-8 table/index/column checks in the real-daemon upgrade test.

## Retests

- `cargo fmt --check`: pass.
- `cargo clippy --locked --all-targets -- -D warnings`: pass.
- `cargo clippy --locked --target x86_64-pc-windows-gnu --all-targets -- -D warnings` with `/tmp/opencode/zig-tools` on `PATH` and `LIBSQLITE3_SYS_USE_PKG_CONFIG=1`: pass.
- `cargo clippy --locked --target aarch64-apple-darwin --all-targets -- -D warnings` with the same environment plus `CC_aarch64_apple_darwin=aarch64-apple-darwin-clang` and `AR_aarch64_apple_darwin=aarch64-apple-darwin-ar`: pass.
- `cargo test --locked`: 571 bin unit tests and 147 unique integration tests across 20 binaries, all pass. `tests/attachments.rs` adds 4 Linux-native real-daemon tests. The verify log shows extra passing result lines where the credential-store, profile, queue, server-message, sync and thread harnesses re-exec once each.
- Focused: `attachments::` 8, `file_io::` 10, `spool::` 9, `journal::` 37, `service::tests` 41 (including 6 new attachment tests), `tests/attachments` 4, `tests/journal_schema` 2, `tests/cli` 11 — all pass.
- `python3 scripts/verify.py`: exit 0 (ledger check, generated-skill check, Python preview tests, Rust formatting, Clippy, build, all tests and `git diff --check`).

## Evidence

- **Portable names and manifests (`src/attachments.rs`):** table-driven names cover NFC/NFD, case folding, Windows reserved names with extensions, trailing dot/space, separators, control characters and the 255-byte boundary; duplicate detection refuses `Report.txt`/`report.TXT` and two identical names; manifest ordering and digest are asserted; the empty-manifest outbox digest equals the S04 digest. 8 unit tests.
- **Copy protocol and pool (`src/file_io.rs`):** `RealFs` refuses a symlink, a FIFO, a non-regular file and a canonical path outside the root; a changed source returns `Changed`; the copy is 0600 and non-executable; the pool runs off the caller, applies bounded backpressure and has no journal handle; a copy and a hash can run while another connection takes the write lock; a dropped pool does not deadlock. 10 unit tests.
- **Reservation, lifetime and sweep (`src/spool.rs`):** quota reservation happens before copy; pending→staged transitions; unreferenced staged rows and expired pending rows are identified; a queued/uncertain/held reference keeps a remote copy; a local message attachment keeps its file; a discarded draft loses its file; the spool is 0700 and files 0600/no-exec; the sweep removes temp, pending, unreferenced and unknown files. 9 unit tests.
- **Schema 8 (`src/schema_008.sql`, `src/journal.rs`, `tests/journal_schema.rs`):** `spool_files` with the `pending|staged|orphaned` CHECK, `spool_by_scope`, and `message_attachments` with the local/remote origin CHECK and a reference guard; the real-daemon test upgrades a schema-1 fixture to 8 and checks the tables, index and columns; the journal unit tests cover a real 7→8 upgrade, incomplete-8 refusal, failed-migration rollback and the spool/attachment CHECKs. Version 9 is refused as newer.
- **Message commit (`src/messages.rs`):** `publish` computes the conditional digest, stages the reserved rows in the same transaction, writes `messages.manifest_digest`, `outbox.staged_files` and `message_attachments`, and replays a matching operation without duplicating rows. `hold_draft` merges the manifest into the payload and `resubmit_commit` restores it. Inbox and thread add bounded `attachments` metadata. 32 local message tests pass, plus the service-level tests.
- **Service and dispatch (`src/service.rs`):** `PendingAttach` polls inspect then copy between requests; `start_attachment` submits only paths; the daemon loop answers a completed attach, times out with retryable `remote_unavailable` (naming `agent receipt OPERATION_ID` and stating staging may finish) and keeps polling so the commit still lands; `MAX_PENDING_ATTACHMENTS` bounds pinned connections; remote refusal precedes any file work; `queue_list`/`queue_discard` reclaim. Six new portable unit tests cover two-file send + inbox/thread metadata and modes, reply with attachment, remote refusal with no spool row/file/message, quota before copy, escapes/duplicates/symlink/FIFO/missing/changed with no reference, and a held draft keeping its manifest then a discard removing row and file.
- **Real-daemon acceptance (`tests/attachments.rs`, Linux native, 4 tests):**
  - `a_local_send_and_reply_show_attachment_metadata_and_private_files`: two-file send and one-file reply through approved sessions; inbox/thread names, origins, sizes, digests and `verified`; spool 0700 and files 0600/no-exec; logs and event payloads contain no names or body.
  - `escapes_duplicates_and_quota_are_refused_without_a_reference`: `../escape`, absolute path, `Report.txt`/`report.TXT`, symlink, FIFO and missing source each exit 2 `invalid_attachment_name`; no spool row or message; a 4 GiB scope filler refuses `attachment_quota_exceeded`.
  - `interrupted_staging_and_orphan_files_are_swept_on_start`: a pending row with an old timestamp, its temp and final files and an unknown file are all removed by the startup sweep.
  - `a_large_copy_does_not_block_status_inbox_or_a_second_send`: a 256 MiB copy runs while `status`, `inbox` and a second small send each answer within 2 s, and another connection takes `BEGIN IMMEDIATE` promptly, proving no journal transaction spans the copy.
- **CLI (`src/cli.rs`, `tests/cli.rs`):** repeatable `--attach`, missing value, absolute path, `..`, control characters, duplicate portable names and JSON merge are refused before dispatch with exit 2 `invalid_attachment_name`; help lists `--attach`; the deferred budget already includes `send`/`reply`.
- **TUI/snapshot (`src/snapshot.rs`, `src/tui.rs`, `src/ui.rs`):** the snapshot parser reads bounded attachments, the TUI sanitises the name and shows `[file] NAME (SIZE)`, never the digest or spool path; a unit test covers parsing, sanitisation and rendering.

## Risks and limits

- **Changed-original evidence is unit-level, not real-daemon.** The production binary has no test hook (S5-R1), so the deterministic `attachment_changed` case is exercised through injected `FileOps`; the real daemon covers every other refusal. This is recorded honestly rather than claimed as a live-host test.
- **macOS and Windows are not natively verified.** Both targets pass strict cross-Clippy and the portable unit tests; native attachment, session and spool acceptance is deferred to F-065. Windows uses `symlink_metadata` for reparse-point refusal and inherits the per-user directory ACL; that path is compiled but not run here.
- **A copy can outlive the client budget.** The daemon keeps polling after the client timeout and may still commit; the timeout message says so and names the receipt command. The pending-attachment slot is not released early, so a permanently stuck copy can pin a slot until the pool answers; the pool is bounded and the command count is capped.
- **Unicode folding is version-pinned.** A different build with different normalization tables could disagree; both hosts must run the same Postquay build, as documented.
- **Sweep timing.** The default grace is 300 s, so a service restarted immediately after a crash does not remove a fresh pending row; the temp file is always removed and the row is swept after the grace. Tests inject zero.
- **No server attachment migration.** The server schema stays 6 and remote attachment sends remain `unsupported_remote` until F-029.

Verdict: clean
