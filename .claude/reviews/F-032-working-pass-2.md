# F-032 working review, pass 2 (integrator microscope)

Scope: the uncommitted F-032 diff (src/backup.rs, tests/backup.rs, src/cli.rs, src/server/fs.rs, docs) against `.claude/plans/F-032-design.md`, S5-O1, S5-O2, S5-R6 and S5-R7.

Confirmed good: online backup through `db::open_reader` with the rusqlite backup API and lease renewal between steps; no migration; manifest written last; restore verifies stored checksums, plaintext digests, logs, SQLite identity/integrity and every blob before the rename; non-empty target, newer schema/build, missing revocation log and encrypted-without-identity are refused; 0700/0600 modes; `age` only from PATH with no test hook in production; logs carry lease IDs only; doc wording corrected.

## Findings

1. **Medium: the sweep's lease decision is stale by the time it deletes blobs.** `src/server/mod.rs` reads `active_leases` before `try_sweep_uploads`, and `uploads::apply_sweep` deletes `plan.blob_candidates` using that earlier `block_blobs`. Sequence: sweep reads leases (none) → `backup create` acquires its lease and takes the online snapshot, which still shows the `complete` upload with its `blob_id` (the sweep plan has not committed) → the sweep plan commits and `apply_sweep` unlinks the blob → the backup's `copy_file` fails and the run exits `backup_source_corrupt` (non-retryable, telling the operator the live data is corrupt). The lease therefore does not guarantee what S5-R6 requires. Fix: in `apply_sweep`, re-read `active_leases(data_dir, now)` immediately before unlinking blob candidates and skip all blob deletion (count them as skipped, log lease IDs only) when any unexpired lease exists. This is safe: candidates are re-selected from the immutable `blobs` rows on every sweep, so a skipped file is reclaimed by a later sweep; and a backup snapshot taken before the plan commit is then guaranteed to find the file. Add a focused test that creates a lease between `sweep_plan(.., false)` and `apply_sweep(.., false, &[])` and asserts the blob file survives and a later sweep without a lease reclaims it.

2. **Low: a failed `backup create` leaves a partial set behind, and with `--encrypt-to` that can include plaintext.** Only the encryption phase removes the set on error. Any recorded failure before it (headroom refused after the snapshot, a blob copy failure, a log write) leaves `backup-…/` with `server.sqlite3` and copied blobs but no manifest; when encryption was requested these are plaintext. Fix: remove the whole set directory on every error returned by `create_set` (keep the "manifest last" crash behaviour for real crashes), and document in `deploy/README.md` and `docs/digitalocean.md` that `--output` must be a local owner-only directory on the server host (the set is copied off-host afterwards, so plaintext staging never touches the off-host destination), and that a directory without `manifest.json` is incomplete and may be deleted. Add a test that a forced blob-copy failure leaves no set directory.

3. **Nit:** `backup_source_corrupt` is also returned for an I/O failure reading a blob. After finding 1 this should only mean real loss; leave the code but make the description say "missing or failed a consistency check".

Process: DeepSeek did not write `docs/sprints/as-built/` this time. Good.

Verdict: changes requested
