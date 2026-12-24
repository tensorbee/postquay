# S07 sprint-review fix pass 1 (DeepSeek)

Fixed the four findings in `.claude/reviews/S07-sprint-pass-1.md` on `sprint/s07`. No migration was added or edited: server schema stays 012, local stays 12, and every shipped migration file is byte-identical (S7-R1). No `docs/sprints/as-built/` file was touched. Synthetic data and disposable servers only.

Red evidence was captured by exporting the unmodified `HEAD` tree to a disposable `/tmp/opencode` directory, copying only the new test files into it and running them there. The working tree was not changed for that run. Green evidence is the settled working tree.

## 1. High: purge deadlocks on the F-035 override cycle

**Root cause.** `DELETE_TABLES` deletes `override_audit` before `transition_previews` and `transfer_proposals`, but an applied F-035 override sets all three nullable cross-references (`transfer_proposals.override_id`, `override_audit.proposal_id`, `transition_previews.proposal_id`). No member of the cycle can be deleted first, so the job records `failed`/`step_failed` and keeps the channel `purging`. The same deadlock made `purge::reconcile_deletion` fail on a restored backup.

**Fix.** `revoke_all` now nulls the three nullable cross-references before the delete loop (`src/server/purge.rs:893-906`), so `override_audit`, `transition_previews` and `transfer_proposals` no longer reference one another. `revoke_all` is called by both the purge job (`src/server/purge.rs:1279`) and `reconcile_deletion` (`src/server/purge.rs:1534`), so both paths are fixed. `DELETE_TABLES` documents the pre-step (`src/server/purge.rs:820-823`).

No different approach was needed: schema 010 and 012 add no `BEFORE UPDATE` trigger on these three tables (only `events`, `messages`, `blobs` and `message_attachments` have immutable update triggers, and 012 only recreates their delete triggers). The UPDATE is therefore permitted while the channel is `purging` and in the reconcile path. `PRAGMA defer_foreign_keys` was not required.

**Red evidence.** On `HEAD` the new test failed with `phase:"failed"`, `outcome:"failed"`, `error_class:"step_failed"` and `checkpoint.table:"override_audit"`. **Green:** the same test completes `removed` with zero live rows and one tombstone.

**Tests.**
- `tests/server_purge.rs:1656` `a_purge_breaks_the_override_cycle_and_completes_removed` drives a real applied F-035 override through `/transitions/preview` and `/transitions/override`, archives, passes the restore deadline by fixture edit (S7-R11), purges, and asserts `completed`/`removed`, `report.live_rows == 0`, one tombstone and zero rows in the cycle tables and channel rows.
- `tests/server_purge.rs:1732` `a_restored_pre_purge_backup_with_an_override_applies_its_deletion_log` backs up before the purge (the set contains the override), purges, takes a post-purge backup for its independent `deletions.jsonl`, restores the pre-purge set with `--deletions`, and asserts the restored server becomes ready with `deletions_applied:1` and no channel, override, proposal, preview, event or message row.

## 2. Medium: the requesting channel admin loses `job status` and `channel status` after `revoking`

**Root cause.** `job_status` and `lifecycle::status` authorised only an organisation admin or an active channel admin. `revoke_all` revokes every channel membership in the `revoking` phase, including the requester's, so both reads became the uniform 404 while the job was still draining and after completion.

**Fix.**
- `purge::job_status` now also authorises the recorded `purge_jobs.actor_account_id` and `second_approver_account_id` while that account is still an active organisation member (`src/server/purge.rs:731-756`). The channel-admin branch is unchanged for existing channels.
- `purge::active_org_member` and `purge::is_purge_operator_for_channel` are the shared checks (`src/server/purge.rs:298-339`).
- `lifecycle::status` allows the recorded operator while the phase is `purging` (`src/server/lifecycle.rs:1014-1030`). After the channel row is deleted it returns a terminal, content-free status through `purged_status` (`src/server/lifecycle.rs:1151`): `phase:"purged"` (display-only; S7-R9 still forbids storing it), the job summary and residual report, and the tombstone timestamp. Only the recorded requester or approver may read it; everyone else gets the uniform 404.
- Open and archived channels are not widened: a purge job exists only from `purging` onward, and the recorded-operator branch is gated on `phase == "purging"` or a deleted channel row.
- `docs/removal.md:29` records the contract wording.

**Red evidence.** On `HEAD` the new test received 404 from `GET /v1/admin/jobs/{job_id}` while the job was `draining`. **Green:** the requester gets 200 during `draining` and after completion, while another organisation member still gets 404.

**Test.** `tests/server_purge.rs:1846` `the_recorded_purge_requester_keeps_status_after_revoking` uses a channel admin who is not an organisation admin, holds the job in `draining` with a fixture lease, checks job and lifecycle status across `revoking` and after completion, and checks the outsider's uniform 404 both times.

## 3. Low: `channel detach --keep-held --discard-pending`

