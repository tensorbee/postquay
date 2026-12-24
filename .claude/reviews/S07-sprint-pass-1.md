# S07 sprint review, pass 1 (DeepSeek)

Reviewed: `sprint/s07` at `11a0f19` (`F-043 Lifecycle CLI and terminal`), working tree clean. Scope: F-039–F-043. Read `docs/sprints/CURRENT_SPRINT.md`, `docs/sprints/SPRINT_PLAN.md`, the S07 acceptance entries in `docs/hld/16-development-backlog.md`, `docs/retention.md`, `docs/removal.md`, plans F-039–F-043, `.claude/plans/S07-design-rulings.md`, every S07 as-built note, the F-039–F-043 working reviews and `.claude/reviews/S06-sprint-pass-3.md`.

## Scope

| Story | Acceptance | Evidence | Status |
| --- | --- | --- | --- |
| F-039 | Pending drafts, last-admin protection and local detach while offline without changing remote membership. | `tests/detach.rs` (8), `tests/server_account_leave.rs` (5), `tests/journal_schema.rs` (2), `tests/cli.rs` (16); local schema 11. | done |
| F-040 | Archive during upload; stale writes fail after restore; isolated channels and no automatic coordinator reinstatement. | `tests/server_lifecycle.rs` (7), `tests/lifecycle_admin.rs` (1), `tests/server_sync.rs` (2), `tests/auth.rs` (15), `tests/lifecycle.rs` (11), `tests/sync.rs` (1); server schema 011. | done |
| F-041 | Race restore against purge; restart after partial deletion; reveal held backups and open file handles honestly. | `tests/server_purge.rs` (9), `tests/purge_job.rs` (1), unit tests in `src/server/purge.rs` and `src/server/migrate.rs`; server schema 012. | done |
| F-042 | Restore a pre-purge backup; no deleted content accessible; reused names get new IDs; regression quarantine and rebuild. | `tests/server_deletions.rs` (1), `tests/restore_regression.rs` (1), `tests/backup.rs` (7), `tests/queue.rs` (1), `tests/journal_schema.rs` (2); local schema 12. | done |
| F-043 | Offline admin actions, stale confirmations and a simulation key in live mode all fail safely. | `tests/exit_s07.rs` (1), `tests/cli_lifecycle.rs` (1), `tests/tui_lifecycle.rs` (1), `tests/cli.rs` (16), `tests/tui.rs` (10), `tests/service.rs` (28). | done |

All five stories are `done` in `docs/sprints/CURRENT_SPRINT.md` and the backlog, with as-built notes in `docs/sprints/as-built/S07/`.

## Diff and compatibility

- Migrations: only `src/schema_011.sql`, `src/schema_012.sql`, `src/server/schema/011_lifecycle.sql` and `src/server/schema/012_purge.sql` were added. No shipped migration was edited or renumbered; `src/server/schema/010_transitions.sql` is byte-identical to its released form. Local `SCHEMA_VERSION = 12` and server `SCHEMA_VERSION = 12`; no local 13 and no server 013.
- Local 11 adds `channels.detached_at`/`cache_cleared_at` and rebuilds `held_drafts` with `channel_detached`, copying every row and recreating the index. Local 12 adds `sync_quarantine` and recreates the generation trigger so only a regression statement may lower a generation. Both are forward-only and leave the previous schema intact on failure.
- Server 011 adds `channel_lifecycle`, `lifecycle_tickets`, `lifecycle_audit` and `refresh_credentials.authenticated_at`; server 012 adds the purge job, inventory, approvals and tombstones, rebuilds `lifecycle_audit` and recreates the immutable delete triggers so deletion is permitted only while the channel is `purging`.
- IPC and CLI exit mappings are consistent: `uncertain_outcome` 7, `channel_purged` 3, `reauth_required` 5, `purge_blocked` 2, `lifecycle_conflict`/`stale_preview` 6, `pending_work`/`channel_detached`/`deletions_*` 2. Archive, restore and purge never accept `--yes`; the exact server phrase is required.
- `DELETE_TABLES` contains the 28 deletable tables with `channel_id`; the five intentionally retained tables are `channel_tombstones`, `lifecycle_audit`, `purge_inventory`, `purge_jobs` and `purge_approvals`. The order is not FK-safe for the F-035 override cycle; see High issue 1.
- Restore compatibility: the S06-era schema path (`tests/backup.rs::an_older_schema_set_is_migrated_forward_by_serve`, schema 6 to 12) passes. Restore requires the independently replicated deletions log, or the explicit `--no-independent-deletions`; it writes `pending-deletions.jsonl`, and the server applies it before readiness. An S06-era backup without tombstone history is refused rather than served with unverified history.

