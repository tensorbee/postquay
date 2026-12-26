# F-062 working review, pass 1

- Story: F-062, verified client self-update and rollback.
- Sprint: S11, branch `sprint/s11`.
- Owner: `deepseek`.
- Reviewed: working-tree diff for F-062 (no commit made). New files are `tests/self_update.rs` and `tests/exit_s11.rs`; modified files are `src/self_update.rs`, `src/release.rs`, `src/cli.rs`, `src/domain.rs`, `src/service.rs`, `src/tui.rs`, `src/ui.rs`, `packaging/install.sh`, `Cargo.toml`, `Cargo.lock`, `.github/workflows/preview.yml`, `README.md`, `docs/installation.md`, `docs/experience.md`, `docs/agents.md`, `docs/hld/16-development-backlog.md`, `tests/cli.rs`, `tests/tui.rs` and `tests/journal_schema.rs`. The pre-existing `docs/sprints/BACKLOG.md` and `docs/sprints/CURRENT_SPRINT.md` edits were not touched.
- Scope: `self update --check`, `self update`, version pinning and downgrade consent, `self rollback`, the update lock, staging, free space, restart journal, snapshot, atomic replacement, health check, restart semantics, stopped-channel and queue preservation, fingerprint refusal, package-managed refusal, TUI Settings → Updates, exit mapping, tests, CI and documentation. No server upgrade, no local migration 20, no Windows native path, no periodic check and no real host, URL or key is in scope (S11-O1, S11-O3, S11-R2, R1).

## Acceptance trace

| Requirement | Evidence |
|---|---|
| `self update --check` verifies metadata and writes nothing | `src/self_update.rs::update_check` calls `release::verify_metadata_bytes`; `tests/self_update.rs::check_verifies_metadata_without_writing` proves no `updates/` directory and byte-identical `install.json`. |
| `self update` installs a signed release and is a no-op when current | `update`; `tests/self_update.rs::update_is_a_no_op_when_current...` asserts byte-identical `install.json` and `state.json`; `tests/exit_s11.rs` updates `0.1.0` to `0.1.1`. |
| Version pin and explicit downgrade consent | `UpdateOptions.version`/`allow_downgrade`; `tests/self_update.rs::a_pinned_older_release_needs_allow_downgrade` covers `downgrade_refused` (2), the successful `--allow-downgrade`, and the unchanged `last_release_seq`. |
| Signed metadata, expiry, replay and compatibility | `release::verify_metadata_bytes` reuses F-057's trust, rotation, expiry, target, schema and protocol checks; `tests/self_update.rs::a_tampered_archive_expired_metadata_and_replay_are_refused` covers `release_unverified` (8), `release_expired` (8) and `release_replay` (6) with `current` unchanged. |
| Package-managed installs refuse and keep the binary | `package_managed`; `tests/self_update.rs::a_package_managed_install_refuses_and_never_replaces_the_binary` asserts the refusal (2), unchanged SHA-256 and unchanged `current`. |
| One updater lock; second updater writes nothing | `acquire_update_lock`/`File::try_lock`; `tests/self_update.rs::a_second_updater_is_refused_while_the_lock_is_held` holds the lock and gets `update_in_progress` (6); unit test proves the lock releases on drop. |
| Staging on the destination filesystem and free-space headroom | `updates/staging-<uuid>/` under the install root; `required_space`/`free_space_allows`; unit test covers archive + extracted + snapshot + 64 MiB and saturation; `insufficient_storage` maps to exit 4. |
| Snapshot before migration and no migration 20 | `ensure_snapshot` calls F-057's snapshot only when the manifest needs a newer schema; update state is files; `tests/journal_schema.rs::the_update_state_adds_no_journal_table_or_migration` proves journal 19 and no update/release/rollback table. |
| Restart journal, atomic replacement and recovery | `pending.json` phases with fsynced temp-file-plus-rename; `recover_pending_locked`; `tests/exit_s11.rs` kills the updater at a restart-journal phase and the next command recovers to `0.1.2` and reports the recovered phase. |
| Health check before releasing the queue | `--version`, protocol major, schema and `doctor --json` with no `fail`; `finish_replacement` pauses/stops, replaces, starts, waits for `running`, runs doctor and resumes only a previously running service; failure writes `update_health_failed` (8), restores the previous binary and snapshot, and writes `updates/health.json`. |
| Restart only previously running services; stopped channels stay stopped | `prior_service_state` and `prior_channel_states`; `tests/exit_s11.rs` keeps one running and one stopped channel across update, recovery and rollback, and asserts the stopped channel's desired and observed state stay `stopped`. |
| Queue, cursors, leases and receipts preserved | The update writes no journal row; `tests/exit_s11.rs` seeds a queued outbox row and asserts it survives update, recovery, rollback and uninstall. |
| Rollback preview and write-loss refusal | `rollback_preview` and `journal_fingerprint`; `tests/self_update.rs::update_is_a_no_op...` inserts a newer row and gets `rollback_would_lose_writes` (6) with `current` unchanged; unit test proves the fingerprint changes on an in-place insert and never contains content. |
| Rollback never lowers `last_release_seq` | `rollback` keeps the recorded floor; `tests/exit_s11.rs` rolls back to `0.1.1` and asserts `last_release_seq` stays 3; `tests/self_update.rs` asserts the downgrade keeps 2. |
| Rollback unavailable without a previous release | `tests/self_update.rs::a_missing_previous_release_is_rollback_unavailable` gets `rollback_unavailable` (3). |
| TUI Settings → Updates with typed phrases and no background check | `LiveView::Updates`, `CoordFormKind::UpdateConfirm`/`RollbackConfirm`; `tests/tui.rs::settings_updates_opens_with_comma...` proves `,`, the unmanaged refusal before any host contact, no confirmation on failure, `Esc` and the help entries; `src/tui.rs` unit tests prove the exact `UPDATE`/`ROLLBACK` phrases, the fresh-check requirement and the newer-writes block. |
| CLI spellings, confirmations and exits | `tests/cli.rs::self_update_and_rollback_route_spellings...` covers `--check`, `--version`, `--allow-downgrade`, `--yes`, duplicates, unknown flags, unmanaged refusal and exit mapping; `--check` refuses `--yes`/`--allow-downgrade`. |
| CI and platform honesty | `.github/workflows/preview.yml` `macos-native` runs `cargo test --locked --test self_update` and `--test exit_s11`; Windows replacement returns `unsupported_platform`; strict cross-Clippy is clean for `x86_64-pc-windows-gnu` and `aarch64-apple-darwin`. |
| Exit drill under 120 s and no skip path | `tests/exit_s11.rs` is `#![cfg(unix)]`, has no skip path, installs through `packaging/install.sh`, uses a `file://` mirror and disposable `ssh-keygen` key, and completed in 79 s here. |

