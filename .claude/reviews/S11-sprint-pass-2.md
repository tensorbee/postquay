# S11 sprint review, pass 2 (Claude)

Branch: sprint/s11 at 6376c7e, diff s10..HEAD. Read .claude/reviews/S11-sprint-pass-1.md (DeepSeek, changes requested) and re-checked its findings in the code.

## Confirmed findings and rulings

1. **High, confirmed: interrupted updates at or after `staged` cannot recover.** `acquire_update_lock` (src/self_update.rs:2357-2366) deletes every `updates/staging-*` directory before `recover_pending_locked` runs (src/self_update.rs:1518-1519), so the resume branches for `staged`, `verified`, `snapshot_taken`, `replaced`, `service_started` and `health_checked` read a deleted manifest and fail `write_failed`; the resume path also passes `remote_dir = updates/<staging>` (src/self_update.rs:1672-1676) and re-fetches from the mirror instead of using the staged files. **Ruling S11-R12:** the lock never deletes a staging directory named by a non-terminal `pending.json`; stale-staging cleanup runs only after recovery has finished and removes only unreferenced directories. Resume uses the staged, already-verified manifest, signature and archive, re-verifies them from disk (signature, size, SHA-256) and never re-downloads. `replaced` and later phases finish the health check and either commit or restore the previous release; earlier phases either resume from the staged files or discard cleanly. Every recovery path ends terminal, so a later `service start`, `self update` or `self rollback` never fails because of a stale journal. **Tests:** in tests/exit_s11.rs (or tests/self_update.rs if the exit test would exceed 120 s) kill the updater after the `staged` write and after the `replaced` write, prove `service start` and the next command recover to a committed or rolled-back state with the queue and channel states intact, and prove a later `self update` succeeds.

2. **Medium, confirmed: the applied rotation sequence is not persisted.** Persist the `rotation_seq` returned by `apply_rotation` in `updates/state.json` through `finish_replacement`; make the install-record rewrite in `apply_rotation` keep the release fields consistent, or move it into the same commit step so a crash cannot leave a stale record (covered by the finding 1 recovery). Test a release carrying a signed `rotation.json` through `self update`: the new key verifies the next release, the revoked key is refused, and `self update status` shows the new sequence.

3. **Medium, confirmed: an installer rerun resets trust.** **Ruling S11-R13:** `packaging/install.sh` merges an existing `trust/keys.json`: keep its keys, `rotation_seq` and `revoked` list, never un-revoke a key, refuse with `release_unverified` if the supplied or embedded key is revoked in the existing store, and add a supplied key only on a first install or with an explicit `--replace-trust` flag that prints what is discarded. The installer also refuses a release whose `release_seq` is lower than the installed record's unless `--allow-downgrade` is given, matching the Rust updater. Test both, and update docs/installation.md and the guide.

4. **Low, ruled: uninstall must not leave a running daemon from a deleted binary.** `postquay uninstall` and the installer's fallback stop a running service owned by this install first, and remove the managed login unit or plist (only if it carries the Postquay marker and points at this install), reporting both; user data stays unless purge is confirmed. Test it on Linux (the systemd user unit is written under a temporary home in tests; no real login session is changed).

5. **Low, fix: test hygiene.** Every S11 test removes its temporary homes, mirrors and keys on success and failure (TempDir or a drop guard). After the full suite, no `/tmp/pq-exit-s11-*`, `/tmp/pq-update-*` or new `/tmp/postquay-journal-*` trees remain from these tests.

6. **Low, fix:** add `JOIN` to the help overlay's confirmation phrases (src/ui.rs:374) and check the guide's phrase list against the TUI.

7. **Low, accepted as recorded:** `tests/macos_drill.rs` was replaced by running `native_macos`, `release`, `installer`, `self_update` and `exit_s11` in the macos-native CI job, as docs/native-macos.md records. No code change; state the substitution in docs/release/RELEASE_CANDIDATE.md as well.

## Additional check

F-058's signal handler calls `libc::write` without saving and restoring `errno`; save `errno` on entry and restore it before returning (src/terminal.rs, `handler`). Low.

Verified myself at 6376c7e: verify 1644/0; macOS ARM64 and Windows x64 strict Clippy clean; no migration added.

Verdict: changes requested
