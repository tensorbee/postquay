# F-048 working review, pass 1 (DeepSeek)

Scope: the complete F-048 working diff on `sprint/s08`, including the new server 015 and local 15 migrations, the policy engine and schedulers, the CLI, the History screen, the new tests and the documentation. No committed migration was edited; F-048 owns the new server 015 (`src/server/schema/015_retention_policy.sql`) and local 15 (`src/schema_015.sql`). No `docs/sprints/as-built/` file or sprint ledger was changed. Synthetic disposable data and stopped-server fixtures only.

## Findings

### 1. Medium: the terminal server policy form could not update safely

**File:** `src/tui.rs:4185` (`open_history_policy_form`), `src/tui.rs:4826` (`CoordFormKind::HistoryPolicy` submit), `src/tui.rs:1998` (`history_policy_phrase`).

**Reproducer.** Open History, press `G` on an existing enabled server policy, change the maximum batch, and submit. The form sent `action:"grant"` for every enabled change, so the grantor was replaced and the expiry silently reset to the prefilled 30 days. The form also did not display or check the exact `POLICY` phrase, so a wrong phrase closed the form and lost the input. A revoked row was sent as `update` (which the server refuses with `retention_blocked`), and a paused `operator_revoked` or `grant_expired` row was sent as `update`, which keeps the revoked grantor or the expired expiry and pauses again on the next run.

**Fix.** The form now chooses `update` for an active, unpaused grant, `grant` for a new, revoked or paused policy, and `revoke` only for an active policy. A blank expiry field keeps an active update's expiry; a paused or revoked policy defaults to a fresh 30-day grant. `history_policy_phrase` renders the exact `POLICY <server name> <id8> <days>` or `... REVOKE` phrase in the form and the submit branch rejects a mismatch before the IPC call. The server channel name is taken from the policy read (`HistoryPolicyView.channel`), not the local binding name. `src/tui.rs:6813` unit coverage covers update, revoked-row grant and paused-row grant; `tests/tui_retention.rs:380` exercises the form in a Linux PTY.

### 2. Medium: a History scope switch left the other scope's policy on screen and in the gate

**File:** `src/tui.rs:4069` (`preview_history`), `src/tui.rs:3499` (`history_policy_scope_is_stale`), `src/tui.rs:3530`/`3542`/`3553` (per-action gates).

**Reproducer.** Open History (local policy read), press `S` for a server preview, then `G`. The screen still showed the local policy, the form opened on the local row, and a fresh preview alone cleared the old general stale gate. A stale local policy could therefore be submitted as a server change.

**Fix.** `preview_history` schedules a policy read for the selected scope when the cached policy belongs to another scope or is stale. Opening History also reads the local policy. `R` always re-reads the current scope. `history_policy_scope_is_stale` treats a policy from another scope as stale, and the submit branch re-checks the scope named in the form. Trim uses a preview-specific gate, policy changes use a policy-specific gate, and cancel accepts either fresh read. `src/tui.rs` unit test `a_stale_history_read_blocks_mutations_but_not_previews_or_reads` covers the split gates.

### 3. Medium: the local scheduler was only tested at helper level

**File:** `src/service.rs:7879` (`run_local_policy_due_at`).

**Reproducer.** The F-048 acceptance claims an owner-approved local policy runs through the scheduled path. The earlier unit test called `local_policy_record_run` directly, so the actual `run_local_policy_due_at` path (preview, `trigger='schedule'` trim, eviction, file removal, audit, report) had no test.

**Fix.** Added `src/service.rs:24919` `a_due_local_policy_runs_one_scheduled_trim_and_records_it`: a real journal and file pool, an old synthetic message, a due local policy, then `run_local_policy_due_at`. It asserts the message body is cleared and `evicted_at` set, one `local_trims` row with `trigger='schedule'` and `state='completed'`, `last_outcome='completed'`, the matching `last_trim_id`, a content-free report and one `policy_run` audit.

### 4. Medium: server policy edge cases were claimed but untested

**File:** `src/server/retention.rs:3315` (`policy_change`), `src/server/retention.rs:3698` (`policy_run`), `src/server/retention.rs:3638` (`record_policy_job_outcome`).

**Reproducer.** The as-built evidence claimed a fresh sign-in, an expired grant, an operator-revoked grantor and a cancelled policy job were proven. The earlier tests covered admin, phrase, replay, revoke, the uniform 404, `session_id`, volume pause and a completed run only.