## Findings resolved during the pass

1. **High, `src/self_update.rs::recover_pending_before_start`: a daemon started by an active updater failed its own health check.** The updater holds `updates/update.lock` while it starts the new daemon; the daemon's startup recovery tried to take the same lock, got `update_in_progress`, and returned `update_health_failed` (`service_handshake`). Reproducer: update a running installation. Fixed by treating `update_in_progress` during startup recovery as "the active updater owns the journal", returning `Ok(None)` so the daemon starts and the updater performs the health check; the exit drill covers the running-daemon update.
2. **Medium, `tests/exit_s11.rs` replay ordering: a tampered-archive check was preempted by replay protection.** The first tampered fixture reused the already-recorded sequence, so the updater refused `release_replay` before hashing the archive. Fixed by building the tampered and expired fixtures with newer sequences, so the archive and expiry checks are exercised; the drill asserts `release_unverified` and `release_expired` and unchanged `current`.
3. **Medium, `src/ui.rs` action bar overflow after adding `, Settings`.** At 100 columns the Channels navigation line wrapped and `Q Detach` moved off the expected bar; the existing wide/combining-character test failed. Fixed by shortening the 100-, 86- and compact-width navigation strings so `Q Detach` stays on the bar at 64, 80 and 100 columns; `tests/tui.rs::unicode_and_ascii_widths...` passes.
4. **Low, strict Clippy findings in the new code.** Removed needless `u64::from`/`u64::try_from` conversions, four needless `return`s in recovery arms, a `let _ =` on a unit-returning stop, and a `Default::default()` field reassignment in a unit test. `cargo clippy --locked --all-targets -- -D warnings` is clean.

## Retests and evidence

- `cargo fmt --check`: pass.
- `cargo clippy --locked --all-targets -- -D warnings`: pass.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -q -- -D warnings`: pass.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -q -- -D warnings`: pass.
- `cargo test --locked --test self_update`: 8 passed.
- `cargo test --locked --test exit_s11`: 1 passed in 79 s (under the 120 s budget).
- `cargo test --locked --test tui`: 19 passed.
- `cargo test --locked --test cli`, `--test journal_schema`, `--test release`: pass (including the new route, no-update-table and metadata-only tests).
- Unit tests in `src/self_update.rs`: 6 passed; `src/release.rs` metadata-only test: 1 passed; `src/tui.rs` Settings → Updates tests: 3 passed.
- `python3 scripts/verify.py`: pass on the final run (full `cargo test --locked`, fmt, Clippy, build and diff checks).
- No real network, release host, URL, key, credential, Desktop/comms share, service against this repository, server upgrade or migration was used. No commit was made.

## Residual notes

- Native macOS execution of `self_update` and `exit_s11` is added to the `macos-native` CI job but remains pending until the operator runs it (S11-O4); this machine only cross-compiles and runs strict Clippy for macOS.
- Windows replacement returns `unsupported_platform`; native Windows acceptance is deferred by S11-O1.
- No opt-in periodic check or quiet notification is built in S11; updates remain operator-initiated, so docs/installation.md:35's periodic-check gap remains deferred.
- The `update_health_failed` path restores the previous binary and snapshot, but the drill does not force a real failed migration because F-062 adds no migration; the snapshot and restore paths are exercised by the recovery and rollback steps, and a future migration can use the same health gate.
- The embedded installer key block remains an operator-key-ceremony placeholder (S11-O3); the tests use `--trust-key` and a disposable key.

Verdict: clean
