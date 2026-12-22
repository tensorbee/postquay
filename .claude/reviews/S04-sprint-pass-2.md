# S04 sprint review, pass 2 (Claude)

Scope: the integrated sprint/s04, from `s03` to `970b2ef`, with DeepSeek's pass 1 (`S04-sprint-pass-1.md`, clean, six Low findings).

I checked DeepSeek's evidence:
- **Scope:** F-023 to F-027 are all done, with as-built files.
- **Compatibility:** the migrations follow S4-R8 (server 006; local 5, 6 and 7).
- **Exit demonstration:** the real-binary runs are `tests/threads.rs`, `tests/sync.rs`, `tests/queue.rs`, `tests/server_stream.rs` and `tests/server_messages.rs`.
- **Verify:** 682 passed and 0 failed, and cross Clippy passes. These match my own runs on each story's final commit.

## Interactions I checked myself

- **F-026 replay vs F-027 rules.** A queued reply whose thread was resolved meanwhile is refused on replay with `thread_resolved`. `queue_reconcile` maps it to `QueueOutcome::Failed`, and `mark_state` clears the payload on `failed` (src/messages.rs:630). There is no retry loop and no leftover content.
- **F-025 pause vs F-026 background reconciliation.** A 1008 pause sets the profile to `reauth_required`, and `background_queue_reconcile` skips such profiles until re-login. A 4001 expiry does not pause the profile, so reconciliation continues.
- **F-026 barriers vs F-024 generation.** `stale_generation` is read from the channel generation the journal last observed. Barred consented rows are held before submission.

## Disposition of the pass 1 findings

1. **Low 1, replay wording on sender reassignment: fix.** In docs/system.md and docs/digitalocean.md, state that a receipt survives a **recipient** reassignment. After a **sender** reassignment, the old account's receipt lookup returns 404, so a non-consented uncertain row settles as `not_committed` even though the message committed. The new holder owns it.
2. **Low 2, hint generation unused: defer to S07** (archive and generation fencing). Add a one-line note to docs/system.md saying the client notices a generation change on its next fetch or 409.
3. **Low 3, `cursor_expired` exit code: fix.** Map it to exit 4 in src/cli.rs, matching src/domain.rs and docs/agents.md, and add it to the exit-code table test.
4. **Low 4, duplicate `message_id` returns 500: fix.** In the server publish path, map the `messages` primary-key conflict under a different operation ID to 409 `operation_conflict`, a documented, non-retryable error, instead of `internal_error`. Add a unit test.
5. **Low 5, F-026 as-built: fixed by me.** The payload is kept while a row is queued, uncertain or held, and cleared on accept, fail or resubmit.
6. **Low 6, exit test inbox exactness: fix.** In tests/threads.rs, assert that each daemon's inbox holds exactly one row per distinct thread message ID, not "one or more".

Verdict: changes requested