**Root cause.** The CLI accepted both switches and `bindings::detach` applied `keep_held` first, then `discard_pending`, silently deleting the rows and spool files it had just been told to keep.

**Fix.** The pair is refused before any work as `invalid_request` (exit 2):
- CLI parser: `src/cli.rs:903-907`.
- Service dispatch: `src/service.rs:4926-4930`, before resolving the channel or capturing the session target.
- Local transaction boundary: `src/bindings.rs:307-312`, before `resolve_lifecycle_channel`.
- The shared constructor is `ErrorBody::invalid_request` (`src/domain.rs:136`).
- `docs/removal.md:12` states the exclusive contract and the refusal.

**Red evidence.** On `HEAD` the CLI integration test reached the confirmation prompt and returned `confirmation_required` instead of `invalid_request`. **Green:** both the CLI and the service return `invalid_request`, exit 2, and leave the journal and bindings untouched.

**Tests.**
- `tests/cli.rs:275` `detach_refuses_keep_held_with_discard_pending_before_any_work` (real binary, exit 2, `invalid_request`, no journal created).
- `src/service.rs:21502` `channel_detach_refuses_keep_held_with_discard_pending_before_any_work` (service dispatch, `invalid_request`, exit 2, bindings and channel state unchanged).
- The parser test in `src/cli.rs` now asserts the pair is a route failure and keeps a separate valid `--keep-held` parse.

## 4. Low: disabled organisation member satisfies the last-admin guard and transfer target

**Root cause.** `src/server/account_leave.rs` counted any active `channel_memberships` admin row and accepted any active channel membership as a transfer target. Disabling an organisation membership does not revoke channel memberships, so a disabled account could satisfy both checks.

**Schema finding.** `org_memberships` has `kind TEXT NOT NULL CHECK(kind IN ('human', 'workload'))` and `state TEXT NOT NULL CHECK(state IN ('active', 'disabled', 'removed'))` (`src/server/schema/003_tenancy.sql:13-22`). `channel_memberships` has no kind column (`src/server/schema/004_membership.sql:59-69`). The fix therefore joins `org_memberships` and requires `state='active'` and `kind='human'`.

**Fix.** The transfer-target query (`src/server/account_leave.rs:138-163`) and the other-admin query (`src/server/account_leave.rs:166-181`) both join `org_memberships` on the channel's organisation with `state='active'` and `kind='human'`. `docs/removal.md:14` records the successor requirement.

**Red evidence.** On `HEAD` both new tests returned 200: the admin left without a successor, and the disabled member was promoted as successor. **Green:** both are refused 409 (`last_admin` and `successor_revoked`) with no membership, role or event change.

**Tests.**
- `tests/server_account_leave.rs:712` `a_disabled_org_member_does_not_satisfy_the_last_admin_guard`.
- `tests/server_account_leave.rs:761` `a_disabled_org_member_is_not_a_valid_transfer_target`.

## Exit demonstration adjustment

The F-043 exit demonstration previously asserted that `channel status` after a purge exits 3. Under the corrected contract the recorded requester now keeps that content-free read, so `tests/exit_s07.rs:615-634` asserts `phase:"purged"` and `purge_job.outcome:"removed"` instead. The purged channel still refuses every lifecycle action with `channel_purged`.

## Verification

- `cargo fmt --check`: clean.
- `cargo clippy --locked --all-targets -- -D warnings`: clean.
- Windows x86_64-pc-windows-gnu cross Clippy (`LIBSQLITE3_SYS_USE_PKG_CONFIG=1`): exit 0.
- macOS aarch64-apple-darwin cross Clippy with the zig clang/ar wrappers: exit 0.
- `python3 scripts/verify.py`: exit 0. Full log: `/tmp/opencode/s07-fixes-verify-final.log` (the earlier settled run is `/tmp/opencode/s07-fixes-verify.log`).
  - 65 `test result: ok` lines; **1206 passed; 0 failed**.
  - S07: 5 stories, 45 done, no ready stories; `sync_agent_skills` 22 skills in sync; Python unittests 10 OK and 12 OK (skipped=3).
  - Key binaries: `server_purge` 12, `server_account_leave` 7, `cli` 17, `exit_s07` 1, `server_deletions` 1, `purge_job` 1, `service` 28, `auth` 15, `server_lifecycle` 7, `server_transfers` 19, `server_transitions` 8; binary unit tests 895.
- `git diff --check` and `git diff --cached --check`: clean.

## Not fixed / residual

- No production clock hook was added; the long-window tests still use stopped-server fixture edits (S7-R11).
- Native macOS and Windows acceptance remains deferred to F-065; cross Clippy is not native acceptance.
- `purged` is returned only as a display-only terminal phase and is never written to `channel_lifecycle` (S7-R9).
- The S5-O1 live pilot and off-host restore remain operator-run; S08 retention remains out of scope.
