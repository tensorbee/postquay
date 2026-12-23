# F-033 working review, pass 3 (DeepSeek fix pass)

Reviewed: the working tree on `sprint/s06` over `cc47181`, after the pass-2 fix hunks. This pass changed `src/server/claims.rs`, `src/server/messages.rs`, `src/claims.rs`, `tests/server_claims.rs`, `README.md`, `docs/system.md`, `docs/agents.md`, `docs/coordination.md` and `docs/hld/16-development-backlog.md`. The tracked diff over `cc47181` is 33 files plus the eight story files added in pass 1 (`src/claims.rs`, `src/schema_010.sql`, `src/server/claims.rs`, `src/server/routes/claims.rs`, `src/server/schema/008_claims.sql`, `src/server/work.rs`, `tests/server_claims.rs`, `tests/claims.rs`). `docs/sprints/BACKLOG.md`, `CURRENT_SPRINT.md`, `SPRINT_PLAN.md`, `SPRINT_TRACKER.md`, `AS_BUILT.md`, `docs/sprints/as-built/` and `.claude/plans/` were not edited by this pass; `docs/sprints/as-built/S06/F-033.md` remains the integrator's.

Scope: every F-033 acceptance clause and S6-R1 to S6-R5 after the pass-2 findings, with a full re-trace of stale state, concurrent writes, failed operations, crash recovery, redaction and unsupported platforms. Failing tests were written first for each pass-2 finding and reproduced before the fix.

## Findings from pass 2, fixed

1. **High: an interrupted effect was held only if its holder came back to report it.** The server blocked a new claim only on `phase = 'uncertain'`; a holder that recorded `intent` or `started` and then crashed, lost its device, or whose lease expired or was released left the row at `intent`/`started`, so the next device could claim and repeat the external action. The pass-1 known limit (an expired-lease effect unresolvable) was the same defect.
   Fix: new public helper `src/server/claims.rs::promote_effects_on_lease_end(&Connection, channel_id, lease_id, now_text)` promotes a lease's `intent` and `started` effects to `uncertain` in the same transaction that marks the lease expired, released, superseded or revoked; `completed` rows are untouched. It is called from every site that takes a lease out of `active`: the lazy expiry in `claim()` (both the input message and every other message in the thread), `renew()`, `release()` (released and expired), `record_effect()` and the publish path in `src/server/messages.rs` (named lease and no-lease lazy expiry). F-036 (supersede) and F-037 (revoke) can call the same public helper after their state change. A second helper, `promote_abandoned_effects`, runs before the hold check in `claim()` for the claimed message and the thread root: it promotes any `intent`/`started` effect whose backing lease is no longer `active`-and-unexpired, which covers rows written before the rule. Because a refused claim would otherwise roll the promotion back, the `effect_uncertain` refusal commits the lazy expiry and promotion before returning, so the row is resolvable by the recorder or an admin (the refusal still grants no lease and consumes no fencing number).
   Tests: `src/server/claims.rs::a_started_effect_on_a_released_lease_holds_the_work`, `an_intent_on_an_expired_lease_holds_the_work`, `a_started_effect_on_an_expired_lease_holds_the_work` (advance the injected clock, assert the persisted phase and lease state, resolve with `not_started` and assert fencing 2); `tests/server_claims.rs::a_released_started_effect_holds_and_a_no_lease_reply_needs_the_holding_session` proves the same end to end. The local projection now also promotes on lease end: `src/claims.rs::set_state` marks that lease's unresolved `intent`/`started` effects `uncertain`, with `src/claims.rs::a_terminal_lease_promotes_its_interrupted_effect`; a crash between the two statements is recovered by `mark_interrupted_uncertain` on the next start.

2. **Medium: a claim on a later message ignored an active claim on the thread root (S6-R4).** `claim()` checked only `input.message_id`, so on a broadcast thread a second member or another session could claim a later clarification while the root was held, then reply naming its own lease.
   Fix: `claim()` now reads every active claim in the thread (joined through `messages.thread_id`) in one transaction. An expired row is marked and its effects promoted; an active claim on the claimed message is idempotent only for the same agent and session; an active claim on any other message in the thread is `claim_held` for a different agent or session, and the same session may claim another message as the one execution holder. The root-to-later and later-to-root directions are both covered.
   Tests: `a_claim_on_another_message_in_the_thread_is_refused_while_held` and `a_claim_on_the_root_is_refused_while_another_session_holds_a_later_message`.

3. **Medium: a no-lease reply bypassed another session's claim for the same agent.** The no-lease path in `src/server/messages.rs` allowed any reply when `holder == agent_id`, so the losing device of the acceptance race could reply without naming a lease.
   Fix: an `ack`, `answer` or `clarification` without a named lease is accepted only when the active claim's holder agent and session both match the caller; otherwise it is `409 claim_held {holder_agent_id, expires_at}`. The lazy expiry in that path now also promotes the expired lease's effects. `resolution` is still never refused by `claim_held`, and a named lease is still fencing-checked.
   Tests: `src/server/messages.rs::a_reply_without_a_lease_requires_the_claim_holding_session` (second device of the same agent refused, holding session accepted) and the integration check in `tests/server_claims.rs::a_released_started_effect_holds_and_a_no_lease_reply_needs_the_holding_session`.

## Additional issues found and fixed in this pass

