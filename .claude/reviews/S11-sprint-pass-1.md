# S11 sprint review, pass 1 (DeepSeek)

Branch: `sprint/s11` at `6376c7e`, diff `s10..HEAD`: 76 files, +23,181/−221. Working tree clean before and after this review. Review-only: no source, docs, ledger, plan or as-built edits; no git write commands; no sub-agents; no real credentials, keyring, identity provider, channel, message, `~/Desktop`, legacy share, release host, coding host or model credits. Test keys and mirrors were created only under `/tmp/opencode`; no background job outlived the run; `postquay skills` was never run against this repository.

## Scope

| Story | State | As-built evidence |
|---|---|---|
| F-065 Native macOS and Windows acceptance | done | `docs/sprints/as-built/S11/F-065.md`; macOS launchd/session paths; macOS CI job pending (S11-O4); Windows deferred (S11-O1) |
| F-057 Cross-platform packaging and upgrades | done | `docs/sprints/as-built/S11/F-057.md`; `scripts/release.py`, `src/release.rs`, `tests/release.rs`, `tests/release_reproduction.rs` |
| F-058 Terminal accessibility and fault handling | done | `docs/sprints/as-built/S11/F-058.md`; `src/terminal.rs`, `tests/tui.rs` |
| F-059 Operational drills and diagnostic redaction | done | `docs/sprints/as-built/S11/F-059.md`; `src/doctor.rs`, `tests/doctor.rs`, `tests/operational_drills.rs` |
| F-061 One-command installation from a stable URL | done | `docs/sprints/as-built/S11/F-061.md`; `packaging/install.sh`, `tests/installer.rs`, `tests/test_installer.py` |
| F-062 Verified client self-update and rollback | done | `docs/sprints/as-built/S11/F-062.md`; `src/self_update.rs`, `tests/self_update.rs`, `tests/exit_s11.rs` |
| F-060 Release candidate and operator guide | done | `docs/sprints/as-built/S11/F-060.md`; `docs/release/RELEASE_CANDIDATE.md`, `docs/release/RELEASE_DECISION.md`, `docs/guide/index.html`, `tests/guide.rs` |

`sprint_workflow.py status` reports 7 stories, 65 total, 0 pending, 0 in-progress, 65 done; all seven S11 rows are `done` in `docs/sprints/CURRENT_SPRINT.md` and the backlog. The as-built files exist for every story. The release decision is `conditional`, `shipping:false`, no tag, publish or deploy (`docs/release/RELEASE_DECISION.md:3-10`).

## Compatibility

- Server migrations `001`-`015` are unchanged; no `016`. The highest file is `src/server/schema/015_retention_policy.sql`, and `git diff --name-only s10..HEAD -- src/server/schema src/schema_0*.sql` is empty.
- Local journal schema is `schema_019.sql`, `SCHEMA_VERSION = 19` (`src/journal.rs:37`); no `020` and no shipped migration edited. `tests/journal_schema.rs` is the only schema-related file in the diff.
- IPC envelope `version` stays `1` (`src/domain.rs:14`); there is no diff under `src/ipc/` or `src/contract.rs`.
- CLI exit codes match `docs/installation.md`: `release_unverified`/`release_expired` 8, `release_replay`/`install_conflict`/`uninstall_conflict`/`update_in_progress`/`rollback_would_lose_writes` 6, `release_incompatible`/`downgrade_refused`/`schema_newer`/`package_managed`/`write_failed` 2, `version_unavailable`/`rollback_unavailable` 3, `rollback_failed`/`update_health_failed` 8 (`src/domain.rs:1401-1412`).
- S10-era journal and backup open/restore remain compatible: `cargo test --locked --test journal_schema` 5 passed, `cargo test --locked --test backup` 7 passed.
- The `install.json` written by `packaging/install.sh` is read by `self update`, `self rollback`, `doctor` and `uninstall`: `tests/installer.rs` and `tests/exit_s11.rs` exercise the real installer record through update and uninstall.

## Exit demonstration

Linux x86-64, synthetic data, `file://` mirrors, disposable Ed25519 keys:

- `cargo test --locked --test exit_s11 -- --nocapture`: 1 passed, 0 failed, 82.77 s, not skipped. It installs through `packaging/install.sh`, verifies `--version` and `doctor`, preserves a running and a stopped channel plus a queued row across an update, kills an updater, recovers it, rolls back to `0.1.1` without lowering `last_release_seq`, refuses a tampered archive and expired metadata, reruns the installer and uninstalls while keeping local data.
- `cargo test --locked --test installer`: 15 passed, 0.97 s.
- `cargo test --locked --test self_update`: 8 passed, 62.16 s.
- `cargo test --locked --test release`: 14 passed, 56.36 s.
- `cargo test --locked --test release_reproduction`: 1 passed, 0.70 s.
- `cargo test --locked --test doctor`: 7 passed, 0.70 s.
- `cargo test --locked --test guide`: 2 passed, 0.01 s.
- `cargo test --locked --test operational_drills`: 1 passed, 90.44 s, not skipped. Control latency: 3 ms (`service_status`), 54 ms (`channel_list`), 121 ms (`tui_snapshot`), all within the 250 ms target. Backup recovery: 29,146-29,344 ms against 60,000 ms. 25 channels across 2 profiles; `within_target` true.
- `python3 -m unittest tests.test_release tests.test_installer`: 19 tests, OK; 1 skipped because `shellcheck` is not installed.

