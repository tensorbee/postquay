# Handover to Codex: audit after cycle 58

Written 2026-12-30 by Claude Code (Claude Opus 5.6). Read [AGENTS.md](../../AGENTS.md) and [CLAUDE.md](../../CLAUDE.md) first.

Codex completed the Section 3 corrections and verification for `PQ-112`. See [current progress](progress.md) for the review status and results. The sections below record the original handover.

## 1. State in short

- Repository `/data/projects/postquay`, branch `audit`, `HEAD` `78d6323` (`PQ-111`), 19 commits ahead of `origin/audit`. Nothing was pushed.
- The seven defects still open after cycle 58 have fixes and tests in the working tree. **They are not committed, and the full Rust suite fails.** Do not commit before section 3 is done.
- The intended commit is `PQ-112 fix what the reviews of cycle 58 found`.
- Clean review rounds in a row: 0 of 2. The product is not ready for production.

The owner's last instruction on the work was to "bring it to the production ready point": fix the seven, commit locally, and go on.

## 2. What is in the working tree

Untracked: `src/schema_022.sql` and this file. Everything else is a change to a tracked file.

| Defect | Change | New tests |
|---|---|---|
| LC58D-001 | `hold_refused` (`src/service.rs`) returns the local channel ID, so the right epoch is raised | `an_archive_seen_by_a_queue_pass_ends_the_epoch_of_the_local_channel` |
| LC58-001 | `PendingRevokedHold.superseded` and `SyncRuntime::queue_hold` (`src/sync.rs`); a retry for a replaced sign-in only sets the message aside | `a_retried_hold_of_a_replaced_sign_in_leaves_the_channel_alone`, `a_hold_of_the_current_sign_in_replaces_one_of_an_older` |
| LC58-002 | A late answer to `AccountLeave` or `TransitionApply` from a replaced sign-in changes nothing here and calls `require_purge_check` | `a_late_answer_to_a_leave_does_not_end_a_new_membership` |
| LC58B-001 | A detached channel keeps `last_error = 'channel_not_open'`; `reattach` turns it back into `archived` (`src/bindings.rs`, `src/messages.rs`) | `an_archived_channel_is_still_archived_after_a_reattach`, `a_detached_channel_remembers_the_last_lifecycle_change` |
| LC58C-003 | `PendingUpload::fail` checks for a revocation or logout first | `a_dead_upload_after_a_revocation_is_set_aside_with_its_files` |
| C58-OPS-001 | `self_update::uninstall` and `packaging/install.sh` respect `updates/update.lock` | `an_uninstall_waits_for_no_update_and_changes_nothing_while_one_runs`, `the_installer_changes_nothing_while_an_update_runs`, `a_repeated_install_changes_nothing_while_an_update_runs` |
| ARCH58-001 | Local journal schema 22: three partial indexes, no table change | `open_leases_and_effects_are_found_by_an_index` |

With each fix taken out in a scratch copy, its test failed (15 reverts). These new tests passed in focused runs with the fixes in.

`findings.md` and `progress.md` are already edited as if `PQ-112` existed. Correct them if the result differs.

Two archive writers in `src/sync.rs` (about lines 2387 and 2648) also clear `last_error`. They were left alone: the event path returns `IngestResult::Detached` for a detached channel (`src/sync.rs:2118`), and a detach resets the sync epoch.

## 3. Failures to fix first

Causes below come from reading the code and the test output. None of the corrections has been tried.

### 3.1 A real bug in the new installer code

`validate_trust` in `packaging/install.sh` (line 556) assigns the global variable `existing`. The new block in `main` calls it again under the lock, so `existing` changes from `yes` to a file path. After that a rerun of the same version is not "unchanged", and `previous_release` is not recorded.

Correction: use another variable name in `validate_trust` (for example `pinned_store`). `write_trust_store` (line 653) also assigns `existing`, but it runs after the last check of it.

Fails because of it: five tests in `tests/installer.rs`: `a_lower_release_seq_needs_allow_downgrade_and_a_replay_is_refused`, `pinned_install_switches_release_and_preserves_path`, `rerun_preserves_state_data`, `rerun_same_version_is_unchanged`, `same_version_path_repair_preserves_record_identity`. The new `a_repeated_install_…` test did not catch it; let it also check `previous_release`.

### 3.2 Schema numbers that were missed in the move from 21 to 22

| Place | Correction |
|---|---|
| `tests/exit_s11.rs:152`, `tests/installer.rs:181`, `tests/release.rs:223` and `:493`, `tests/self_update.rs:131` and `:2162` | `"21"` to `"22"` for `--local-schema-max`. For `self_update.rs:2162`, read the test first |
| `tests/release.rs`, near line 585 | the "newer" manifest needs 23, twice |
| `tests/doctor.rs`, near line 455, and `tests/journal_schema.rs`, near line 1090 | the "newer" `user_version` needs 23 |
| `tests/lifecycle_admin.rs:568`, `tests/sync.rs:225`, `tests/service.rs` (`status_reports_running_details_and_stop_is_graceful`) | 21 to 22 |
| `docs/guide/operator-reference.html:956` | "local journal 21" to "local journal 22" (checked by `tests/deploy.rs`) |

