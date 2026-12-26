# F-056 working review, pass 3 (DeepSeek self-review)

Branch: `sprint/s10`. Reviewed the uncommitted F-056 working tree at revision
`b9eafc5` after DeepSeek fix pass 3. Base of the story diff is `b9eafc5`; the
worktree is uncommitted.

## Scope

Fix pass 3 addresses both findings in
`.claude/reviews/F-056-working-pass-2.md` and re-runs the full self-review of
the F-056 diff against `.claude/plans/F-056-design.md` and
`.claude/plans/S10-design-rulings.md` (S10-R1 to S10-R7).

Changed in this pass:

- `src/legacy/cutover.rs`: `activation_check` (share re-scan and peer `.lock`
  refusal), whole-share `scan_digest` in the parity report, `validate_target`
  (write-free target validation) and `prepare_target` refactor, and the
  `complete_delta` CAS accepting `parity_ok`.
- `src/service.rs`: `legacy cutover activate` is now a deferred cutover step
  whose read-only scan runs off the service thread; `CutoverAction::Activate`
  and `CutoverPhase::Validate`; `rollback-export` validates the target on a
  worker before stopping anything; `channel_stopped_error`; `import-delta`
  accepts `parity_ok`; `PendingCutover::poll` takes an optional legacy runtime.
- `src/domain.rs`: `legacy_export_failed_after_stop`.
- `tests/legacy_cutover.rs`: three focused tests plus helpers
  (`channel_desired`, `start_channel`, `seed_local_missing_attachment`).
- `docs/legacy-protocol.md`, `docs/delivery.md`: activation re-check, the
  `import-delta` recovery from `parity_ok`, target validation before the stop
  and the stopped-channel error after a validated write failure.

Full story file list (uncommitted, including new files): `README.md`,
`docs/delivery.md`, `docs/experience.md`, `docs/hld/16-development-backlog.md`,
`docs/legacy-protocol.md`, `docs/removal.md`, `docs/retention.md`,
`docs/system.md`, `src/cli.rs`, `src/domain.rs`, `src/journal.rs`,
`src/legacy/cutover.rs` (new), `src/legacy/mod.rs`, `src/schema_019.sql` (new),
`src/service.rs`, `tests/cli.rs`, `tests/exit_s10.rs` (new),
`tests/journal_schema.rs`, `tests/legacy_cutover.rs` (new),
`tests/lifecycle_admin.rs`, `tests/local_trim.rs`, `tests/service.rs`,
`tests/sync.rs`. Ledger files `docs/sprints/BACKLOG.md` and
`docs/sprints/CURRENT_SPRINT.md` were already modified before this pass and were
not edited here.

## Findings fixed

1. **Medium, pass 2 finding 1: a late peer write after parity was silently
   lost at activation.** `legacy_cutover_activate` now runs as a deferred
   cutover step: a read-only share scan runs on a worker thread, then
   `cutover::activation_check` refuses with `legacy_conflict
   {reason:"share_changed"}` when the fresh ordered digest or message count
   differs from the parity report, and with `reason:"peer_writer_active"` while
   the peer role's `.lock` exists. Both refusals leave the state at `parity_ok`.
   The parity report now stores the whole-share `scan_digest`, and the check
   also refuses a stored report whose `equal` is false (a failed re-parity from
   `parity_ok`), which the first fix draft would otherwise have allowed.
   `import-delta` and `complete_delta` accept `parity_ok`, so the operator can
   import the late delta and run parity again from the committed state.
   Tested by `activate_rechecks_the_share_and_the_peer_lock`: late peer message,
   failed re-parity, peer `.lock`, then a clean activation; every refused step
   leaves `parity_ok` and the share unchanged.

2. **Low, pass 2 finding 2: a refused export stopped the channel first.**
   `rollback-export` now starts a target-validation worker
   (`cutover::validate_target`, which never creates or writes the target) and a
   share-scan worker. The channel is stopped only after validation succeeds, in
   the new `CutoverPhase::Validate`. A non-empty, inside-share, containing or
   symlink target therefore leaves a running channel running. If the bundle
   write fails after validation, `channel_stopped_error` returns
   `legacy_export_failed` with `details.reason`, `details.channel_stopped:true`
   and a message telling the operator to run `postquay channel start NAME`.
   Tested by `a_refused_export_target_leaves_a_running_channel_running` and
   `a_write_failure_after_validation_reports_the_stopped_channel` (a missing
   spool file makes the copy fail after the stop; the channel is stopped, the
   error says so, and the target stays empty).

