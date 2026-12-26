# F-056 working pass 1 review

Owner: deepseek. Branch: `sprint/s10`. Reviewed revision: the uncommitted
working tree on `sprint/s10` (no commit made), diff against `HEAD`. Scope:
cutover and rollback rehearsal (local migration 19, `postquay legacy cutover
plan|freeze|import-delta|parity|activate|rollback-export|status`), the S10 exit
demonstration, docs and tests.

## What changed

- `src/schema_019.sql`: `legacy_cutovers` (one persisted state machine per
  channel, content-free watermarks, delta batch, parity report, rollback export
  and reason) and `legacy_quarantine` (item ID, kind, documented reason, bounded
  content-free detail), with the partial unique index
  `legacy_cutover_one_open`. The delta batch `RESTRICT`s its import batch; every
  report is bounded to 8 KiB.
- `src/journal.rs`: `SCHEMA_VERSION = 19`, the 19 migration entry, `V19_TABLES`,
  column lists and index validation, the updated table count (28), a 19→20
  future-version test and unit tests for 18→19 and a failed 19 leaving 18
  intact.
- `src/legacy/cutover.rs`: the state machine (`planned`, `frozen`,
  `delta_imported`, `parity_ok`, `active`, `rolled_back`), durable
  compare-and-set transitions, the ordered watermark digest, freeze holding
  publications and freezing the attachment, parity over counts, ordered IDs,
  per-message legacy and attachment-subset manifest digests, attachment digests
  and unresolved-thread IDs digests, the rollback export plan and writer
  (legacy layout, verified manifests, temp-then-rename, canonical target
  refusals, symlink refusal), quarantine reasons, detach abandonment and
  start-time reconciliation. It reuses `src/legacy/import.rs` for the delta,
  `src/legacy/share.rs` for read-only verification and `src/legacy/writer.rs`
  for the bundle writer.
- `src/service.rs`: `legacy_cutover_*` client calls and dispatch; a deferred
  `PendingCutover` whose read-only share scan and bundle write run off the
  service thread and whose short journal transition stays on it; freeze stops
  this device's adapter and cancels pending wakes; `import-delta` reuses
  `PendingImport` with a cutover completion CAS; `activate` retires the
  attachment; `rollback-export` stops the channel, writes the bundle and
  re-enables the writer; detach closes an open cutover; start reconciles every
  non-terminal cutover; cutover commands get the deferred client budget.
- `src/domain.rs`, `src/cli.rs`: `legacy_parity_failed` (exit 8) and
  `legacy_export_failed` (exit 2, `not_empty|inside_share|write_failed`), the
  `legacy cutover` route with `--channel` and `--out`, the help text and the CLI
  exit mapping.
- Tests: new `tests/legacy_cutover.rs` (2 acceptance tests), new
  `tests/exit_s10.rs` (Linux-only exit demonstration, no skip path), extensions
  to `tests/journal_schema.rs`, `tests/cli.rs`, `tests/service.rs`,
  `tests/lifecycle_admin.rs`, `tests/sync.rs` and a repeat-delta-import
  retirement test in `tests/local_trim.rs`.
- Docs: `docs/legacy-protocol.md` (cutover/rollback section and runbook),
  `docs/delivery.md` steps 4–5, `docs/system.md` adapter boundary,
  `docs/removal.md` production procedure, `docs/retention.md` closing
  paragraph, `docs/experience.md` day-to-day controls, `README.md` and the
  F-056 evidence in `docs/hld/16-development-backlog.md`.

## Issues found and fixed in this pass

1. Parity compared the attachment-subset digest against the legacy manifest
   digest for messages with no attachments. Fixed to compare the exact
   `messages.manifest_digest` value F-055 stores (`None` when there is no
   attachment subset), so clean imports reach `parity_ok`.
2. The CLI `service_exit_code` lacked the F-056 codes, so `legacy_parity_failed`
   exited 2 instead of 8 and `legacy_export_failed` relied on the catch-all.
   Both mappings are now explicit.
3. The schema CHECK clauses were split across lines, so the SQL text assertions
   could not see the documented state and reason lists. The clauses are now on
   one line each.
4. The exit-test share writer omitted `subject` from `message.json`, which the
   reader correctly rejected as `invalid_subject`; the fixture now writes it.
5. Journal and lifecycle/service tests still asserted schema 18 and 26 tables;
   they now assert 19 and 28, and the future-version refusal uses 20.
