# F-027 working review, pass 4 (Claude microscope)

Scope: DeepSeek fix pass 3 against the pass 2 findings.

## Pass 2 findings

1. **Medium, the requester's agent could answer after a reassignment. Fixed.**
   - `sent_by_requester_agent` matches on the agent only. It now governs `ack` and `answer` acceptance and decides which messages count in `derive_for` and in the resolution "answered" check.
   - `is_requester_identity`, which matches agent and account, governs only `resolution` authority (S4-R6).
   - Tests now cover a reassignment on a broadcast question.
2. **Medium, unindexed thread load in the writer. Fixed.** `LOAD_THREAD_SQL` reads the sequence through `message_receipts` with its unique `(channel_id, message_id)` key, and the attribution through the `events` key `(channel_id, seq)`. There is no `json_extract` on this path.

## Residual (accepted)

- **Thread scan:** `messages` has no `(channel_id, thread_id)` index, so a thread load scans that channel's messages. Adding the index needs a migration, which S4-R8 rules out for F-027.
- **Local queries:** two `json_extract` joins remain in `src/messages.rs`. They predate F-027, and both are local journal queries.

## Checks I re-ran

- `python3 scripts/verify.py`: exit 0, 682 test result lines passed, 0 failed.
- Strict Clippy for Windows x86_64 and macOS aarch64, with the Zig wrappers: pass.

Verdict: clean
