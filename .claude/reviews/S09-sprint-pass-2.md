# S09 sprint review, pass 2 (Claude, coordinator)

Reviewed: `git diff s08..HEAD` on `sprint/s09` at 6650ee4, DeepSeek's `.claude/reviews/S09-sprint-pass-1.md`, and the F-049 to F-052 working reviews. Scope: F-049, F-050, F-051 and F-052 are done with as-built notes. Migrations: server 001-015 unchanged with no 016; local 16 is F-051's only migration. Exit demonstration: `tests/exit_s09.rs` passes all five profiles on one channel in about 6 s and never prints SKIPPED.

## Rulings on pass-1 findings

1. **High, confirmed and wider than stated.** `wake::apply_report` (`src/wake.rs:772-820`) overwrites `wake_outcome` unconditionally, so a `Started` or `Finished` report that arrives after `cancel_binding`, `cancel_channel` or `cancel_profile` turns `cancelled` back into `launched`, `timeout` or `failed`. And cancellation never reaches the supervisor, so a launcher already running when its channel is stopped, its session revoked or its binding disabled keeps running until `max_runtime_seconds` (up to an hour). Fix both:
   - `apply_report` never changes a record whose `wake_outcome` is already `cancelled` (add `AND (wake_outcome IS NULL OR wake_outcome <> 'cancelled')` to both updates; `last_wake_at` may still advance only when the record was not cancelled).
   - Cancellation also stops an in-flight launcher: add a supervisor control message (for example `Cancel { binding_id }` and `CancelChannel { channel_id }`, or one message carrying the affected binding IDs) that kills the matching children with `kill_tree` and waits on them, and sends no report that could overwrite `cancelled`. Every `cancel_*` call site in `src/service.rs` sends it after the journal write.
   - Tests: a launch already handed to the supervisor is cancelled by a channel stop and by a session revoke; the record stays `cancelled` with its reason; the synthetic launcher's process (and a child it forks) is gone within a few seconds, not at `max_runtime`. Make `tests/wake.rs::stop_revoke_and_disable_cancel_pending_wakes_and_prevent_a_launch` deterministic: it failed in pass 1 with `left: 6 right: 3`.
2. **Medium, confirmed.** `tests/tui_retention.rs` and `tests/tui_wake.rs` start `postquay service start` with no drop guard. On this machine leftovers with `POSTQUAY_HOME=/tmp/pq-tui-retention-*` and `/tmp/pq-tui-wake-*` are still running. Wrap the service child in a guard that runs `service stop` and then kills and waits on drop, as `tests/support/agent.rs` does, and use it in both files. Check every other test that spawns `service start` or `serve` and give it the same guard if it lacks one.
3. **Medium, confirmed.** `docs/agents.md:77` must describe the block `wake status` really returns (IDs, host, mode, bounds, `verified`, `last_wake_at`, `awaiting_session`, counts and the newest 10 failures) and must not claim it returns the program, arguments, working directory or 500 records. Check README.md and docs/system.md for the same wording.
4. **Low, fix.** Add a test that `cancel_profile` (device or grant revocation) cancels a pending wake with its reason, and a unit test that a local trim of an addressed message leaves its `wake_records` row as IDs and timestamps only.
5. **Low, fix: keep the old inbox bound when `--limit` is omitted.** An installed skill from before F-049 reads one `inbox` page and does not follow `next_cursor`. When the request carries no `limit`, return up to `INBOX_MAX` (100) items, the pre-F-049 bound, still with `next_cursor` and `head_seq`; an explicit `--limit` keeps 1..=100. Update the help text, `docs/agents.md`, the skill and the contract fixture `02_inbox_default.json`.
6. **Low, fix.** `profile logout` (`src/service.rs:12024-12037`) cancels the profile's pending wakes with a content-free class `profile_logged_out` and stops their launchers (finding 1), so the as-built wording "profile removal" holds.
7. **Low, fix.** Add `tests/agent_wait.rs` cases for a wait across a channel archive (`channel_not_open`) and across a local purge or detach (its documented error), never a timeout.

## Own checks (no further findings)

- Wake tables cascade with their channel and binding on detach and purge; after a local trim they hold IDs and timestamps only, as the message stubs already do.
- `scripts/host_pilot.py` runs real hosts with `--version` only; `tests/exit_s09.rs` uses a disposable keyring under `dbus-run-session` and leaves no process behind.
- Every new agent path goes through `authorize_session` and `validate_session_context`; skills and wake configuration are refused inside a session.

Verdict: changes requested