## Exit demonstration

Command:

```
dbus-run-session -- cargo test --locked --test exit_s07 -- --nocapture
```

Result: `test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 4.64s`. The test re-executes itself inside the disposable Secret Service; both runs passed.

The demonstration uses one real `postquay serve`, the synthetic OIDC issuer and two disposable homes. The laptop queues a stale send; the desk archives, restores and purges after the deadline; the returning laptop never publishes the stale send or resurrects the channel. A pre-purge backup restored with the independent deletions log serves none of the purged content, and a reused name receives a fresh channel ID. The test is Linux-only and runs only inside a disposable Secret Service; native macOS and Windows acceptance is deferred to F-065.

## Verify

Command: `python3 scripts/verify.py` → exit 0. Full output: `/tmp/opencode/s07-verify-rerun.log` (the earlier run is `/tmp/opencode/s07-verify.log`).

- 65 `test result: ok` lines; 1199 passed; 0 failed.
- Key S07 binaries: `exit_s07` 1, `lifecycle` 11, `purge_job` 1, `server_deletions` 1, `restore_regression` 1, `detach` 8, `cli_lifecycle` 1, `tui_lifecycle` 1, `server_lifecycle` 7, `server_purge` 9, `server_account_leave` 5, `backup` 7, `journal_schema` 2, `auth` 15, `service` 28, `cli` 16, `tui` 10, `server_transfers` 19, `server_transitions` 8, `server_sync` 2, `sync` 1, `queue` 1.
- The script reports S07 5 stories, 45 done, no ready stories; `sync_agent_skills` 22 skills in sync; Python unittests 10 OK and 12 OK (skipped=3); native `cargo fmt --check` and `cargo clippy --locked --all-targets -- -D warnings` clean; `git diff --check` and `git diff --cached --check` clean.
- Additional evidence: strict cross Clippy for Windows x64 and macOS ARM64 exit 0. Cross Clippy is not native acceptance; F-065 remains the native gate.

## Issues

### High 1. Purge cannot delete a channel with an F-035 override (three-table FK cycle)

`src/server/purge.rs:745-774` deletes `override_audit` (line 757) before `transition_previews` (760) and `transfer_proposals` (761). The shipped schema creates a cycle among those three tables:

- `src/server/schema/010_transitions.sql:91`: `transfer_proposals.override_id` references `override_audit`;
- `src/server/schema/010_transitions.sql:156`: `override_audit.proposal_id` references `transfer_proposals`;
- `src/server/schema/010_transitions.sql:64`: `transition_previews.proposal_id` references `transfer_proposals`;
- `src/server/schema/010_transitions.sql:154`: `override_audit.preview_id` references `transition_previews`.

An applied F-035 override sets `override_audit.proposal_id`, `transfer_proposals.override_id` and `transition_previews.proposal_id` (`src/server/transitions.rs:3664-3701` and `3736-3740`), so no member of the cycle can be deleted first.

Reproduced with a disposable SQLite database applying `src/server/schema/001_init.sql` through `012_purge.sql` with `PRAGMA foreign_keys=ON`, seeded with a channel, two agents, an override audit row, its preview and two proposals in the real state (both FKs set), then deleted in `DELETE_TABLES` order:

```
ok notice_receipts
ok message_receipts
...
ok events
FAIL override_audit -> FOREIGN KEY constraint failed
```

