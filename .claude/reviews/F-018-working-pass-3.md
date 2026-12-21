# F-018 working review, pass 3

Reviewed the working changes over 438f0e3 with the pass 2 findings applied: `src/server/fs.rs`, `src/server/mod.rs`, `tests/server.rs`, `README.md`, `docs/digitalocean.md` and `docs/system.md`. Read with pass 1, pass 2 and the approved plan. Finding 3 is a note for F-023 and needs no F-018 code change.

## Findings resolved

1. **High: no single-writer lock on the data directory.** Resolved. `fs::DataDirLock` creates or opens `server.lock` in the data directory, refuses a symlink or non-regular lock file, restricts it to 0600 on Unix, and takes an exclusive non-blocking OS lock (`flock` with `LOCK_EX | LOCK_NB` on Unix, `LockFileEx` with `LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY` on Windows). `serve_result` acquires it after the data-directory check and before binding, opening or migrating the database, and holds it in scope across `runtime.block_on` for the process lifetime. Contention maps to the new `data_dir_locked` startup error (exit 1, no readiness line, database not opened); other lock failures remain `insecure_data_dir`. The lock file is never deleted, so a stale file does not block a later start, and the kernel releases the lock on normal exit and SIGKILL. Tests: `fs::tests::acquires_and_releases_the_data_directory_lock`, `refuses_a_second_lock_on_the_same_directory` and `the_lock_file_is_owner_only`; `serve_refuses_a_second_writer_for_the_same_data_directory` starts a real server, confirms the second real binary exits 1 with `data_dir_locked` without a readiness line, that the database stays in WAL mode, that `server.lock` exists and that the first server stays ready; `serve_releases_the_data_directory_lock_after_sigkill` confirms the lock file survives SIGKILL and a restart succeeds.
2. **Medium: an existing data directory with group or other permissions is accepted.** Resolved. On Unix `prepare_data_dir` now re-reads the mode after creating a new directory and refuses `mode & 0o077 != 0` or `mode & 0o700 != 0o700` with `insecure_data_dir`. An existing directory is never chmodded; a wider mode fails closed. Tests: `refuses_an_existing_directory_with_group_or_other_bits` covers 0750 and 0755 and asserts the mode is unchanged; `serve_refuses_an_insecure_data_directory` adds a real-binary 0755 directory and asserts the same. Test helpers create owner-only temp directories because `tempfile` otherwise uses the process umask.
3. **Note: events carry no channel generation.** No change in F-018, as directed. F-023 must add an events generation column or an equivalent publish-time fencing check in its migration.

## Scope and microscope

Traced the startup order (configuration, data-directory validation, lock, database path, bind, migrate, writer, readiness), the lock lifetime and every failure path. Checked concurrent acquisition, a stale lock file after SIGKILL, symlinked or non-regular lock files, owner-only lock mode, Windows `LockFileEx` contention mapping, and the refusal paths that must not open or modify the database. Examined the new permission refusal for silent chmod, symlink following and owner-bit handling. No remaining actionable issue in the F-018 scope. Residual limit: the lock is an OS advisory lock on a local filesystem; the documented deployment keeps the database on local disk.

## Retests

- `cargo fmt --check` — exit 0.
- `cargo clippy --locked --all-targets -- -D warnings` — exit 0.
- `cargo test --locked` — 229 passed, 0 failed (151 unit, 10 cli, 10 lifecycle, 12 server, 26 service, 13 session, 7 tui).
- `.venv/bin/python scripts/verify.py` — exit 0.
- `LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -- -D warnings` — exit 0.
- `LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target aarch64-apple-darwin -- -D warnings` — exit 0. The Windows check caught an unused `existed` binding on non-Unix targets, now gated with `cfg(unix)`. These are static type checks only; native macOS and Windows server acceptance remains F-065.

## Evidence

Linux native tests cover the second-writer refusal, database untouched, first server still ready, SIGKILL lock release and restart, and the 0755 data-directory refusal. All data is synthetic and disposable. No live channel, deployment, backup or data route was exercised.

Verdict: clean
