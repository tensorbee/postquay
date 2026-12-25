# F-047 working review, pass 3 (DeepSeek fix pass)

Reviewed the uncommitted working tree on `sprint/s08` against `.claude/plans/F-047-design.md`, the pass-2 findings in `.claude/reviews/F-047-working-pass-2.md`, and S8-R1, R7, R8, R9, R11, R12 and S5-R6. The pass-1 implementation is kept; this pass fixes only the two pass-2 findings and the documentation they require.

Reviewed diff: the F-047 working tree over `HEAD 8fc2019` (`F-046 Authorised server history trim`). Fix-pass files:

- `src/server/retention.rs` (F-046 reclamation order, lease handoff, restore-superseded terminal state, unit tests)
- `src/server/purge.rs` (F-047 restore reconciliation order, restored active-job handling, unit tests)
- `docs/retention.md`, `docs/system.md`, `docs/removal.md`, `docs/hld/16-development-backlog.md` (crash-safe reclamation, lease handoff and `restore_superseded`)
- `.claude/scratch/F-047-progress.md` (handoff facts)

No migration changed. Local 14 remains the only F-047 migration; server 014 remains F-046's. No production clock hook or environment-gated test seam was added (R1, S8-R11).

## Scope

- Finding 1: a crash after the blob rows commit and before the file removal left retired bytes without a `blobs` row, so neither the trim reclaim query, the restore re-application nor the F-030 sweep could find the file.
- Finding 2: restore re-application failed when the restored database already had an active trim job for the channel, because the synthetic `source='restore'` insert violated `trim_jobs_one_active`; reconciliation returned `Internal` and the server never became ready.
- The fix must keep S8-R7 (scoped delete triggers), S5-R6 (maintenance leases block blob reclamation) and the honest bytes-reclaimed report.

## Finding 1: crash between the blob-row commit and file removal

**Fix.** Reclamation now removes the file before deleting the `blobs` row, so the row is the durable record that lets the next run re-select the same blob.

- `src/server/retention.rs::reclaim_batch` selects the reclaimable blobs and commits only the `reclaiming` plan; it no longer expires uploads or deletes `blobs` rows. `trim_files_done` deletes a `blobs` row only for a blob the worker reports as `handled` (removed or already absent), and expires the owning upload in the same transaction first. A crash between the plan commit and the file removal leaves the row in place; the next `trim_step` re-selects it. A failed file removal keeps the row and records the content-free `file_delete_failed` class, resumable from `reclaiming`.
- An unexpired maintenance lease still blocks reclamation (S5-R6). `delete_trim_files` returns the selected IDs as `deferred`; `trim_files_done` expires the owning upload so the trim job stops claiming the blob, keeps the `blobs` row so the F-030 sweep can still find and reclaim the file, and advances to `verifying` without counting the deferred bytes. The sweep removes files, never rows, so no bytes are orphaned.
- `src/server/purge.rs::reconcile_message_retired` keeps the synthetic `source='restore'` job in place across the file work. It commits the retirement rows, then loops: set `reclaiming`, select a bounded batch of blobs, remove their files, delete their rows and expire their uploads. The synthetic job and `trim_items` row are removed only after every file is gone, so a crash at any point leaves the pending deletion record and the rows available for the next start to re-apply and re-select. A file that cannot be removed returns an error before its row is deleted, so the server refuses readiness (`deletions_invalid`) instead of serving with orphan bytes.

**Tests.**

- `src/server/retention.rs::tests::a_crash_between_reclaim_and_file_removal_leaves_no_orphan_blob` commits the reclaiming plan, stops before the file removal and before `trim_files_done`, then runs the next step. It asserts the same blob is re-selected, the file is removed and the `blobs` row is deleted only after the file is gone, the job reaches `verifying`, and the checkpoint reports one file and four bytes reclaimed.
- `src/server/retention.rs::tests::an_unexpired_lease_hands_the_blob_to_the_sweep_without_orphaning_it` asserts a lease defers the file, the upload is expired with `blob_id=NULL`, the `blobs` row is kept for the F-030 sweep, the job advances to `verifying`, and `bytes_reclaimed` stays zero so deferred bytes are never claimed.
- `src/server/purge.rs::scan_tests::a_crash_between_restore_reclaim_and_file_removal_resumes_and_removes_the_blob` constructs the state after the retirement transaction and the reclaiming plan commit (synthetic restore job `reclaiming`, thread rows gone, retirement row present, blob row and file present) and re-applies the same record. It asserts the resumed run removes the file, deletes the blob row and removes the synthetic job.