Deleting `transfer_proposals` or `transition_previews` first also fails; the three tables deadlock. Nulling the three cross-references (`transfer_proposals.override_id`, `override_audit.proposal_id`, `transition_previews.proposal_id`) before the loop makes the same sequence complete.

Failure scenario: an operator purges an archived channel that has an F-035 override. The job records `failed` with `step_failed`, keeps the channel phase `purging`, writes no tombstone, and resumes into the same failure on every restart. Restoring a pre-purge backup that contains the override and applying its independent deletion log makes `purge::reconcile_deletion` (`src/server/purge.rs:1492-1560`) fail; `src/server/mod.rs:357-373` maps that to `deletions_invalid` and the server never becomes ready. Fix: null the three cross-references for the channel in `revoke_all` (or a dedicated pre-delete step), or delete the cycle under `PRAGMA defer_foreign_keys=ON` in one transaction. Do not edit the shipped `010_transitions.sql`.

### Medium 2. The requesting channel admin loses `job status` and `channel status` when the purge job revokes memberships

`src/server/purge.rs:679-700` allows `job_status` when the channel still exists only if the caller is an active channel admin (or an organisation admin); after the channel row is deleted, only an organisation admin is allowed. The job's `revoking` phase calls `revoke_all` (`src/server/purge.rs:1278-1286`), which revokes every active membership, including the requester's (`src/server/purge.rs:791-794`). `lifecycle::status` has the same active-channel-admin check (`src/server/lifecycle.rs:1204-1221`). The documented contract is that `GET /v1/admin/jobs/{job_id}` stays readable to a channel or organisation administrator in the job's organisation (`docs/removal.md:29`), and the acceptance line says job status remains readable while purging.

Failure scenario: a channel admin who is not an organisation admin requests a purge. Once the job reaches `revoking`, their membership is revoked; `postquay job status JOB_ID` and `postquay channel status` return `not_found` (exit 3), and the live terminal's `R` re-read fails. The operator cannot see the `draining` wait, the residual report or the terminal outcome. The exit demonstration uses an organisation admin, so it does not exercise this path. Fix: authorise the recorded `purge_jobs.actor_account_id` (and the recorded second approver) as an active organisation member when the channel row or membership is gone or revoked, or keep a content-free read path for the requester.

### Low 3. `channel detach --keep-held --discard-pending` silently discards the work it was told to keep

`src/cli.rs:886-907` accepts both switches, and `src/bindings.rs:351-363` applies `keep_held` first (moving queued and uncertain rows to `held_drafts`) and then `discard_pending` (deleting those rows and their spool and upload progress). The documented surface uses `--keep-held|--discard-pending` as exclusive choices (`docs/removal.md:12`). Failure scenario: an operator runs both flags expecting the held work to survive; the command reports success but the held drafts and spool copies are gone. Fix: refuse the combination as `invalid_request`/`unsupported` before any work, or make the CLI parser treat the two switches as mutually exclusive.

### Low 4. The last-admin guard can be satisfied by a disabled organisation member

`src/server/account_leave.rs:155-166` counts any active `channel_memberships` row with `role='admin'` and a different account as another admin; it does not check that the account's `org_memberships` row is active or human. Disabling an organisation membership does not revoke the account's channel memberships, so a disabled account can remain an active channel admin. Failure scenario: the last active human channel admin leaves without naming a successor because a disabled account still counts as the other admin; the channel then has no usable human channel admin and only organisation admins can recover it. The transfer-target check at `src/server/account_leave.rs:137-154` has the same gap: it accepts an active channel membership without checking the target's active organisation membership. Fix: join `org_memberships` and require `state='active'` (and `kind='human'`) for the other admin and the transfer target.

## Residual gaps

- F-065 native macOS and Windows acceptance. The S07 exit demonstration and the PTY lifecycle test are Linux-only; cross Clippy is not native acceptance.
- The S5-O1 live pilot and off-host restore, run by the operator.
- S08 retention. The `purged` phase is not stored and local history is kept until an explicit cache removal.
- The messages `(channel_id, thread_id)` index remains deferred.
- `stale_generation` drafts remain discard-only (S4-R3).

Verdict: changes requested
