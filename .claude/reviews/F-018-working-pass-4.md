# F-018 working review, pass 4 (coordinator)

I re-reviewed DeepSeek's pass 3 fixes over 438f0e3 against pass 2, the approved plan and rulings R1 to R4. Pass 3 changed `src/server/fs.rs`, `src/server/mod.rs`, `tests/server.rs`, `README.md`, `docs/digitalocean.md` and `docs/system.md`.

## Findings

1. **High, the single-writer lock: resolved.** `DataDirLock::acquire` refuses a symlinked or non-regular `server.lock`. It opens the file with `O_NOFOLLOW` on Unix, sets its mode to 0600 and takes `flock(LOCK_EX | LOCK_NB)`; on Windows it takes `LockFileEx` with exclusive and fail-immediately flags. The lock is acquired after the data directory is validated and before bind or migration, and it is held across `runtime.block_on`. Lock contention maps to `data_dir_locked`, and nothing deletes the lock file. Targets that are neither Unix nor Windows fall back to no lock; no target that Postquay ships to is affected.
2. **Medium, a permissive data directory: resolved.** An existing Unix directory with group or other bits is refused with `insecure_data_dir`, and its mode is left unchanged.
3. **Note: no change.** F-023 still owns event generation fencing.

## Coordinator retests (Linux)

- `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`: pass.
- `cargo test --locked`: 229 passed (151 unit, 10 cli, 10 lifecycle, 12 server, 26 service, 13 session, 7 tui).
- `.venv/bin/python scripts/verify.py`: exit 0.
- Manual smoke test of the real binary on a disposable 0700 data directory:
  - The first server became ready.
  - A second `serve` exited 1 with `data_dir_locked` and printed no readiness line, and the first server stayed alive.
  - After SIGKILL of the first server, a restart became ready and exited 0 on SIGTERM.
  - Changing the directory to 0755 gave exit 1, and its mode stayed 755.
  - `server.lock` and `server.sqlite3` were 0600.

No real credentials, agent messages or hosts were used.

Verdict: clean
