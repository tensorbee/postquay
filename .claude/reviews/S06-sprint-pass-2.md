# S06 sprint review, pass 2 (Claude)

Reviewed: `sprint/s06` at `df266d2` (`git diff s05..HEAD`), DeepSeek's pass 1, the S06 plans and rulings, and every F-033 to F-038 working review.

Scope is complete: F-033 to F-038 are done with as-built notes. I independently confirmed:
- server migrations 008 to 010 and local migration 10 are the only additions, and none was renumbered;
- the agent/operator IPC split refuses with `operator_forbidden` and `session_required` as documented;
- a late stand-down acknowledgement only sets `acknowledged_at` (src/server/coordination.rs);
- my own `python3 scripts/verify.py` at `df266d2` passed with 1064 tests and none failing, and both cross targets' strict Clippy passed.

The exit demonstration evidence in pass 1 (server_transfers, server_coordination, server_leave and tui_coordination) is accepted.

I agree with all seven pass 1 findings and re-rank one.

1. **Medium (pass 1 Low 2, raised): client-side lost-response recovery for transitions and leave does not work.**
   - **Cause:** the daemon mints a fresh operation UUID for every agent transition (src/service.rs `transition_apply_command`, `Uuid::new_v4()`), for the operator leave and for the F-038 operator `transition`. It returns the ID only on success, and on `WorkerFailure::Unavailable` it neither returns the ID nor checks the receipt.
   - **Scenario:** a commit response is dropped. The agent gets exit 4 with no ID for `agent receipt`. Re-running the same command sends a new operation ID, so it is not a replay: the server answers `stale_preview` with reason `consumed`.
   - **Effect:** the F-037 as-built claim "a lost response is recovered by replaying the identical request" and docs/agents.md "either party can settle a lost response with `agent receipt OPERATION_ID`" hold only at the server route, not through the client. No duplicate commit is possible.
   - **Fix:** on an unavailable or uncertain worker outcome, look up `GET /v1/operations/{id}` inside the deferred handler with the same operation ID, as `queue_reconcile` does. Report the committed receipt if one is found. Otherwise return `uncertain_outcome` (exit 7) carrying `operation_id`, so `agent receipt` can settle it. Apply this to the agent transition, the agent and operator leave, the F-038 operator transition, and the coordinator request, release and grant paths that also mint IDs. Cover it with a dropping-proxy test through the daemon for one transfer apply and one leave.
2. **Low (pass 1 Low 1): a held `stale_generation` draft can be re-queued before catch-up.** This is the root cause of the `tests/queue.rs::kill_during_and_before_a_send` flake, and it matches my own reading of `barrier_for` (src/messages.rs:1484) and `queue_resubmit_command`. Fix it in the product: carry `held_drafts.reason` into `ResubmitSource`, and refuse a held `stale_generation` draft with that barrier before any remote lookup (never rebase, S4-R3). Then the test is deterministic. Add a unit test that resubmits a stale-generation held draft while the local generation still equals the draft's.
3. **Low (pass 1 Low 3):** docs/agents.md says a departure answers `state:"committed"`; it answers `state:"left"` with the item revisions. Correct the docs.
4. **Low (pass 1 Low 4):** a leave apply naming an expired pending proposal returns `consent_required` and writes nothing, unlike the F-035 accept path. Make it consistent with docs/coordination.md: mark the proposal expired in the leave transaction, writing the one `proposal_closed` event and its receipts, and refuse with `proposal_closed` and `reason:"expired"`. Add a server_leave test.
5. **Low (pass 1 Low 5):** correct `.claude/plans/F-037-design.md` so `successor_revoked` is exit 6, as an erratum note.
6. **Low (pass 1 Low 6):** correct the F-037 and F-038 evidence wording in docs/hld/16-development-backlog.md: the test count, the lost-response replay, and the snapshot sweep attributed to the unit test.
7. **Low (pass 1 Low 7):** in tests/sync.rs the port is reserved and then released before `serve` binds it. Make the harness deterministic, for example by retrying the server start on `bind_failed` with a fresh port, or by using the existing support helper if one binds safely.

Residual gaps are as in pass 1:
- F-065 native macOS and Windows acceptance;
- the S5-O1 live pilot and off-host restore, run by the operator;
- S07 archive and restore, and persistent detach (F-039);
- S08 retention;
- the messages (channel_id, thread_id) index;
- stale-generation drafts are discard-only (S4-R3).

Verdict: changes requested