6. Clippy `type_complexity` on the parity/export tuple maps and
   `needless_borrow` in the tests were fixed; the cutover module no longer
   carries unused constants or fields.

## Acceptance evidence

`tests/legacy_cutover.rs`:

- `state_machine_parity_rollback_and_read_only_share`: plan is idempotent and
  records two messages; freeze stops the writer, sets the attachment
  `frozen/cutover` and holds a seeded pending publication; a legacy-side delta
  imports (1 inserted, `complete`, `has_more:false`); parity is equal and
  content-free; activate retires the attachment and keeps the held publication
  held; rollback-export writes a bundle with one representable local message and
  one quarantined `work_transferred` event (IDs and reason only), verifies every
  manifest, returns the publication to `pending` and sets the attachment `idle`;
  the share snapshot is identical before and after every Postquay command.
- `parity_mismatch_crash_resume_detach_and_export_refusals`: activate is refused
  from `planned` (exit 6, `reason:"state"`); a crash between freeze and
  activation is simulated by stopping and restarting the daemon, after which the
  state is still `frozen`, the writer still frozen and `status` reports it; a
  clean delta imports, then an unimported share message makes parity fail with
  exit 8, `legacy_parity_failed`, `fields` including `counts`, state still
  `delta_imported` and the share unchanged; a non-empty target and a target
  inside the share are refused with `legacy_export_failed` and
  `reason:"not_empty"|"inside_share"`; detach closes a non-terminal cutover
  `rolled_back` with `detached_after_activation`, and a planned cutover with
  `detached_before_freeze`.

`tests/exit_s10.rs` (Linux, no skip): replays a synthetic share twice (2 then 0
inserted, same message count and share tree), plans, freezes, restarts the
daemon, imports the delta (1 inserted), checks equal parity without content,
rolls back to a separate bundle with verified manifests and empty quarantine,
and proves the share's entry set, sizes, modes and mtimes never changed. It
finishes in about 0.4 s and prints that it was never skipped.

`tests/local_trim.rs` proves a repeat legacy import honours an evicted local
retirement: `inserted:0`, `honoured_retirements:1` on both runs, the placeholder
stays empty and `evicted_at` remains set.

`tests/journal_schema.rs` proves the schema-1 fixture upgrades to 19, the two
tables, their columns and the partial unique index survive restarts, and an
incomplete or failed 19 is refused without migrating (a failed 19 leaves 18).

## Checks (exact commands and results)

- `cargo fmt --all && cargo fmt --check`: clean.
- `cargo clippy --locked --all-targets -- -D warnings`: clean.
- `cargo test --locked --bin postquay journal`: 68 passed, 0 failed.
- `cargo test --locked --test journal_schema`: 2 passed, 0 failed.
- `cargo test --locked --test cli`: 30 passed, 0 failed.
- `cargo test --locked --test legacy_cutover`: 2 passed, 0 failed.
- `cargo test --locked --test exit_s10`: 1 passed, 0 failed.
- `cargo test --locked --test local_trim`: 6 passed, 0 failed.
- `cargo test --locked --test legacy_import`: 7 passed, 0 failed.
- `cargo test --locked --test lifecycle_admin --test sync`: passed.
- `cargo test --locked`: every test binary passed; `cargo test --locked --
  --list` reports 1,507 test names (including the Linux-gated ones).
- `python3 scripts/verify.py`: exit 0 (all Rust, script and Python checks plus
  `git diff --check`).
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo
  clippy --locked --target x86_64-pc-windows-gnu --all-targets -- -D warnings`:
  clean.
- `PATH=/tmp/opencode/zig-tools:$PATH
  CC_aarch64_apple_darwin=/tmp/opencode/zig-tools/aarch64-apple-darwin-clang
  AR_aarch64_apple_darwin=/tmp/opencode/zig-tools/aarch64-apple-darwin-ar
  CXX_aarch64_apple_darwin=/tmp/opencode/zig-tools/aarch64-apple-darwin-clang
  LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --target
  aarch64-apple-darwin --all-targets -- -D warnings`: clean.

## Platform limits

Native macOS and Windows acceptance is deferred to F-065. `tests/exit_s10.rs`
is `#![cfg(target_os = "linux")]` with no skip path because the rehearsal needs
the approved-session path and no Secret Service; on Linux it always runs. Both
cross-Clippy targets are installed and clean on this host with the zig-tools C
cross-compilers; no cross-built binary was executed. No real share, host, model
credit, live channel or server was contacted, and no environment hook was added
to production code.

Verdict: clean
