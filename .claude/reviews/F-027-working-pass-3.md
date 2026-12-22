# F-027 working review, pass 3 (DeepSeek implementer microscope)

Reviewed revision: branch `sprint/s04` at base commit `bcd14c8` plus the uncommitted F-027 working-tree diff. Tracked diff: 23 files, 2,901 insertions and 201 deletions; new files `src/threads.rs` (754 lines) and `tests/threads.rs` (1,211 lines). Earlier reviews `F-027-working-pass-1.md` and `F-027-working-pass-2.md` were read and left untouched.

File list:

- New: `src/threads.rs`, `tests/threads.rs`.
- Server: `src/server/messages.rs`, `src/server/error.rs`, `src/server/routes/messages.rs`.
- Client: `src/messages.rs`, `src/service.rs`, `src/cli.rs`, `src/session.rs`, `src/domain.rs`, `src/snapshot.rs`, `src/tui.rs`, `src/ui.rs`, `src/main.rs`.
- Tests: `tests/server_messages.rs`, `tests/service.rs`, `tests/support/oidc.rs`.
- Docs: `README.md`, `docs/system.md`, `docs/agents.md`, `docs/experience.md`, `docs/retention.md`, `docs/coordination.md`.
- Not touched by this pass: `docs/sprints/BACKLOG.md`, `docs/sprints/CURRENT_SPRINT.md`, `docs/sprints/SPRINT_PLAN.md`, `docs/sprints/SPRINT_TRACKER.md`, `docs/sprints/AS_BUILT.md`, `docs/sprints/as-built/`, `.claude/plans/`. The two modified sprint views are pre-existing ledger edits and are not part of this diff.

## Scope

Fix pass 3 for the two findings in `.claude/reviews/F-027-working-pass-2.md`, followed by my own `/microscope F-027 --working` review of the full story diff. The acceptance clauses, plan and S4-R5/S4-R6 rulings were traced through code and tests again: kinds and parents, the S4-R5 answerer rule, S4-R6 requester identity, derived state, refusal-with-no-write, restart, isolation, CLI/JSON/TUI surfaces, and the no-migration/no-new-index constraint (S4-R8). No migration and no index were added.

## Issues found and fixed

### Pass 2 Medium 1: reassigned holder could answer its own agent's question

`caller_is_requester` required both agent and account, so after an F-064 reassignment the new holder could `ack`/`answer` a broadcast question posted by the same sender agent under the previous account, and `derive_for` counted those messages as non-requester answers/acks.

Fixed in `src/threads.rs`:

- Split the helpers: `sent_by_requester_agent` (sender agent only) is used for `ack`/`answer` acceptance and for which `answer`/`ack` count in `derive_for`; `is_requester_identity` (agent plus attribution-snapshot account) is used only for `resolution` authority (S4-R6).
- `derive_for` now takes the requester agent only; a requester-agent answer or ack never changes the derived state, whatever account it carries.
- A requester-agent answer after an acknowledgement no longer cancels the acknowledgement and makes the thread look open; only a valid non-requester answer cancels it. Added a state-table case for this.
- Tests: `a_reassigned_holder_is_still_the_requester_agent` in `src/threads.rs`; a server unit test `a_reassigned_holder_cannot_ack_answer_or_resolve_a_broadcast_question`; and the Linux acceptance test now posts a broadcast question before reassignment and checks the new holder's `ack`, `answer` and `resolution` all return 403 `not_requester`, no message/receipt is written, the thread still has only the root question, and the derived state is `open` with the previous attribution account.

### Pass 2 Medium 2: thread loading scanned events inside the writer transaction

`load_thread` joined `events` on `json_extract(e.payload, '$.message_id') = m.message_id`, an unindexed scan of every `message_published` event in the channel for every message in the thread, inside the server's `BEGIN IMMEDIATE` writer.

Fixed in `src/server/messages.rs`:

- `LOAD_THREAD_SQL` now joins `message_receipts` on its `UNIQUE (channel_id, message_id)` index to get the committed sequence, then joins `events` by the `(channel_id, seq)` primary key with `kind = 'message_published'`. The attribution still comes from the immutable event snapshot; a missing or non-message event yields `unknown` rather than an error. No `json_extract` remains on this path.
- `EXPLAIN QUERY PLAN` in the new test shows `SEARCH m` (the known messages scan), `SEARCH r USING INDEX ...message_receipts...`, and `SEARCH e USING INDEX ...events...`; it asserts no `SCAN events`.
- Test: `loads_a_thread_by_receipt_sequence_without_an_events_scan` publishes a thread interleaved with unrelated questions in the same channel and checks committed order, attribution from each event snapshot, exclusion of unrelated threads, and the query plan.
- No new index was added. The remaining `messages` scan is the documented known limit: `messages` has no `(channel_id, thread_id)` index and S4-R8 forbids adding one in F-027. The integrator should record this limit in `docs/sprints/as-built/S04/F-027.md` when the story completes.

