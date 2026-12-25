# F-048 working review, pass 3 (DeepSeek fix pass)

Reviewed revision: uncommitted working tree on `sprint/s08` at HEAD
`2ed94b8` (`F-047 Offline and backup convergence`), with the pass-1 F-048
change kept. Reviewed diff: the full F-048 working diff (`git status --short`
lists 35 modified and 8 new files; `git diff --stat` 35 files, 5474 insertions,
328 deletions) plus the pass-3 fix in:

- `src/server/retention.rs` (`policy_change` update arm and `upsert_policy`);
- `tests/retention_policy.rs` (new route-level test);
- `docs/retention.md`, `docs/agents.md`, `docs/system.md`,
  `docs/hld/16-development-backlog.md` (documented update semantics).

Scope: the two pass-2 findings and my own microscope pass over the whole story
diff against `.claude/plans/F-048-design.md` and S8-R1, R3, R4, R5, R11, R12.
No sprint ledger, `docs/sprints/as-built/` or `.claude/plans/` file was edited.
No migration was changed: server 015 and local 15 are unchanged and no schema
change was needed for either fix.

## Finding 1 fixed

**Low: an update cannot resume an `operator_revoked` pause, and says nothing**
(`src/server/retention.rs` `policy_change` update arm, now lines 3413-3440).

Reproducer: grant as administrator A, remove A's organisation and channel admin
roles, then let administrator B update the policy. Before the fix the update
succeeded, cleared the pause and kept A as grantor, so the next run paused
`operator_revoked` again.

Fix: the update arm now calls the same `operator_qualifies` check the scheduler
uses for the recorded grantor (S8-R4). If the grantor no longer qualifies the
update is refused `AuthError::RetentionBlocked { reason: "operator_revoked" }`,
which the route answers 409 `retention_blocked` with `reason` and the CLI maps
to exit 2. Otherwise the update keeps the grantor. A new grant records the
issuing administrator as grantor and resumes the policy. The refusal happens
inside the `BEGIN IMMEDIATE` transaction, so it writes no policy change, audit
row or receipt (the transaction rolls back on drop).

Tests:
- `src/server/retention.rs`
  `server::retention::tests::an_update_is_refused_when_the_grantor_is_revoked_and_a_new_grant_resumes`
  proves the refusal, the unchanged row, no `policy_update` audit, and that a
  grant from the second administrator records them as grantor with a second
  `policy_grant` audit row.
- `tests/retention_policy.rs`
  `an_update_is_refused_when_the_grantor_is_revoked_and_a_new_grant_resumes`
  proves the real route answers 409 with code `retention_blocked` and reason
  `operator_revoked`, leaves `granted_by_account_id` and the batch bound
  unchanged with no update audit or receipt, and that the second
  administrator's grant and status read show the new grantor and no pause.

## Finding 2 fixed

**Low: grant and update erase the last run, outcome and report**
(`src/server/retention.rs` `upsert_policy`, now lines 3245-3307).

Reproducer: update a policy while one of its policy jobs is running; before the
fix the conflict branch set `last_job_id = NULL`, so `trim_cancel` and
`fail_trim_job` (`WHERE last_job_id = ?`) could never record that job's outcome.
The same branch also reset `last_run_at`, `last_outcome` and
`last_report_json = '{}'`, erasing the report the History screen shows.

Fix: the conflict branch no longer touches `last_run_at`, `last_job_id`,
`last_outcome` or `last_report_json`. It still clears `revoked_at`,
`revoked_by_account_id` and `pause_reason`, and still replaces the settings,
grantor, grant time, expiry and `next_due_at`. A fresh insert keeps its current
defaults (empty report, no last run). The function carries a comment recording
the intended semantics.

Test: `src/server/retention.rs`
`server::retention::tests::an_update_keeps_the_last_report_and_a_running_policy_job`
runs an empty policy run to write a content-free report, drives a volume pause
with two eligible threads at a one-thread bound, then updates the bounds with a
running `source='policy'` job and asserts the pause is cleared while
`last_outcome='paused'`, `last_report_json` (the volume-era report),
`last_job_id` and `last_run_at` are kept. It then cancels the job and asserts
the policy records `last_outcome='cancelled'` with the content-free cancellation
report, proving the kept `last_job_id` still links the outcome.

