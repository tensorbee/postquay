# F-041 working review, pass 3 (DeepSeek fix pass)

Reviewed: the working tree on `sprint/s07` over `ad321d1` (F-040), fixing the two findings in `.claude/reviews/F-041-working-pass-2.md` (Claude microscope, `Verdict: changes requested`), against `.claude/plans/F-041-design.md`, the binding S07 rulings (S7-R1, S7-R2 decisions 8 to 16, S7-R3, S7-R6, S7-R9, S7-R11, S7-R12), `docs/removal.md` § Production procedure steps 5 to 7, `docs/retention.md` § Decide what qualifies and § Synchronisation and recovery, `docs/system.md` § Durable records and § Publish and replay, `docs/agents.md` § Operator workflow and § Portable command surface, `docs/experience.md` § Day-to-day controls and § Terminal specification, `docs/coordination.md` § Stop or disconnect, `docs/digitalocean.md` § Proposed wire contract and § Backup and restore runbook, and `docs/hld/16-development-backlog.md` § F-041.

Diff scope of this pass (pass 1's other files are unchanged):

- `src/server/purge.rs` — failure recording and resume (new `fail`, `RESUME_PHASES`, `FAILURE_CLASSES`, `remaining_channel_files`, `failure_report`, `job_channel`, `observe_failure`, `record_failure`; changed `step`, `verify`, `run_job`; six new unit tests).
- `src/server/db.rs` — `WriteRequest::PurgeFail` and `WriterClient::try_purge_fail`.
- `tests/server_purge.rs` — one Unix-gated real-server test.
- Docs: `README.md`, `docs/agents.md`, `docs/digitalocean.md`, `docs/experience.md`, `docs/hld/16-development-backlog.md`, `docs/removal.md`, `docs/retention.md`, `docs/system.md`.

`docs/sprints/BACKLOG.md` and `docs/sprints/CURRENT_SPRINT.md` remain the pre-existing sprint-claim edits; `docs/sprints/as-built/` was not touched. No migration was edited: migration 012's `error_class TEXT` has no CHECK constraint, so the new content-free codes need no schema change, and migrations 001 to 011 are untouched.

## Finding 1 (Medium): a persistent file or step error made the job spin silently

Fixed. A step error (`step_failed`), a failed `delete_channel_files` (`file_delete_failed`) and a failed rescan (`rescan_failed`) now record the job `failed` instead of only logging a warning:

- `run_job` (`src/server/purge.rs`) calls `record_failure` on each of the three error paths and returns, so the run stops.
- `record_failure` reads only the job's channel ID on a read connection (`job_channel`), observes the residual state on a blocking task (`observe_failure`: remaining staged/payload files and bytes, held leases, WAL bytes, sweep checkpoint, open download streams) and submits one writer request; no file I/O is inside the writer transaction (S5-R3).
- `fail` (`src/server/purge.rs`) writes `phase='failed'`, `outcome='failed'`, a content-free `error_class` and `report_json`, and keeps the checkpoint's failing phase so a restart repeats that step. `FAILURE_CLASSES` normalises any other value to `step_failed`, so an error message can never leak into `error_class`. A terminal job is left untouched, so a late failure cannot rewrite a completed or already failed record.
- `failure_report` carries `live_rows:null` when rows were not read, the remaining `staged_bytes`/`payload_files`, `open_file_handles`, `held_backups` with the latest expiry, `wal_bytes`, `sweep_checkpoint`, and `snapshots:"unknown"`/`off_host_backups:"unknown"`; it never claims zero removal or physical erasure.
- `step`'s `failed` resume now accepts every resumable phase (`RESUME_PHASES`), so a step failure in `revoking`, `inventory`, `draining` or `verifying` repeats that phase instead of falling back to `rescanning`. The resume clears `outcome`, `error_class`, `completed_at` and the stale failure report, so `job status` never shows a previous run's report beside a retrying job.
- Because the job is now `failed`, `worker`'s `pending_jobs(false)` excludes it and the 250 ms inner retry loop ends; the job is retried once per wake (request or startup) and otherwise waits for the next restart, as decision 13 requires.

Tests:

- `failure_tests::a_file_deletion_failure_is_recorded_with_remaining_counts_and_resumes_files` proves `error_class:"file_delete_failed"`, the residual byte/file counts, the preserved `deleting`/`files` checkpoint and that the resume repeats `DeleteFiles`.
- `failure_tests::a_step_failure_keeps_the_failing_phase_for_the_resume` proves `step_failed`, the preserved `revoking` checkpoint, the cleared failure report and that the resume re-enters `revoking` and reaches `Drain`.
- `failure_tests::a_late_failure_never_rewrites_a_terminal_job` proves a completed/removed job keeps its phase, outcome, empty error class and report.
- `failure_tests::an_unknown_failure_class_is_stored_as_a_fixed_code` proves a content-bearing class string is stored as `step_failed` and never reaches the report.
- `tests/server_purge.rs::an_unremovable_channel_file_fails_honestly_and_resumes_after_a_restart` (Unix-gated) makes `files/<channel>/locked` unremovable (mode 0500) on the real server: the job reports `failed`, `error_class:"file_delete_failed"`, `staged_bytes>0`, `payload_files>=1`, `live_rows:null`, `snapshots:"unknown"`, the checkpoint phase `deleting`, writes no tombstone; it is still `failed` with the same `updated_at` after 1.5 s (no retry loop); after the permission is fixed and the server restarted the job completes with exactly one tombstone and the channel directory removed.

## Finding 2 (Low): a verification failure with live rows resumed at the wrong step

Fixed. `verify` (`src/server/purge.rs`) now chooses the resume phase from the cause: `live_rows != 0` records `failed` with checkpoint phase `deleting` and resets `table` to `DELETE_TABLES[0]` (the checkpoint may already sit on the `files` step, which would otherwise skip deletion again); a file-only failure keeps checkpoint phase `rescanning`. The original `archived_at`/`purge_requested_at`/`observed` checkpoint fields are still retained, so a later tombstone stays accurate.

Tests:

- `failure_tests::a_verification_failure_with_live_rows_resumes_at_the_first_deletion_table` proves `error_class:"verification_failed"`, checkpoint phase `deleting` with `table=notice_receipts`, `report.live_rows=2`, and that the resume deletes every live table (including the channel and lifecycle rows) before reaching `DeleteFiles`.
- `failure_tests::a_verification_failure_with_only_files_resumes_at_rescanning` proves a file-only failure keeps `rescanning`, reports `live_rows:0` and `payload_files:1`, and resumes with `ScanFiles`.

## Own microscope findings fixed during this pass

- The first version of the Unix integration test waited for `completed|failed` after the restart, so the stale `failed` row left by the first run satisfied the wait before the resumed job ran. It now waits for `completed` only; readiness is printed before the resumed job finishes. Re-ran the test three times consecutively, all passed.
- A resumed job kept the previous failure report until a later phase overwrote it. `step` now clears `report_json` to `{}` when it resumes a failed job, and the step-failure unit test asserts it.
- The initial `failed` resume filter only knew `deleting`/`rescanning`/`verifying`; a step failure in `revoking`/`inventory`/`draining` would have resumed at `rescanning`. It now covers every resumable phase.

Rechecked and unchanged: the purge fence (`channel_not_open` while `purging`), the restore-vs-purge CAS, the content-free inventory/tombstone and the account-keyed receipt are untouched by this pass; the failure path writes only `purge_jobs` fields and never a tombstone, audit completion row or receipt. The failure report, checkpoint and error class carry counts, IDs and fixed state words only; the existing content sweep in `tests/server_purge.rs` includes `report_json` and still passes. No environment-gated test hook was added (R1); the Unix permission setup is test-only.

## Retests (exact commands and results)

- `cargo test --locked --bin postquay failure_tests` — 6 passed, 0 failed.
- `cargo test --locked --test server_purge` — 8 passed, 0 failed (the new Unix test passed three consecutive runs).
- `cargo fmt --check` — clean.
- `cargo clippy --locked --all-targets -- -D warnings` — exit 0.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -q -- -D warnings` — exit 0.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -q -- -D warnings` — exit 0.
- `cargo test --locked` — 1157 passed, 0 failed (864 unit tests in the binary, including the 6 new ones, plus the integration suites).
- `python3 scripts/verify.py` — exit 0, same 1157 passed, 0 failed; ledger check, skill sync check, workflow unit tests, Python preview tests, formatting, Clippy, build and tests all passed.

## Platform limits

Linux is exercised natively, including the real-server unremovable-file failure and restart recovery (Unix-gated; the permission check requires an unprivileged server user, as in this environment) and the real-binary `postquay job status` flow inside a disposable Secret Service (`tests/purge_job.rs`). macOS ARM64 and Windows x64 are strict cross Clippy targets only; the Unix permission test is compiled out there and native purge acceptance remains deferred to F-065. The off-host backup restore and physical-erasure claims remain operator-run external gaps. No real credential, keyring, identity provider, channel, backup destination or agent message was used.

Verdict: clean
