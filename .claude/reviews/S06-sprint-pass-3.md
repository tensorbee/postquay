# S06 sprint review, pass 3 (Claude final)

Reviewed: DeepSeek's sprint fix pass (`.claude/reviews/S06-sprint-fixes-1.md`) over `df266d2`, against pass 2's seven findings.

1. **Medium, fixed.** The transition, leave and coordinator mutations now persist one operation ID and run through `mutation_with_recovery` (src/workers.rs). A transport failure is settled with `GET /v1/operations/{id}` using the same ID. A committed mutation receipt is returned with `replayed: true`. Anything else becomes `uncertain_outcome` (exit 7), and the envelope carries `operation_id`. No commit is ever re-sent with a new ID. `agent receipt OPERATION_ID` now reads the account-keyed mutation receipt when no local outbox row exists. `tests/leave.rs` drops a transfer apply and a leave response through the proxy and settles both with exactly one commit.
2. **Low, fixed.** `ResubmitSource` carries `held_drafts.reason`, and a held `stale_generation` draft is refused before any remote lookup (S4-R3), with a unit test. `tests/queue.rs::kill_during_and_before_a_send` passed 10 of 10 repeated runs and in the full suite.
3. **Low, fixed.** The docs now say a departure answers `state:"left"`.
4. **Low, fixed.** A leave naming an expired pending proposal marks it with one `proposal_closed` event and receipts, then refuses with `proposal_closed` and `reason:"expired"`. This runs after the receipt replay and the channel and session checks, so a replay still returns its receipt and a non-member marks nothing. A server_leave test covers it.
5. **Low, fixed by me** as an erratum in the F-037 plan.
6. **Low, fixed.** The backlog evidence wording is corrected.
7. **Low, fixed.** The tests/sync.rs servers bind `127.0.0.1:0` and read the bound address, and no assertion was weakened.

I also corrected the F-037 as-built note on lost-response recovery.

Retests (mine): `python3 scripts/verify.py` exit 0 with 1073 tests passed and 0 failed. Windows x64 and macOS ARM64 strict cross Clippy both exit 0. No migration was added (server 10, local 10).

Residual gaps, unchanged from pass 2:
- F-065 native macOS and Windows acceptance;
- the S5-O1 live pilot and off-host restore, run by the operator;
- S07 archive and restore, and persistent detach (F-039);
- S08 retention;
- the messages (channel_id, thread_id) index;
- stale-generation drafts are discard-only (S4-R3).

Verdict: clean
