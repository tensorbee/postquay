# F-055 working review, pass 3 (DeepSeek self-review)

Branch: `sprint/s10`. Reviewed the uncommitted F-055 working tree at
`081774fc9df2987b23b938c0375c4ac8df099eea` (pass 1 plus this pass) against
`.claude/plans/F-055-design.md`, `.claude/plans/S10-design-rulings.md` and the
pass-2 findings in `.claude/reviews/F-055-working-pass-2.md`.

## Reviewed diff and files

The diff is the uncommitted working tree on `sprint/s10`; nothing was committed.
F-055 paths:

- New: `src/schema_018.sql`, `src/legacy/import.rs`, `tests/legacy_import.rs`.
- Modified: `src/journal.rs`, `src/service.rs`, `src/cli.rs`, `src/domain.rs`,
  `src/legacy/mod.rs`, `src/legacy/adapter.rs`, `tests/journal_schema.rs`,
  `tests/cli.rs`, `README.md`, `docs/legacy-protocol.md`, `docs/delivery.md`,
  `docs/system.md`, `docs/retention.md`, `docs/removal.md`,
  `docs/hld/16-development-backlog.md`.
- Unchanged by this pass: the sprint ledgers, `AS_BUILT.md`,
  `docs/sprints/as-built/` and the plan files.

## Scope

Every F-055 acceptance clause: local migration 18 only (S10-R1); the existing
stopped local channel, two distinct mapped agents, unresolved-parent handling,
the 500-message/256-MiB bound and `has_more` (S10-R2); the read-only source share
(S10-R3); preserved IDs, timestamps, kind and legacy provenance with no wake,
receipt, claim or notification (S10-R5); idempotency by original ID plus manifest
digest and retirement honouring (S10-R6); content-free reports (S10-R7); the
F-028 spool bounds, file-pool copies off the service thread (S5-R3) and release
of reserved rows on every non-committing outcome. I traced each clause through
the code, the journal schema and the tests, and examined stale state, concurrent
writes, failed operations, crash recovery, redaction and unsupported platforms.

## Pass-2 findings, fixes and tests

1. **Whole-share preflight ran on the service thread (S5-R3). Fixed.**
   `src/legacy/import.rs` now splits the read-only work: `scan_share` lists both
   role directories and reads/hashes every `channel.json`, `message.json`,
   manifest, body and attachment; `build_plan` performs only the short journal
   reads, ordering, bounds and digest assembly. `src/service.rs` spawns the scan
   on a named worker thread (`postquay-legacy-import-scan`) and returns a
   deferred import; the service thread joins the scan, builds the plan, inserts
   the batch and commits the chunks. A test-only synchronous `preflight` wrapper
   remains for the unit tests. Test: `tests/legacy_import.rs::
   a_slow_preflight_keeps_the_daemon_answering` imports a share with a 64 MiB
   attachment, proves `channel list` answers in under two seconds while the scan
   is still running, and then proves the import completes with the expected
   message and attachment.

2. **`--dry-run` did not check attachment digests. Verified and pinned.** The
   preflight already hashed every attachment (`share::sha256_file` in
   `scan_message`) before comparing it with the manifest; the dry run runs the
   same scan. The gap was test evidence, not code. Test:
   `tests/legacy_import.rs::
   a_dry_run_refuses_a_corrupted_attachment_digest_and_writes_nothing` corrupts
   `evidence.bin` to the same length with different bytes, proves the dry run is
   `legacy_manifest_mismatch` (exit 8), and proves the journal has no message,
   event, attachment, batch or provenance row and the share snapshot is
   unchanged.

3. **Other channel operations could race a deferred import. Fixed.**
   - `src/service.rs` tracks active import channels in an in-memory set for the
     whole run, including the preflight scan before any batch row exists, and
     refuses `channel_start`, `legacy_attach`, `legacy_detach` and a local
     `history_apply` trim with `legacy_conflict {reason:"import_running"}` (exit
     6). The scheduled local policy skips a channel with an import in flight, so
     a scheduled trim cannot race the chunks. Profile-scoped archive, purge and
     member commands cannot target a local import channel (the import already
     refuses a profile or remote channel), so no extra local guard is needed.
   - `commit_chunk` re-checks under `BEGIN IMMEDIATE` that the channel is still a
     stopped local channel, has no `running` legacy adapter and has no
     `local_trims` row in `pending`/`rows_done`/`files_done`. On a failure it
     writes nothing, returns `stopped:true`; the service releases every reserved
     spool row of the chunk and ends the batch `partial` with
     `last_error:"import_running"`, reporting `has_more:true` so the next run
     resumes. An attached but stopped channel (the frozen cutover target) is
     still importable, as the plan requires.
   - Tests: `tests/legacy_import.rs::
     channel_mutations_are_refused_while_an_import_is_running` starts a 64 MiB
     import and proves `channel start`, `legacy attach` and `legacy detach` are
     refused with `legacy_conflict {reason:"import_running"}`, then proves the
     import completes and leaves the channel stopped.
     `src/legacy/import.rs::tests::
     a_chunk_refuses_to_commit_when_the_channel_is_no_longer_importable` proves a
     started channel, a pending local trim and a running adapter each stop the
     chunk with no message written, and that an attached but stopped channel
     still commits.

## Self-review issue found and fixed

- The daemon timeout path calls `fail` and then takes the outcome envelope; on
  the next poll the preflight receiver would have been read again and could have
  restarted an already-answered import. `PendingImport::poll` now treats a
  `Done` phase as finished even when the outcome was already taken. The normal
  completion, preflight failure and timeout paths were rechecked; the entry is
  removed on the next poll and the active-import entry is cleared with it.

## Retests and evidence

- `cargo test --locked --bin postquay import::tests`: 8 passed, 0 failed
  (includes the new commit-guard test).
- `cargo test --locked --test legacy_import`: 10 passed, 0 failed (includes the
  new preflight-responsiveness, corrupted-dry-run and mutation-refusal tests).
- `cargo test --locked --bin postquay`: 1,068 passed, 0 failed.
- `cargo fmt --check`: clean.
- `cargo clippy --locked --all-targets -- -D warnings`: clean.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo
  clippy --locked --all-targets --target x86_64-pc-windows-gnu -q -- -D
  warnings`: clean.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1
  CC_aarch64_apple_darwin=aarch64-apple-darwin-clang
  AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked
  --all-targets --target aarch64-apple-darwin -q -- -D warnings`: clean.
- `python3 scripts/verify.py`: exit 0. Ledger/skill checks, 25 Python script
  tests, Python preview tests, formatting, native Clippy, build and the Rust
  suite all passed; 1,520 Rust tests passed, 0 failed. `git diff --check` and
  `git diff --cached --check` were the final commands and were clean.

## Platform limits

- Native execution and acceptance were run on Linux only; the F-055 integration
  target is `#![cfg(target_os = "linux")]` because the service fixtures use Unix
  process and permission behaviour. Windows x64 and macOS ARM64 compile cleanly
  under strict cross Clippy, but native acceptance on both remains deferred to
  F-065 as the plan states.
- No real Desktop/comms share, credential, identity provider, coding host or
  agent message was used. Every share in the tests is a synthetic fixture under a
  disposable temp directory, and no test writes to a real share (S10-O1, S9-O1,
  S9-R4).

Verdict: clean