macOS: `.github/workflows/preview.yml:22-39` defines `macos-native` on `macos-13` and `macos-14` running the full suite, `native_macos`, `release`, `sh -n`, the Python installer tests, `installer`, `self_update`, `exit_s11` and strict Clippy. It has not run here; native macOS acceptance remains **pending** (S11-O4). Windows is deferred by S11-O1 and is not a supported target.

## Verify

- `cargo fmt --check`: rc 0.
- `cargo clippy --locked --all-targets -- -D warnings`: rc 0.
- `sh -n packaging/install.sh`: rc 0; `dash -n packaging/install.sh`: rc 0.
- Strict cross-Clippy for `x86_64-pc-windows-gnu` and `aarch64-apple-darwin`: rc 0.
- `python3 scripts/verify.py`: rc 0 in 11m23s.
- Full `cargo test --locked`: 103 `test result: ok` suites, 1,644 passed, 0 failed (log at `/tmp/opencode/full-tests.log`).

## Findings

### High

1. **Interrupted-update recovery is broken for every phase at or after `staged`, so a crash can leave the install unable to start or update.** `src/self_update.rs:1518-1519` acquires the update lock and then recovers; `acquire_update_lock` unconditionally deletes every `updates/staging-*` directory at `src/self_update.rs:2357-2366`. The resume branches for `staged`/`verified`/`snapshot_taken` (`src/self_update.rs:1647-1697`) and `replaced`/`service_started`/`health_checked` (`src/self_update.rs:1699-1727`) then read `manifest.json` and `manifest.json.sig` from that deleted directory. The result is `write_failed` (exit 2), the pending journal stays non-terminal, and `service start`, `self update` and `self rollback` fail on every later attempt until an operator removes `updates/pending.json` by hand. For phase `replaced` the new binary is already active but is never health-checked, committed or rolled back.

   Failure scenario: SIGKILL, power loss or a full disk after `pending.json` reaches `staged` (written at `src/self_update.rs:1811`) or `replaced` (written at `src/self_update.rs:1857`). The next `service start` calls `recover_pending_before_start` (`src/service.rs:254`), the lock cleanup removes the staging directory, and recovery fails with `write_failed`.

   Reproduced in a disposable managed install under `/tmp/opencode` with a signed `0.1.1` release and a synthetic pending journal (`/tmp/opencode/s11repro.py`):
   - phase `replaced`, staging `staging-repro`: `postquay service start` -> `{"code":"write_failed"}` exit 2; `postquay self update --yes --json` -> `write_failed` exit 2; `pending.json` still `replaced`.
   - phase `staged`, staging `staging-repro`: both commands -> `write_failed` exit 2; `pending.json` still `staged`.
   - phase `staged`, staging renamed to a non-`staging-` name so the lock cleanup leaves it intact: `self update` -> `download_failed` exit 4 and `pending.json` advances to `verified`, because `run_update` is passed `remote_dir = updates/<staging>` (`src/self_update.rs:1672-1676`) and re-fetches the archive from `base/updates/<staging>/...` (`src/self_update.rs:1782-1789`) instead of using the staged manifest and archive.

   The exit drill does not catch this: `tests/exit_s11.rs:423-447` kills the updater as soon as `pending.json` appears. That is the first write, phase `requested` (`src/self_update.rs:1579`), before staging (`1754`) and before the `staged` write (`1811`); recovery then discards the journal at `src/self_update.rs:1640-1646` and re-runs the update. The test never resumes `staged` or `replaced`, so it passes while those branches fail. This contradicts `docs/installation.md:62` ("`staged`/`verified`/`snapshot_taken` resume, `replaced`/`service_started`/`health_checked` finish and commit or roll back"), `.claude/plans/F-062-design.md:27` and `:41` ("a killed updater after `pending.json` reaches `staged` followed by a resume that commits or rolls back cleanly"), and the F-062 as-built claim that "an interrupted update is recovered on the next command".

   Required fix: do not delete a staging directory referenced by a non-terminal pending journal (run cleanup after recovery, and remove only unreferenced directories); on resume, read the manifest and archive from the staging directory or pass the release directory rather than `updates/<staging>`; add exit tests that kill the updater after the `staged` and `replaced` writes and prove resume/commit or rollback.

### Medium