## Finding 2: restore with a restored active trim job

**Fix.** `src/server/purge.rs::supersede_restored_active_job` resolves the one active job for the channel inside the retirement transaction, before the synthetic insert:

- a leftover `source='restore'` job from a stopped restore attempt is deleted (its items cascade) and restarted;
- a real `source='operator'` or `policy` job is marked `phase='failed'`, `outcome='failed'`, `error_class='restore_superseded'` and `completed_at=retired_at`. Its items may not cover the restored thread, so reusing or widening them would change the job the operator approved. Marking it failed frees `trim_jobs_one_active`, and the retirement record is applied by a fresh synthetic job.

`src/server/retention.rs::pending_trim_jobs` excludes a failed job with `error_class='restore_superseded'` from both the first (failed included) and second resume passes, and `trim_step` returns `Failed` for it without resuming. The class is content-free; no path, body or message content enters the job record.

**Tests.**

- `src/server/purge.rs::scan_tests::a_restore_supersedes_a_restored_active_trim_job_and_never_resumes_it` restores a channel whose backup holds a `retiring` operator job for the same thread, applies the retirement record and asserts the job is `failed` with `restore_superseded`, the thread and blob file are gone, the retirement row and revision are applied, and `trim_step` returns `Failed`.
- `src/server/retention.rs::tests::a_restore_superseded_job_is_not_resumed` asserts the worker's resume list excludes the superseded job with and without failed jobs included.

## Checked and fine

- S8-R7: the synthetic job still populates `trim_items` in `retiring` for the message/attachment triggers and moves to `reclaiming` before deleting blob rows. The non-item immutable test still passes.
- S5-R6: an observed unexpired lease never deletes a blob file; the `blobs` row stays so the F-030 sweep can reclaim it after the lease expires.
- Crash recovery: the trim plan commit, file removal, `trim_files_done` commit, restore Tx1/Tx2/Tx3, the synthetic job removal and the pending-log rename each leave a state that re-applies idempotently. Re-applying a retirement is `INSERT OR IGNORE` and `MAX` revision, never a rollback.
- Redaction: the new durable state carries blob IDs, counts and the `restore_superseded` state word only.
- Isolation: every query and file path is scoped by `channel_id`; no cross-channel row or file is touched.
- Portability: no platform-specific code was added; the cross-Clippy targets compile.

## Retests and evidence

Commands and results, run from `/data/projects/postquay`:

- Failing before the fix (proving the findings): `cargo test --locked --bin postquay a_crash_between_reclaim_and_file_removal_leaves_no_orphan_blob` failed with `the next run must re-select the blob: ScanFiles`; `a_crash_between_restore_reclaim_and_file_removal_resumes_and_removes_the_blob` and `a_restore_supersedes_a_restored_active_trim_job_and_never_resumes_it` failed with `Err(Internal)`.
- `cargo test --locked --bin postquay`: 962 passed, 0 failed.
- `cargo test --locked --test server_trim`: 5 passed.
- `cargo test --locked --test server_deletions`: 2 passed.
- `cargo test --locked --test restore_regression`: 1 passed.
- `cargo test --locked --test retirement_convergence`: 1 passed.
- `cargo test --locked --test sync`: 4 passed.
- `cargo test --locked --test backup`: 7 passed.
- `cargo test --locked --test journal_schema`: 2 passed.
- `cargo fmt --check`: clean.
- `cargo clippy --locked --all-targets -- -D warnings`: clean.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -q -- -D warnings`: exit 0.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -q -- -D warnings`: exit 0.
- `python3 scripts/verify.py`: exit 0; 1306 passing, 0 failed, 74 result lines; `git diff --check` and `git diff --cached --check` clean.
- `rustup target list --installed` lists `aarch64-apple-darwin`, `x86_64-pc-windows-gnu`, `x86_64-pc-windows-msvc` and `x86_64-unknown-linux-gnu`; both requested cross targets are installed and were checked.

## Platform limits

Linux native ran every test. Windows x64 and macOS ARM64 are strict cross-Clippy only; native convergence acceptance remains deferred to F-065. No live host, real identity provider, real keyring or real agent message was used; all data is synthetic and disposable.

Verdict: clean
