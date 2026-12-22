# F-027 working review, pass 2 (Claude microscope)

Scope: DeepSeek pass 1. The diff has 23 files: 2,644 lines added and 201 removed. It adds `src/threads.rs` and `tests/threads.rs`. I read the shared rule module `src/threads.rs`, the server publish path in `src/server/messages.rs`, and the deviations listed in pass 1.

The pass 1 deviations are accepted:
- The status marker is stored in the bounded `subject` column, because F-027 has no migration (S4-R8).
- `invalid_kind` is used only for unknown kinds.
- The test issuer's `set_next_subject` is a test-only helper.

## Findings

### Medium 1: after a reassignment, the requester's agent can answer its own question

`caller_is_requester` and `sender_is_requester` require both the agent and the account to match. That is correct for `resolution` (S4-R6). But `validate_reply` also uses it to refuse `ack` and `answer`, and `derive_for` uses it to decide which answers count.

S4-R5 says: "`ack` and `answer` come only from a thread participant other than the requester", and "A requester's reply can never mark their own thread answered".

After an F-064 reassignment, the new holder posts as the root question's sender agent, from a different account. On a broadcast question, the one with no recipient, that holder can:
- `answer` the question;
- `ack` it;
- move the thread to `answered`.

The question is then answered by the agent that asked it, which is exactly the case S4-R5 forbids. It also lets the new holder (who cannot resolve, per S4-R6) leave the thread looking answered, so the departed requester's question is no longer clearly waiting for review.

Required fix:
- For `ack` and `answer` acceptance, and for which `answer` and `ack` count in `derive_for`, a message is "by the requester" when **its sender agent equals the root sender agent**, whatever the account.
- Keep the agent-and-account match **only** for `resolution` authority (S4-R6).
- Split the helpers to make this clear, for example `sent_by_requester_agent` and `is_requester_identity`.
- **Test:** add a reassignment case, in the shared rule test and in `tests/threads.rs` if the harness allows it. On a broadcast question, after reassignment, the new holder's `answer` and `ack` are refused with `not_requester`. The state stays `open`, and the new holder still cannot resolve.

### Medium 2: thread loading scans the channel's events inside the writer transaction

`load_thread` joins `events` on `json_extract(e.payload, '$.message_id') = m.message_id`. That join cannot use an index. The only events index is `(channel_id, kind)`, so for each message in the thread SQLite scans every `message_published` event in the channel. It does this on every reply, inside the single `BEGIN IMMEDIATE` writer. The cost is thread size × channel events, which stalls every writer on a busy channel.

Required fix:
- Get the sequence through `message_receipts`, which has `UNIQUE (channel_id, message_id)`, so the lookup is indexed.
- Then read the attribution from `events` by its key `(channel_id, seq)`. Check that the key exists; if it does not, use the indexed `(channel_id, kind)` plus a `seq` equality.
- Remove `json_extract` from this path, and from any equivalent client-side or listing query that F-027 added. The `accept_held` query that F-026 left in `src/messages.rs` is local and outside this scope.
- `messages` has no `(channel_id, thread_id)` index, and adding one would need a migration, which F-027 must not add. Record the remaining thread scan as a known limit in the as-built notes. Do not add an index.
- **Test:** a unit test that loads a thread after unrelated messages in the same channel and checks that the order and attribution are correct. If practical, assert from `EXPLAIN QUERY PLAN` that there is no full `events` scan.

## Checks I re-ran

None yet. I will rerun verify and cross Clippy on the fix pass.

Verdict: changes requested