2. **`self update` applies a signed rotation but persists the old rotation sequence, and the rotation path through the updater is untested.** `run_update` ignores the `u64` returned by `apply_rotation` (`src/self_update.rs:1859`), and `finish_replacement` writes `trust_rotation_seq: state.trust_rotation_seq` from the pre-update state (`src/self_update.rs:1972`). The comment at `src/self_update.rs:3054` says the applied sequence is recorded in update state. Failure scenario: a release carrying `rotation.json` advances `trust/keys.json` to `rotation_seq: N` while `updates/state.json` keeps the old value, so `self update status` reports a stale sequence. No test builds a rotation through `self update`; `tests/release.rs` covers the verifier only. `apply_rotation` also rewrites `install.json` with the old release fields and `add_binary:false` (`src/self_update.rs:3085-3093`); a crash between rotation and `finish_replacement` leaves the record's release fields stale and the trust digest new, and finding 1 prevents recovery from repairing it.

3. **A version-changing installer rerun silently resets the pinned trust store's rotation sequence and revoked list.** `packaging/install.sh:421-447` writes `trust/keys.json` with `rotation_seq:0` and `revoked:[]` from `--trust-key` or the embedded block, without merging the existing store. Verified: an existing store with `rotation_seq:7` and `revoked:["repro-key"]` became `rotation_seq:0`, `revoked:[]`, one key after rerunning `install.sh --version 0.1.1` over a `0.1.0` install. A revoked key becomes trusted again, and any rotation applied by `self update` is discarded. The installer also has no `release_seq` comparison against the existing install (`packaging/install.sh:300-307` only parses and requires the field), so a pinned older release is accepted by design; the Rust updater refuses replay and downgrade at `src/self_update.rs:1525-1531`. If the bootstrap reset is intended, `docs/installation.md:28` should say that a rerun discards rotations and revocations and should require explicit operator consent; otherwise merge the existing `rotation_seq`, keys and `revoked` list.

### Low

4. **Uninstall leaves a running daemon and login integration behind.** `packaging/install.sh:716-828` (`fallback_uninstall`/`do_uninstall`) and the Rust `uninstall` path remove only recorded owned files, the links, empty directories, `install.json` and the marked PATH block; they never stop the daemon or remove the systemd/launchd login unit. After uninstall the daemon can keep running from a deleted binary, and a login unit can point at a missing path. The guide lists `postquay service uninstall-at-login` separately (`docs/guide/index.html:352,368`) and `docs/installation.md:28,36` says the installer never touches the service, so this is documented separate consent; a warning in the uninstall output would reduce the trap.

5. **Test hygiene: disposable homes, mirrors and private keys are left under `/tmp`.** After the runs, 15 `/tmp/pq-exit-s11-*` homes (0600 disposable private keys and `file://` mirrors under a 0775 directory), `/tmp/pq-update-*` and 52 `/tmp/postquay-journal-*` remain. No `postquay` daemon remained. The keys are disposable test keys, not real credentials, but the tests should remove their temporary trees on success and failure.

6. **The help overlay omits `JOIN` from the confirmation phrases.** `src/ui.rs:374` lists `TRANSFER LEAVE DETACH DISABLE UPDATE ROLLBACK ARCHIVE RESTORE PURGE TRIM`, while the guide says a Join preview requires typing `JOIN` (`docs/guide/index.html:497`) and the TUI uses `JOIN` (`src/tui.rs:2070,5105`). An operator in the Join form sees an incomplete phrase list and can fail the typed confirmation.

7. **F-065 plan and implementation drift on `tests/macos_drill.rs`.** `.claude/plans/F-065-design.md:7,23,25,58` requires a new `tests/macos_drill.rs` and a CI step for it; the file does not exist, and `.github/workflows/preview.yml:31-39` runs `native_macos`, `release`, `installer`, `self_update` and `exit_s11` instead. `docs/native-macos.md` records the substitution, so the acceptance evidence is covered by the other suites, but the plan and docs disagree.

## Residual gaps

- **S11-O3:** production key ceremony, Apple signing and notarisation, stable HTTPS URL and DNS ownership are operator steps; the embedded key block is a marked placeholder, so an unconfigured install fails closed.
- **S11-O4:** the `macos-native` CI job has not run; native macOS evidence (install, update, rollback, launchd, session handle, terminal) is pending. Cross-compilation is supplementary only.
- **S11-O1:** Windows native acceptance and installers are deferred; Windows, MSYS, MINGW and Cygwin are refused.
- **S10-O1:** the real legacy share layout remains an unverified assumption.
- **S5-O1:** the live DigitalOcean pilot (TLS, private listeners, restart, WebSocket reconnect, replacement-host restore, full-disk guard) is unverified.
- **S9-O1:** the live coding hosts (Codex, Claude Code, Antigravity, OpenCode, OMP) were not launched; no model credits were spent.
- Desktop OS notifications are not exercised in this environment.
- `shellcheck` is not installed here, so one Python installer test is skipped; `age` and `Caddy` are not installed, so their live paths remain untested. No live host, network fetch, real key, credential or release publish was used.

Verdict: changes requested