## Own microscope findings

I traced each acceptance clause (both scopes default off; owner-approved local
run; distinct server grant with admin, fresh sign-in and phrase; local never
promotes; missed slots run once; volume, expiry and revoked-grantor pauses;
revoke; cancelled-job outcome; content-free reports; uniform 404; session body
refusal; local-channel refusal) through code and tests. The pass-1 evidence is
unchanged and the two fixes do not weaken any clause.

Examined and not changed:

- **Refusal ordering.** The grantor check runs before the phrase comparison in
  the update arm. A wrong phrase therefore reports `operator_revoked` rather
  than `confirmation_required` when the grantor is gone. No security boundary
  moves (the caller already passed the admin, human and fresh sign-in checks)
  and the refusal is the actionable fact.
- **Re-grant during a running policy job.** A policy job started by grantor A
  still re-checks A per retiring batch. If A is revoked and B re-grants while
  that job runs, the job fails `operator_revoked` and records a pause on B's
  policy. This is conservative (no batch continues under a revoked grantor) and
  recoverable: B qualifies, so B's update clears the pause. No silent resume.
- **Local policy update path.** `local_policy_set` keeps `last_run_at` and
  `last_trim_id` but clears `last_outcome` and the report on an explicit
  configuration change; `local_policy_record_run` updates by channel, so a
  running local trim's completion is never lost. The pass-2 finding was scoped
  to server policy storage and no acceptance clause requires a local report to
  survive a deliberate configuration change, so this was left unchanged.
- **Stale state and concurrency.** The update refusal and the upsert happen in
  one `BEGIN IMMEDIATE` transaction, so a role change cannot interleave between
  the check and the write. A preserved `last_job_id` points at a job in the same
  channel and a terminal job is refused by `trim_cancel`, so no stale outcome
  can be written.
- **Crash recovery.** Both fixes only change columns inside an existing
  transaction; a crash before commit leaves the prior row. No new file or
  external effect.
- **Redaction.** The new reason is a fixed state word; preserved reports are
  F-046 count-only payloads and the cancellation report is
  `{committed, live_rows, outcome}`. No subject, body, name, path or token.
- **Unsupported platforms and clock hooks.** No platform-specific code and no
  clock override was added (S8-R11); tests use `FixedClock` values and SQL
  fixtures on a stopped connection only.

## Retests and evidence

Focused tests during the fix:

```
cargo test --locked --bin postquay an_update_is_refused_when_the_grantor_is_revoked_and_a_new_grant_resumes
cargo test --locked --bin postquay an_update_keeps_the_last_report_and_a_running_policy_job
```
Both failed before the fix (update succeeded; `last_outcome` was `None`) and
both pass after it (2 passed).

```
cargo test --locked --test retention_policy
```
3 passed, 0 failed.

```
cargo test --locked --bin postquay retention
```
39 passed, 0 failed.

```
cargo test --locked --test server_trim --test cli_retention --test journal_schema
```
10 passed, 0 failed.

```
cargo test --locked --test tui_retention
```
1 passed, 0 failed (Linux PTY).

```
cargo test --locked --test exit_s08
```
1 passed, 0 failed (real binary, one loopback server, two disposable homes).

Settled tree:

```
cargo fmt --check
```
clean.

```
PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets -- -D warnings
```
clean.

```
PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -q -- -D warnings
```
exit 0, no output.

```
PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -q -- -D warnings
```
exit 0, no output.

`rustup target list --installed` reports
`aarch64-apple-darwin`, `x86_64-pc-windows-gnu`, `x86_64-pc-windows-msvc` and
`x86_64-unknown-linux-gnu`, so both required cross targets ran.

```
PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 python3 scripts/verify.py
```
exit 0; 79 suites, 974 unit tests and 1327 tests in total, 0 failed. Log:
`/tmp/opencode/verify-f048-pass3.log`.

## Platform limits

Linux native is exercised for the CLI, PTY History screen, scheduler and the S08
exit demonstration. Windows x64 and macOS ARM64 have strict cross Clippy only;
native keyboard acceptance on those platforms remains deferred to F-065. All
evidence is synthetic and disposable; no live channel, identity provider,
deployment, migration or release was contacted.

Verdict: clean
