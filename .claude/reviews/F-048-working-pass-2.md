# F-048 working review, pass 2 (Claude microscope)

Scope: the uncommitted F-048 diff on `sprint/s08` after DeepSeek pass 1, against
`.claude/plans/F-048-design.md` and S8-R1, R3, R4, R5, R11 and R12.

## Confirmed sound

- Migrations: server 015 and local 15 only; committed server 001-014 and local
  001-014 unchanged (`git diff --stat` empty). Validators require the new tables
  and indexes, and failed-15 tests leave 14 intact.
- Phrases: `POLICY <name> <id8> <days>` and `POLICY <name> <id8> REVOKE`
  (S8-R3), validated server-side; human admin plus fresh sign-in (S8-R4).
- Scheduler: off by default; missed slots collapse to one run; legal hold,
  grantor recheck (`operator_revoked`, no job), expiry and volume pause before
  any job is created; archived or purging channels advance the slot; a policy
  job re-checks its grantor before each retiring batch. Server time only.
- Local scheduler: the same purge and membership gates as a manual apply, a
  volume pause, one run per missed slot, `trigger='schedule'`, no server call.
- `tests/exit_s08.rs` runs a real server and two daemons in a disposable Secret
  Service and is not skipped here (I ran it with `--nocapture`). It covers the
  laptop-only trim, the server trim with the laptop offline, reconnect with a
  held `thread_retired` reply and exactly-once delivery of a new message, and a
  pre-trim restore with the deletion log on a replacement host.

## Findings

### 1. Low: an update cannot resume an `operator_revoked` pause, and says nothing

**File:** `src/server/retention.rs` `policy_change` "update" arm.

The design keeps the grantor on update. When the grantor has lost admin rights
the policy is paused `operator_revoked`. Another admin's `update` succeeds and
clears `pause_reason` (via `upsert_policy`), but the grantor is still the
revoked account, so the next run pauses again with `operator_revoked`. The
admin gets a success that cannot work.

**Fix:** in the update arm, if `operator_qualifies` is false for the existing
grantor, refuse with `retention_blocked` reason `operator_revoked` (exit 2) so
the admin knows to issue a new grant, which records them as the grantor. Keep
"update keeps the grantor" otherwise. Test: revoke the grantor's admin role,
then a second admin's update is `retention_blocked`/`operator_revoked` and a
grant from that admin resumes the policy with the new grantor.

### 2. Low: grant and update erase the last run, outcome and report

**File:** `src/server/retention.rs` `upsert_policy` ON CONFLICT clause.

The conflict branch resets `last_run_at`, `last_job_id`, `last_outcome` and
`last_report_json`. The design requires the History screen to show the last
job's report. After any update (for example, raising the batch bound after a
`volume_exceeded` pause) the report that explained the pause is gone. Worse,
if a policy job is still running, clearing `last_job_id` means
`record_policy_job_outcome` (`WHERE last_job_id = ?`) never records that job's
failure or cancellation on the policy.

**Fix:** on conflict, keep `last_run_at`, `last_job_id`, `last_outcome` and
`last_report_json`; still clear `revoked_at`, `revoked_by_account_id` and
`pause_reason`. A fresh insert keeps today's defaults. Test: a policy with a
running policy job is updated, the job is then cancelled, and the policy shows
`last_outcome='cancelled'` with the cancellation report; and a
`volume_exceeded` report survives an update.

Verdict: changes requested
