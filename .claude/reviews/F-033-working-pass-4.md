# F-033 working review, pass 4 (Claude final)

Reviewed: the working tree on `sprint/s06` over `cc47181` after DeepSeek fix pass 3, against `.claude/reviews/F-033-working-pass-2.md`.

1. **Interrupted effects (High) — fixed.** `promote_effects_on_lease_end` (src/server/claims.rs) promotes a lease's `intent`/`started` effects to `uncertain` in the same transaction that expires or releases it (claim, renew, release, effect record, publish). `promote_abandoned_effects` runs before the hold check in `claim()` for the message and thread root, so a lazily expired lease whose marking was rolled back is still held. `completed` rows are untouched. The helper is public for F-036/F-037. Tests cover expiry, release and an `intent` row, and resolve then the next fencing.
2. **Thread-wide claim (Medium) — fixed.** `claim()` now reads every active claim in the thread (`messages.thread_id`), expires stale ones with promotion, and refuses `claim_held` unless the existing claim is the caller's own agent and session. Both directions are tested.
3. **Same agent, other session (Medium) — fixed.** The no-lease reply path in src/server/messages.rs requires the holder's agent and session to match. Tested with two devices of one agent.

Retests by Claude: `python3 scripts/verify.py` exit 0, 935 passed, 0 failed; Windows `x86_64-pc-windows-gnu` and macOS `aarch64-apple-darwin` strict cross Clippy clean. Native macOS and Windows acceptance remains F-065.

Verdict: clean