This accounts for most of the 24 failures in `tests/self_update.rs`, which report `release_incompatible`. One of them reports `rollback_unavailable`; look at it again once the numbers are right.

### 3.3 Two older tests that expect the behaviour LC58B-001 changed

- `tests/cli_lifecycle.rs:614` expects `stopped` after a detach and reattach. The channel was archived on the server earlier in the test and I found no restore that succeeded, so `archived` looks right. Confirm that before changing it.
- `mark_archived_in_transaction_preserves_purged_detached_and_revoked` (`src/messages.rs`, near line 8155) expects no `last_error` on a detached channel. The new value is `channel_not_open`.

These change what a test expects. Do it only if you agree with the new behaviour, and say so in the commit.

## 4. What was run on this tree

| Check | Result |
|---|---|
| `cargo fmt --check`, Clippy with `-D warnings`, `cargo build` | pass |
| Unit tests | 1744 passed, 1 failed (3.3) |
| `tests/self_update.rs` | 9 passed, 24 failed |
| Other 75 integration test programs | all finished; 19 tests failed, all covered by section 3 |
| Web: Vitest, build matches `web/dist` | 91 of 91, pass |
| Python tests in `tests` (audit venv) | 44, of which 4 skipped (`shellcheck` and `caddy` are not installed) |
| Python tests in `scripts`, sprint and skill checks | pass |
| Walkthrough and WCAG browser check | not run on this tree; both passed on `78d6323` |
| Windows lint, macOS, CI, benchmarks, `cargo audit`, `cargo deny`, `npm audit` | not run |

## 5. Running the checks

- `npm` is not on the default path: `export PATH=$HOME/.nvm/versions/node/v24.23.0/bin:$PATH`.
- `tests/test_preview.py` needs `textual`: use `/tmp/pq-audit/venv/bin/python3`.
- There is no library target: unit tests are `cargo test --locked --bin postquay`.
- Run Rust tests under `dbus-run-session`, never with the real keyring, with an own `XDG_RUNTIME_DIR` of mode 0700.
- The whole suite takes 6 to 12 minutes. Run it in three lanes with `RUST_TEST_THREADS=3`: unit tests and half of the integration tests; the other half; `self_update` alone (about 5 minutes). Do not edit the source while it runs.
- `postquay service start` stays in the foreground. Start it in the background in scripts.
- `docs/audit/workflows/walk.py` takes `BIN ROOT OUT` as plain arguments. The `--binary` form in the older handover is wrong.
- The browser check is `/tmp/pq-audit/a11y/check_wcag.mjs`.

`/tmp/pq-audit` also holds the brief generator (`gen_briefs.py`), `validate_report.py`, and `evidence.md`, which still describes cycle 57. It is in `/tmp` and can disappear.

## 6. After that

1. Correct section 3, run everything in section 4 again, and prove the changed installer test by reverting its fix.
2. Update `findings.md`, `progress.md`, `coverage.md` and `/tmp/pq-audit/evidence.md`. Commit locally as `PQ-112`.
3. Run review round 59 on that commit: 13 fresh, read-only reviewers. The procedure is in [handover-linux.md](handover-linux.md), section 5. Verify each finding against the code, fix the confirmed ones and repeat.
4. Stop at two consecutive clean rounds on the same unchanged commit. Then follow section 6 of that file: benchmarks, dependency audits, screenshots and the final report.

## 7. Limits set by the owner

- "NEVER push, open a PR, publish, or deploy without asking me first."
- "Ask before breaking public API changes, material scope changes, destructive operations, or major architectural replacements."
- "Synthetic data and throwaway stores only. Never touch real mailboxes, production servers, real credentials, or the real desktop keyring."
- "Keep the TUI: fix bugs only, add no features. No Apple signing. Licences name only TENSORBEE Limited. Do not change git author settings. Keep `skills/postquay` and `skills/postquay-coordinator` separate."
- "Never weaken a test, suppress warnings, hide errors, or invent a result."
- "Work autonomously; interrupt me only for a genuine blocker."

Windows is out of scope.

## 8. What only the owner can do

From [RELEASE_DECISION.md](../release/RELEASE_DECISION.md), which is still `conditional`: the production signing key, the download address and DNS, the live DigitalOcean pilot, the live coding-agent pilot, the inventory of the real legacy share, and the macOS run. The release checklist then has to be run again on the files that will ship.
