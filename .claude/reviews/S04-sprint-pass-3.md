# S04 sprint review, pass 3 (DeepSeek fix pass)

Reviewed: the working tree on `sprint/s04` at `970b2ef` plus the pass-3 fix diff. Read `.claude/reviews/S04-sprint-pass-1.md`, `.claude/reviews/S04-sprint-pass-2.md`, `.claude/plans/S04-design-rulings.md`, `CLAUDE.md`, `.claude/WORKFLOW.md` and every changed file. Disposition item 5 was already fixed by the coordinator in `docs/sprints/as-built/S04/F-026.md`; that pre-existing edit was left untouched. No git write, workflow state transition, sub-agent, migration, new index or new dependency was used. All data is synthetic and disposable; no live channel, deployment, identity provider, keyring or real agent message was contacted.

## Fixes

1. **Replay wording for recipient versus sender reassignment** — `docs/system.md:109`, `docs/digitalocean.md:96`. Both now say a byte-identical replay survives a *recipient* rename or reassignment, or a generation change. After a *sender-agent* reassignment the receipt moves to the new holder, the old account's lookup returns the uniform 404, a non-consented uncertain row settles as `failed` with `not_committed` even though the message committed, and the new holder owns it. The wording now matches the tested recipient case (`src/server/messages.rs:1509-1594`) and the account-scoped receipt join (`src/server/messages.rs:491-511`).

2. **Hint generation not yet consumed** — `docs/system.md:106`. One sentence added to the F-025 stream description: the hint generation is carried but not yet consumed, the client notices a generation change on its next fetch or a 409, and S07 owns archive/restore generation fencing. This matches `src/sync.rs:197`, `:344-367` and `:421-424`, and the discarded value at `src/service.rs:4446`.

3. **`cursor_expired` exits 4** — `src/cli.rs:1432` adds it to the exit-4 arm; the exit-code table test asserts it at `src/cli.rs:1843`. This now matches `src/domain.rs:538` and `docs/agents.md:60`. Focused check `cargo test --locked maps_documented_service_exit_codes` — 1 passed, 532 filtered in the unit binary; it failed with 2 before the fix.

4. **Duplicate `message_id` under a different operation ID is 409, not 500** — `src/server/messages.rs:295-312`. After the receipt lookup misses, one scoped `EXISTS` on `messages(channel_id, message_id)` detects a committed row with that message ID and returns `AuthError::OperationConflict` (409, non-retryable) before the lifecycle checks; nothing is written. The writer is sequential, so this lookup inside the `BEGIN IMMEDIATE` transaction is authoritative and the insert's primary-key failure is never reached. `src/server/error.rs:280` broadens the description to "operation ID or message ID conflicts" so a fresh operation ID is not described as a reused one. The situation is documented at `docs/system.md:109` and `docs/digitalocean.md:96`. Unit test `a_duplicate_message_id_under_a_new_operation_id_is_a_stable_conflict` (`src/server/messages.rs:1597`) asserts the conflict, status 409, non-retryability, unchanged `(messages, events, receipts) = (1, 4, 1)` and an intact original receipt. It failed with `Internal` before the fix and passes now.

5. **F-026 as-built payload lifetime** — already fixed by the coordinator; not touched.

6. **Inbox exactness in the two-daemon exit test** — `tests/threads.rs:797-801` captures the resolution message ID; `:820-899` replaces "one or more" with exact assertions. Each daemon's inbox thread rows must be exactly 3, no message ID may repeat inside one inbox, and the union of both inboxes must equal the six distinct thread message IDs. The inbox is recipient-scoped (`src/messages.rs:1592-1611`), so three rows per side is the exact count: A holds ack, answer and second answer; B holds question, clarification and resolution. `cargo test --locked --test threads` — 2 passed, 0 failed.

## Checks

- `cargo fmt --check` — exit 0.
- `cargo clippy --locked --all-targets -- -D warnings` — exit 0.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -- -D warnings` — exit 0.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -- -D warnings` — exit 0. Both cross runs are static checks only.
- `cargo test --locked` — 683 passed, 0 failed, 0 ignored across 28 `test result: ok` lines: 532 unit tests plus the integration targets (prior 682 plus the one new unit test). The threads target re-executes its two acceptance tests under the disposable Secret Service, server and two daemons.
- `python3 scripts/verify.py` — exit 0. The workflow check reports S04 with 5 stories, 29 done and no ready queue; 22 skills are in sync; 10 workflow unit tests passed; 5 Python tests passed with 1 skipped; formatting, strict Clippy, locked build, the full test suite and the diff checks passed.
- Focused runs: `maps_documented_service_exit_codes` 1 passed; `a_duplicate_message_id_under_a_new_operation_id_is_a_stable_conflict` 1 passed; `--test threads` 2 passed.

## Residual gaps

- A sender-agent reassignment still has no end-to-end test; the corrected prose states the consequence the account-scoped receipt route already implements, and pass 1 records this gap.
- The unused hint generation remains S07's work; only the documentation note was added here.
- Native macOS and Windows server, keyring, browser, PTY, TUI and socket acceptance remains F-065. No live deployment, TLS/Caddy, backup/restore drill, PostgreSQL, real identity provider, real keyring or real agent message was exercised.

Verdict: clean
