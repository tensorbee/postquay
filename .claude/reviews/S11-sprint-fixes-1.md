# S11 sprint review fix pass 1 (DeepSeek)

Branch: `sprint/s11` in `/data/projects/postquay`. Worktree contains the S11
review fixes only; nothing was committed. Inputs: `.claude/reviews/S11-sprint-pass-1.md`
and the rulings in `.claude/reviews/S11-sprint-pass-2.md` (S11-R12, S11-R13).

## Findings fixed

1. **Interrupted updates at or after `staged` recover (S11-R12).** The updater
   lock no longer deletes staging. `recover_pending_locked` resumes
   `staged`/`verified`/`snapshot_taken` from the staged manifest, signature and
   archive with no re-download, re-verifying signature, size and SHA-256 from
   disk. `replaced`/`service_started`/`health_checked` re-verify the staged
   bytes, apply a rotation that was not yet written, then finish the health
   check and commit or restore. Every failed recovery marks the journal
   `failed` and removes the referenced staging tree, so a later command never
   fails on a stale journal. `tests/exit_s11.rs` kills the updater after the
   `staged` write (recovered by the next `self update`) and after the `replaced`
   write (recovered by `service start`), asserting the committed release, the
   surviving queue row and the stopped channel. The old code failed these cases
   with `release_replay` or `write_failed`. A stale record read after recovery
   was also fixed by re-reading `install.json` before the replay/current checks.

2. **The applied rotation sequence is persisted (S11-R12).** `PendingUpdate`
   carries `trust_rotation_seq`, written after `apply_rotation` and again before
   commit, and `finish_replacement` writes it to `updates/state.json`.
   `apply_rotation` no longer rewrites `install.json`; the commit step updates
   the trust digest. `self update status [--json]` reports the persisted
   sequence. `tests/self_update.rs` runs a signed rotation through `self
   update`: the new key verifies the next release, the revoked key is refused,
   and the sequence appears in `updates/state.json` and `self update status`.
   The test also exposed that `--check` and the pre-check verified metadata
   before applying the rotation; `verify_metadata_bytes_with_rotation` now
   accepts a newly rotated key without staging or downloading the archive.

3. **An installer rerun merges trust (S11-R13).** `packaging/install.sh` keeps
   the existing keys, `rotation_seq` and `revoked` list, never un-revokes a key,
   refuses a revoked or conflicting supplied/embedded key with
   `release_unverified` (8), and adds a supplied key only on a first install or
   with `--replace-trust`, which prints the discarded key, rotation and
   revocation counts. It refuses a lower `release_seq` with
   `downgrade_refused` (2) unless `--allow-downgrade`, and an equal sequence
   with a different version with `release_replay` (6). `tests/installer.rs`
   covers merge, revoked-key refusal without rewriting the store, unknown-key
   `--replace-trust`, downgrade and replay; `tests/test_installer.py` checks the
   new flags and exit codes. The test failed before the merge/read fix (the
   merged store lost its keys because a JSON store without a trailing newline
   was not read by the shell loop).

4. **Uninstall stops the daemon and removes only an owned login unit.** Before
   deleting the executable, `postquay uninstall` stops a running daemon owned by
   this install and removes the systemd user unit or launchd plist only when it
   carries the Postquay marker and points at the install; both outcomes are
   reported as `stopped_service` and `login_unit_removed`. The shell fallback
   does the same. `tests/exit_s11.rs` starts a daemon and writes a unit under a
   disposable `HOME`, then proves uninstall stops it, removes the unit, removes
   only the managed install and keeps local data; `tests/installer.rs` covers
   the missing-binary fallback. The fallback test failed before the unit removal
   was wired in.

5. **Test hygiene.** S11 tests now use `TempHome`/`TempRoot` drop guards in
   `tests/exit_s11.rs`, `tests/self_update.rs`, `tests/installer.rs`,
   `tests/release.rs`, `tests/release_reproduction.rs`, `tests/doctor.rs`,
   `tests/tui.rs` and `tests/journal_schema.rs`; daemons and updater children
   already have `ServiceGuard`/explicit kill-and-wait. After the final runs, no
   `/tmp/pq-exit-s11-*`, `/tmp/pq-update-*` or `/tmp/postquay-journal-*` trees
   remain. Old trees from earlier runs were removed.

6. **Help overlay includes `JOIN`.** `src/ui.rs` lists `JOIN` among the
   confirmation phrases, and `tests/tui.rs` asserts it.

7. **macOS drill substitution recorded.** `docs/release/RELEASE_CANDIDATE.md`
   states that F-065's `macos-native` job runs `native_macos`, `release`,
   `installer`, `self_update` and `exit_s11` instead of the planned
   `tests/macos_drill.rs`, as `docs/native-macos.md` records.

## Additional check

`src/terminal.rs` now saves and restores `errno` around the signal handler with
a platform accessor and a unit test; the handler's `write` no longer changes the
interrupted code's last OS error.

## Verification (Linux x86-64, no network)

- `cargo test --locked --test self_update`: 9 passed.
- `cargo test --locked --test installer`: 19 passed.
- `python3 tests/test_installer.py`: 11 tests, OK (1 skipped: `shellcheck` is
  not installed here; `sh -n` and `dash -n` ran).
- `cargo test --locked --test exit_s11 -- --nocapture`: 1 passed, 99.16 s
  (under the 120 s budget, no skip path).
- `cargo test --locked --test release`: 14 passed.
- `cargo test --locked --test cli`: 35 passed.
- `cargo test --locked --test tui`: 19 passed.
- `cargo test --locked --test doctor`: 7 passed.
- `cargo test --locked --test journal_schema`: 5 passed.
- `cargo test --locked --test release_reproduction`: 1 passed.
- `cargo fmt --check`: clean.
- `cargo clippy --locked --all-targets -- -D warnings`: clean.
- `sh -n packaging/install.sh` and `dash -n packaging/install.sh`: clean.
- `cargo clippy --locked --target aarch64-apple-darwin --all-targets -- -D
  warnings`: clean.
- `cargo clippy --locked --target x86_64-pc-windows-gnu --all-targets -- -D
  warnings`: clean.
- `python3 scripts/verify.py`: exit 0; 1,651 tests passed, none failing.

## Platform limits

Linux x86-64 was built and tested natively here. macOS ARM64 and Windows x64
were strict cross-Clippy only; no native macOS or Windows run is claimed. The
`macos-native` CI result remains pending the operator (S11-O4), and Windows
native support stays deferred (S11-O1). No live release host, HTTPS URL, real
key, credential, Desktop or legacy share, network fetch or infrastructure
deploy was used; the installer mirror was `file://` with a disposable key
(S11-O3). No migration was added: local stays 19 and server stays 015. No
environment-gated hook was added to the production binary (R1).

## Changed files

`src/self_update.rs`, `src/release.rs`, `src/cli.rs`, `src/supervisor.rs`,
`src/terminal.rs`, `src/ui.rs`, `packaging/install.sh`, `tests/exit_s11.rs`,
`tests/self_update.rs`, `tests/installer.rs`, `tests/test_installer.py`,
`tests/release.rs`, `tests/release_reproduction.rs`, `tests/doctor.rs`,
`tests/journal_schema.rs`, `tests/tui.rs`, `docs/installation.md`,
`docs/guide/index.html`, `docs/release/RELEASE_CANDIDATE.md`, and the corrected
evidence sentences in `docs/sprints/as-built/S11/F-061.md` and `F-062.md`.
No ledger, plan or other as-built file was changed.

Verdict: clean
