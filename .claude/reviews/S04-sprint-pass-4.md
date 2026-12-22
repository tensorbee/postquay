# S04 sprint review, pass 4 (Claude)

Scope: the integrated sprint/s04, from `s03` to HEAD, plus the sprint-review fix pass (DeepSeek, `S04-sprint-pass-3.md`) applied to the pass 2 disposition.

## Pass 2 items

1. **Replay wording on reassignment. Fixed.** docs/system.md and docs/digitalocean.md now separate recipient reassignment, where the receipt survives, from sender reassignment. After a sender reassignment, the old account gets 404, a non-consented uncertain row settles as `not_committed`, and the new holder owns the message.
2. **Hint generation. Deferred to S07 and documented.** docs/system.md says the client notices a generation change on its next fetch or 409.
3. **`cursor_expired` exit code. Fixed.** It now exits 4 (src/cli.rs), and `maps_documented_service_exit_codes` covers it.
4. **Duplicate `message_id`. Fixed.** Inside the IMMEDIATE writer, after the receipt lookup, a scoped existence check returns 409 `operation_conflict`, which is non-retryable. The unit test `a_duplicate_message_id_under_a_new_operation_id_is_a_stable_conflict` shows that nothing is written and the original receipt still answers.
5. **F-026 as-built. Fixed** in pass 2.
6. **Exit test exactness. Fixed.** In tests/threads.rs, each daemon's inbox holds exactly three rows with distinct message IDs, and together the two inboxes cover all six thread messages exactly once.

## Sprint state

- **Stories:** F-023 to F-027 are all done, with as-built files and story reviews whose final passes are clean.
- **Migrations:** server 006; local 5, 6 and 7, as fixed by S4-R8. None was renumbered.
- **Exit demonstration:** "Disconnect after commit and reconnect from two devices. Each sees the right thread exactly once in its inbox." This is shown by the real-binary tests `tests/threads.rs` (two daemons, restarts, exact inbox), `tests/sync.rs`, `tests/queue.rs`, `tests/server_messages.rs` (dropped response through the proxy) and `tests/server_stream.rs`.

## Checks I re-ran

- `python3 scripts/verify.py`: exit 0, 683 test result lines passed, 0 failed.
- Strict Clippy for Windows x86_64 and macOS aarch64, with the Zig wrappers: pass.

## Residual gaps (accepted)

- **F-065:** native macOS and Windows acceptance.
- **S07:** archive, restore, generation fencing and use of the hint generation.
- **S08:** retention and the cursor floor.
- **Thread index:** loading a thread needs a `(channel_id, thread_id)` index, which requires a migration.
- **Sender reassignment:** no test covers it yet; the behaviour is documented.
- **Held drafts:** a held draft at a stale generation can only be discarded. This is an accepted decision.

Verdict: clean