4. **Medium: the promotion could be rolled back with the refusal.** Marking an expired claim and promoting its effects inside the `claim()` transaction and then returning `effect_uncertain` rolled the promotion back, so `effect resolve` stayed `409 invalid_effect_state` and the work was permanently stuck. The `effect_uncertain` path now commits the housekeeping first. `renew`, `record_effect` and the publish named-lease path already committed their lazy expiry before returning an error; they now promote in the same commit.
5. **Low: the local projection did not hold work after a lease ended during a run.** Only `mark_interrupted_uncertain` on start promoted interrupted intents. `src/claims.rs::set_state` now promotes the ended lease's effects, so a failed renewal or a release applies the local hold immediately.
6. **Low: docs still described the removed limit.** `docs/system.md` § Agent handling, `docs/coordination.md` § Three separate choices and handover step 6, `docs/agents.md` and `README.md` now state the lease-end promotion, the thread-wide claim and the session rule; the pass-1 "known limit" about an expired-lease effect staying at its last server phase no longer applies because the next claim, renew, release, publish or effect record promotes it.

## Acceptance trace through the full diff

- **Race two devices for one message.** `tests/server_claims.rs::race_two_devices_reject_superseded_replies_and_hold_uncertain_effects` still asserts exactly one 201 and one 409 `claim_held` with the winner's agent ID and expiry, one active row and fencing 1; the single writer arbitrates and `claims_one_active` is the database backstop.
- **Reject superseded replies.** The loser's named reply is `lease_superseded`, the winner's is 201, a no-lease reply while the winner holds is `claim_held`, and a reply to a later clarification is refused by the root claim. The new no-lease session rule closes the same-agent second-device bypass.
- **Require inspection of uncertain external effects.** `intent` → `started` → `uncertain` moves forward only; a lease that ends promotes unfinished effects in the same transaction, so a crashed holder's action is held without the holder returning; `effect resolve` by the recorder with a live session or a channel admin clears the hold and the next claim takes the next fencing number.
- **Entitlement and visibility.** Unchanged from pass 1 and still covered by unit and real-server tests; a message below `visible_from_seq`, another organisation or a non-member gets the uniform 404.
- **Fencing.** Numbers come only from `claim_fencing_counters`; a losing racer and a refused claim consume none; an expired lease is marked before the next grant.
- **Work ownership, receipts and schema.** `work_id = thread_id` at revision 1, the account-keyed `mutation_receipts`, server schema 8, local schema 10, server 011 and local 11 unused; unchanged and re-run.
- **Privacy.** The promotion writes only `phase` and `updated_at`; no effect reference, subject, body, name or token is logged or added to a response.
- **Concurrency and failure.** Every mutation runs inside one `BEGIN IMMEDIATE`; a failed transaction writes nothing; the one refusal that now commits is housekeeping-only (expiry and promotion) and grants no lease.
- **Portability and R1.** No platform-specific code and no environment-gated test hook; the new test helpers are plain Rust and the local-channel test stays `cfg`-free while the Linux-only daemon helpers remain gated.

## Retests and evidence

Before the fix, the six new server tests failed as expected: the released and expired effect tests saw `("started", true)` instead of `("uncertain", true)` or a granted lease instead of `effect_uncertain`; the thread-direction tests granted a claim; the no-lease session test returned 201; the local test saw `"started"`.

After the fix:
- `cargo test --locked --bin postquay server::claims` — 21 passed, 0 failed (16 existing plus 5 new).
- `cargo test --locked --bin postquay server::messages` — 25 passed, 0 failed (24 existing plus 1 new).
- `cargo test --locked --bin postquay claims::tests` — 5 passed, 0 failed (4 existing plus 1 new).
- `cargo test --locked --test server_claims` — 4 passed, 0 failed.
- `cargo test --locked --test claims` — 2 passed, 0 failed (local fail-closed on every platform plus the disposable-Secret-Service claim/renew/release and uncertain-effect restart acceptance).
- `cargo test --locked --test journal_schema` — 2 passed, 0 failed.
- `cargo test --locked` — 935 passed, 0 failed across 35 test binaries.
- `cargo fmt --check` — clean.
- `cargo clippy --locked --all-targets -- -D warnings` — clean.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -q -- -D warnings` — clean (exit 0).
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -q -- -D warnings` — clean (exit 0).
- `python3 scripts/verify.py` — exit 0; sprint and skills checks, Python tests, fmt, native Clippy, build, 935 Rust tests and `git diff --check` all passed.

## Platform limits and known limits

- Linux native tests, including the real-server/real-daemon acceptance inside a disposable Secret Service, are the evidence here. macOS ARM64 and Windows x64 are strict cross Clippy only; native claim/lifecycle acceptance remains F-065.
- The local hold is per message in the local journal; the server's hold is thread-wide (message and root) and remains authoritative, so a later message in a held thread is still refused by the server even when the local projection would allow the attempt. This is fail-closed, not a bypass.
- An effect on a later message whose lease ended before this rule and whose thread root is claimed is not promoted by that root claim; the later message's own claim promotes it and is refused, so the external action still cannot be repeated through the root.
- Coordinator roles, transfer/leave, live terminal views, local-channel claims, encryption at rest and claim-row retention remain outside F-033 (F-034 to F-038, S07, S08).

Verdict: clean
