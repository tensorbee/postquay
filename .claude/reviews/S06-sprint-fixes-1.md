# S06 sprint review fixes, working review 1 (DeepSeek microscope)

Reviewed: the working tree on `sprint/s06` over `df266d2` (13 tracked files changed, 1031 insertions, 51 deletions), against the binding pass-2 findings 1, 2, 3, 4, 6 and 7 in `.claude/reviews/S06-sprint-pass-2.md`, S4-R1 and S4-R3, and the F-037 and F-038 acceptance evidence. No sub-agent, git write or workflow transition was used; no ledger, plan or as-built file was changed by this pass. Finding 5 (the `.claude/plans/F-037-design.md` exit-code erratum) is the integrator's change and was present before this pass; it is not part of this diff and was not touched.

## Findings and fixes

1. **Medium — lost transition/leave/coordinator response (pass 2 finding 1). Fixed.**
   - `src/workers.rs:2511` adds `settle_mutation`, which reads `GET /v1/operations/{operation_id}` with the *same* operation ID and returns the stored mutation `result` with `replayed: true` only when the answer carries a `result` object; a missing, non-200 or message receipt leaves `WorkerFailure::Uncertain`. `src/workers.rs:2543` adds `mutation_with_recovery`, which reconciles only `Unavailable` and `Uncertain` and keeps an answered refusal's own code.
   - Applied to every minted-ID mutation path: `transition_apply` (`src/workers.rs:2718`), coordinator request/release/acknowledge (`:2639`), grant (`:2672`) and policy (`:1788`). Duty create/override keep caller-supplied IDs and were correctly left alone.
   - `src/service.rs:1943` stores the operation ID in `DeferredKind::CoordinatorTransition`, every constructor populates it, and both the `CoordinatorTransition` and `TransitionApply` deferred handlers map `WorkerFailure::Uncertain` to `ErrorBody::uncertain_outcome().with_operation_id(...)` (`src/service.rs:9766`, `:9882`), so exit 7 carries the ID. `src/domain.rs:53` adds `operation_id` to `ErrorBody`, `:67` adds `with_operation_id`, and `Envelope::to_json` emits it only when present.
   - `agent receipt` now settles a mutation receipt: `src/service.rs:5436` falls back to `submit_mutation_receipt` (`:10535`) only on `unknown_receipt` for a remote profile channel, using the bounded `FetchReceipt` worker call; local channels and unknown IDs keep their existing behaviour.
   - No duplicate commit is possible: the lookup reuses the persisted ID and never re-sends the mutation. `src/workers.rs` unit tests prove the found-receipt path (`replayed:true`, one apply, one fetch, same ID) and the 404 path (`Uncertain`) for both a transition and a coordinator request. `tests/leave.rs:886` proves it end to end through the daemon with a dropping proxy: a transfer apply whose commit response and receipt lookup are both lost exits 7 `uncertain_outcome` carrying `operation_id`, exactly one proposal and one receipt commit, and `agent receipt` returns `kind:"proposal"` and `result.state:"pending"`; a leave whose response is lost is settled from its own receipt with `state:"left"` and `replayed:true`, exactly one `member_left` event and the membership revoked.

2. **Low — held `stale_generation` draft re-queued before catch-up (pass 2 finding 2). Fixed.**
   - `src/messages.rs:1924` carries `held_drafts.reason` into `ResubmitSource` (`:1961`), and `src/service.rs:6349` refuses a held `stale_generation` draft with that barrier before `worker_profile` or any remote lookup, so a stale draft is never rebased (S4-R3).
   - `src/service.rs:15074` inserts a held `stale_generation` draft at the current local generation and asserts the resubmit returns `stale_generation` (exit 6) with the draft still held and no outbox row. With the refusal disabled the test fails with `reauth_required` from the worker, proving the lookup was reached; with it, the barrier wins. `tests/queue.rs` scenario C is therefore deterministic.

3. **Low — `docs/agents.md` said a departure answers `state:"committed"` (pass 2 finding 3). Fixed.** `docs/agents.md:74` now says `state:"left"` with `revisions:{work,duties,coordinator}`, `event_id`, `handover_ref`, the successor, counts and coordinator disposition, and `replayed:true` on an identical replay, matching `src/server/transitions.rs:2669` and every leave assertion. The error-envelope sentence and the `receipt` row also document `operation_id` and mutation receipts.

4. **Low — a leave naming an expired proposal was `consent_required` and wrote nothing (pass 2 finding 4). Fixed.** `src/server/transitions.rs:3086` mirrors the F-035 accept path: for `ACTION_LEAVE` with a named pending/approved proposal past its expiry it calls `mark_expired` in the same transaction (one `proposal_closed` event, one receipt per active party), commits, publishes the hint, then returns `AuthError::ProposalClosed { reason: "expired" }`. No write precedes this block, so committing here is safe. `tests/server_leave.rs:1155` expires the proposal with a synthetic `expires_at`, asserts 409 `proposal_closed` with `reason:"expired"`, state `expired`, exactly one `proposal_closed` event, two receipts, unchanged work/duty rows, an active membership and no `member_left`; with the block disabled the test fails with `consent_required`. `docs/coordination.md` and `docs/system.md` state the behaviour.

5. **Low — F-037/F-038 backlog evidence (pass 2 finding 6). Fixed.** `docs/hld/16-development-backlog.md:261` now records 13 `tests/server_leave.rs` tests (the 12 at `df266d2` plus the expired-proposal test), names the lost-response replay and the dropping-proxy daemon test, and `:269` attributes the snapshot redaction sweep to the `src/snapshot.rs` unit test while the PTY test sweeps only its captured output for invitation secrets and tokens.

6. **Low — `tests/sync.rs` reserved then released a port before `serve` bound it (pass 2 finding 7). Fixed.** Both acceptance tests configure `listen = "127.0.0.1:0"` and read the bound address from the readiness line; the proxy test binds its listener first, reads the ephemeral port for the public origin, and hands the same listener to `DroppingProxy::from_listener` (`tests/support/proxy.rs:60`). `free_port` is removed. No assertion was weakened; the origin used for login is the bound address and invitation redemption stays raw HTTP.

## Residual observations

- **Low, accepted.** When both the leave commit response and its receipt lookup are lost, the daemon reports exit 7 and does not run the local bulk hold, because it cannot know the server committed. The next catch-up reconciles the revoked membership and holds the rows with `membership_revoked`; `agent receipt` settles the receipt without writing the journal. This is inherent to an uncertain outcome and does not contradict F-037's "after a committed departure" wording.
- **Low, accepted.** A definitive 4xx refusal whose response is lost is reported as exit 7 `uncertain_outcome` rather than its refusal code, because the client cannot distinguish a lost refusal from a lost commit without the answer. This is the pass-2 requirement and matches S4-R1.
- **Low, accepted.** `settle_mutation` rejects a 200 message receipt for a mutation ID as uncertain; operation IDs are unique per mutation, so this only guards a misused ID.
- **Not changed.** Finding 5 belongs to the integrator; the F-037 plan erratum is already in the working tree.
- **Not changed.** The server schema stays 10 and the local schema stays 10; no migration, route or command was added (S6-R1).

## Checks run

- `cargo fmt --check` → exit 0.
- `cargo clippy --locked --all-targets -- -D warnings` → exit 0.
- `python3 scripts/verify.py` → exit 0; cargo suites all passed (1059 distinct tests, including 8 new), Python `scripts` and `tests` OK (3 skipped), `git diff --check` clean.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -- -D warnings` → exit 0.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -- -D warnings` → exit 0.

Verdict: clean