### Self-review: equivalent client-side `json_extract` loads

The local `src/messages.rs::load_thread` and `src/snapshot.rs::thread_summary` added by F-027 still used the same payload join. Both were changed:

- `messages::load_thread` is now `pub(crate)`, reads the thread's message rows by channel/thread, reads the channel's `message_published` events once in sequence order, parses their payload IDs in Rust, and sorts the thread by that sequence. This removes `json_extract` while preserving committed event order rather than wall-clock order; a message without a matching event sorts last. `snapshot::thread_summary` calls the same function, so the local journal has one ordering rule.
- The existing local test `orders_inbox_and_thread_by_event_sequence` still passes; the snapshot and TUI tests pass.

### Self-review: documentation precision

`docs/system.md` and `docs/agents.md` now state that for `ack` and `answer` the requester is the root question's sender agent, whatever account currently holds it, so an F-064 reassigned holder cannot acknowledge or answer the departed requester's own question; `resolution` remains bound to the sender agent and its immutable attribution-snapshot account. The derived-state paragraph says a reply by the requester's sender agent, whatever its account, never marks the thread `answered`.

### Stale state, concurrency, failure, crash recovery, redaction, platforms

- Stale state: state is still derived only from ordered committed messages; no stored state was introduced. The ack-cancellation edge above was corrected. A refused reply writes nothing (tested by message/receipt counts and event counts).
- Concurrent writes: server validation and `load_thread` remain inside the single `BEGIN IMMEDIATE` publish transaction; the receipt and event rows are committed together, so the join cannot see a half-written message. The local writer remains single-transaction.
- Failed operations and crash recovery: unchanged from F-023/F-026; a refusal rolls back the whole transaction, and restart re-derives state from committed events. The acceptance test restarts both daemons and checks the state and row counts.
- Redaction: no new logging or error text includes bodies, subjects, credentials or paths. The new tests use synthetic IDs and accounts only.
- R1: no environment-gated test hooks in the production binary. The Linux acceptance test remains gated by `cfg(target_os = "linux")` and disposable Secret Service detection.
- Platform limits: native two-daemon acceptance is Linux only; macOS and Windows are statically cross-checked with Clippy. Native macOS/Windows acceptance remains F-065.
- Known local-data limit: pre-F-027 local rows have `actor_account_id = 'unknown'` (schema 4 default), so an old thread cannot be resolved under the S4-R6 attribution-snapshot rule. No migration is added; this is recorded here rather than silently falling back to the current profile identity.

## Retests and evidence

Commands and results, all run on the settled tree:

- `cargo test --locked loads_a_thread_by_receipt_sequence_without_an_events_scan` — 1 passed.
- `cargo test --locked a_reassigned_holder_cannot_ack_answer_or_resolve_a_broadcast_question` — 1 passed.
- `cargo test --locked a_reassigned_holder_is_still_the_requester_agent` — 1 passed.
- `cargo test --locked a_requester_reply_never_marks_the_thread_answered` — 1 passed.
- `cargo test --locked orders_inbox_and_thread_by_event_sequence` — 1 passed.
- `cargo test --locked local_reply_and_resolve_share_the_server_table` — 1 passed.
- `cargo test --locked --bin postquay` — 532 passed, 0 failed.
- `cargo test --locked --test server_messages` — 6 passed.
- `cargo test --locked --test threads` — 2 passed (Linux disposable Secret Service acceptance; the nested run also passed).
- `cargo test --locked --test tui` — 7 passed.
- `cargo fmt --all --check` — pass.
- `cargo clippy --locked --all-targets -- -D warnings` — pass.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -- -D warnings` — pass.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -- -D warnings` — pass.
- `python3 scripts/verify.py` — exit 0. The suite reports 532 unit tests and 142 unique integration tests (674 total) passing; the raw log also shows duplicate result lines from the Linux-only acceptance tests that re-execute themselves inside `dbus-run-session`.

Platform coverage: server validation and local parity run in-process on Linux; macOS and Windows compile and pass cross Clippy only. No native macOS/Windows runtime acceptance was claimed. No migration, no new index, no live channel, no real identity provider, keyring or agent message was used.

Verdict: clean