## Self-review trace

- **Local migration 19 only.** `src/schema_019.sql` is the only new migration;
  server 001-015 and local 001-018 are untouched (S10-R1).
- **State machine and crash resume.** Every step is one compare-and-set on
  `legacy_cutovers.state`; startup reconciliation keeps a non-terminal cutover
  frozen and an `active` one retired; no step replays on start. `activate` now
  also fails closed on a stale parity report.
- **Freeze scope.** Freeze stops only this device's writer and records the
  watermark; `status` still reports the peer `.lock` presence (S10-R2).
- **Read-only source share.** Plan, freeze, import-delta, parity, activate and
  rollback-export only read the share; validation and the bundle write happen
  outside it. The exit test never attaches the adapter to the source share and
  snapshots the whole tree (entry set, bytes, modes, mtimes) before and after
  (S10-R3).
- **Export target.** `validate_target` and `prepare_target` refuse the share,
  anything inside it, anything containing it, a symlink, a non-directory and a
  non-empty directory using canonical paths, and install by temp-then-rename
  (S10-R4). File I/O runs off the service thread.
- **No authorship or notifications.** Cutover steps create no wake, receipt,
  claim or notification (S10-R5).
- **Idempotency and retirement.** Delta import keeps F-055's ID/digest
  idempotency and honours retirement; a re-run inserts nothing (S10-R6).
- **Redaction.** Parity reports, status, quarantine rows and the new error
  details carry IDs, digests, counts, role names and state words only (S10-R7).
  The tests assert the body and subject markers never appear.
- **Concurrency and failure.** The deferred scan, validation and export all run
  on worker threads; the short journal transitions stay on the service thread.
  A refused target leaves the channel untouched; a post-validation write
  failure is reported honestly with the channel stopped. Timeouts still leave
  the last committed state and the next command continues.

## Retests

- `cargo test --locked --test legacy_cutover`: 5 passed, 0 failed.
- `cargo test --locked --test exit_s10`: 1 passed, 0 failed, completed in
  under 1 s (never skipped, Linux-only).
- `cargo test --locked --bin postquay
  legacy::cutover::tests::validating_a_target_does_not_create_or_write_it`:
  1 passed.
- Full `cargo test --locked`: 93 result lines, 1538 passed, 0 failed.
- `cargo fmt --check`: clean.
- `cargo clippy --locked --all-targets -- -D warnings`: clean.
- Windows cross Clippy and macOS ARM64 cross Clippy: clean.
- `python3 scripts/verify.py`: exit 0.

## Evidence

Commands and results from the settled tree:

```
cargo test --locked --test legacy_cutover
  running 5 tests ... test result: ok. 5 passed; 0 failed; 0 ignored
cargo test --locked --test exit_s10
  test exit_s10_cutover_and_rollback_rehearsal ... ok
  test result: ok. 1 passed; 0 failed; 0 ignored (finished in 0.36s)
cargo test --locked --bin postquay validating_a_target_does_not_create_or_write_it
  test result: ok. 1 passed; 0 failed
cargo test --locked
  93 test-result lines: 1538 passed, 0 failed, 0 ignored
cargo fmt --check
  (no output, exit 0)
cargo clippy --locked --all-targets -- -D warnings
  Finished `dev` profile; exit 0
PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 \
  cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -q -- -D warnings
  exit 0
PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 \
  CC_aarch64_apple_darwin=aarch64-apple-darwin-clang \
  AR_aarch64_apple_darwin=aarch64-apple-darwin-ar \
  cargo clippy --locked --all-targets --target aarch64-apple-darwin -q -- -D warnings
  exit 0
python3 scripts/verify.py
  VERIFY_EXIT:0
```

The new tests prove: a late peer message after parity and a failed re-parity
both refuse activation with `share_changed` and keep `parity_ok`; a peer `.lock`
refuses with `peer_writer_active`; the operator can recover through
`import-delta` + `parity` and then activate; a non-empty export target leaves a
running channel running; and a post-validation write failure reports the
stopped channel, leaves the target empty and keeps the cutover `active`.

## Platform limits

Native macOS and Windows acceptance is deferred to F-065. `tests/exit_s10.rs`
and `tests/legacy_cutover.rs` are `#![cfg(target_os = "linux")]`; the exit test
has no skip path. Windows x64 and macOS ARM64 are covered by strict cross
Clippy only. No real Desktop/comms share, real credentials, server, identity
provider or coding host was used; every share, spool, journal and bundle is a
synthetic disposable fixture.

Verdict: clean