**Fix.**
- `src/server/retention.rs:4963` `a_policy_change_requires_a_fresh_sign_in` backdates the credential and asserts `reauth_required` with no policy row.
- `src/server/retention.rs:5010` `a_due_policy_pauses_when_its_grant_expires` asserts `grant_expired`, `last_outcome='paused'`, one `policy_pause` audit and no job.
- `src/server/retention.rs:5059` `a_due_policy_pauses_when_the_grantor_is_revoked` disables the grantor's organisation membership and asserts `operator_revoked` with no job.
- `src/server/retention.rs:5103` `a_cancelled_policy_job_records_its_outcome_on_the_policy` cancels a `source='policy'` job and asserts `last_outcome='cancelled'`, no pause, the cancel report and one `trim_cancel` audit.
- `tests/retention_policy.rs:206` now also restarts with a stale credential and asserts `reauth_required`; `tests/retention_policy.rs:440` now restarts with an expired grant and asserts `grant_expired` and no new policy job.

### 5. Low: failed 15 migrations had no test

**File:** `src/server/migrate.rs:2306`, `src/journal.rs:3016`.

**Reproducer.** The plan requires a failed server 015 and local 15 to leave schema 14 intact. Earlier failed-migration tests stopped at version 14.

**Fix.** Added both unit tests: apply migrations through 14, run a deliberately broken 15, and assert `migration_failed`, version 14, and no `retention_policies`/`retention_policy_audit` or partial table. The server test also checks the `retention_policies_by_due` index is absent.

### 6. Low: the terminal did not show the last report or revocation

**File:** `src/ui.rs` History policy block, `src/tui.rs:1380` (`HistoryPolicyView`).

**Reproducer.** The design requires the last job's report and the revocation state on the History screen. The earlier policy block showed the outcome and last job ID but discarded `last_report` and `revoked_at`.

**Fix.** `HistoryPolicyView` now keeps the content-free `last_report` and `revoked_at`. The History block renders a `Last report · N threads · N messages · SIZE · live rows N` line from either the completion report (`retired_*`), the cancel/failure report (`committed.*`, `live_rows`) or the local report (`threads`, `messages`, `bytes`), and a `Revoked · timestamp` line. No body, subject, name, label or path is rendered.

### 7. Low: schema comments and docs named the wrong pause reasons

**File:** `src/server/schema/015_retention_policy.sql`, `docs/retention.md`, `docs/hld/16-development-backlog.md`.

**Reproducer.** The server 015 comment listed `channel_not_open` as a pause reason even though the scheduler advances the slot and skips such a channel; it omitted `run_failed`, and the local scheduler also pauses on `channel_unavailable`.

**Fix.** Corrected the schema comment, added the unavailable-channel pause to `docs/retention.md`, and updated the F-048 evidence sentence in `docs/hld/16-development-backlog.md` to name the new unit and integration coverage and the failed-migration tests.

## Informational

- `postquay history policy --enable` still sends a grant, not an update, because the documented command surface has only `--enable`/`--disable`. A re-grant resets the expiry unless `--expires-in` is supplied; the terminal now sends `update` when it has read an active grant.
- A policy-created preview is marked consumed at creation and expires with the other F-044 preview rows; the existing schema has no preview sweep, so the row count grows slowly. This is unchanged from F-044 and carries no content.
- Native macOS and Windows keyboard acceptance remains deferred to F-065; this pass ran strict cross Clippy only.

## Retests

- `cargo test --locked --bin postquay server::retention::tests`: 14 passed.
- `cargo test --locked --bin postquay a_due_local_policy_runs_one_scheduled_trim_and_records_it`: 1 passed.
- `cargo test --locked --bin postquay a_server_policy_form_shows_the_exact_phrase_and_updates_an_existing_grant`: 1 passed.
- `cargo test --locked --bin postquay a_stale_history_read_blocks_mutations_but_not_previews_or_reads`: 1 passed.
- `cargo test --locked --bin postquay a_failed_version_fifteen_migration_leaves_version_fourteen_intact`: 2 passed (server and journal).
- `cargo test --locked --test retention_policy`: 2 passed.
- `cargo test --locked --test tui_retention`: 1 passed (Linux PTY).
- `tests/exit_s08.rs` passed inside verify: `retention_controls_hold_the_returning_laptop`.
- `cargo fmt --check`: clean.
- `cargo clippy --locked --all-targets -- -D warnings`: clean.
- Windows `x86_64-pc-windows-gnu` strict cross Clippy: clean.
- macOS `aarch64-apple-darwin` strict cross Clippy with the zig clang/ar wrappers: clean.
- `python3 scripts/verify.py`: exit 0; 972 unit tests passed and 1324 total tests passed across 79 suites, 0 failed. Log: `/tmp/opencode/verify-f048-final.log`.

Verdict: clean
