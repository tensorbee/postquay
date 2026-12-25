# F-049 working review, pass 1 (DeepSeek, working diff)

Scope: the uncommitted F-049 diff on `sprint/s09` (new `src/contract.rs`, `tests/agent_contract.rs`, `tests/agent_wait.rs`, `tests/support/agent.rs`, `tests/fixtures/agent_contract/`, and edits to `src/cli.rs`, `src/service.rs`, `src/messages.rs`, `src/domain.rs`, `src/session.rs`, `src/bindings.rs`, limits aliases, tests and docs). Checked against `.claude/plans/F-049-design.md` and the S09 rulings S9-R1, S9-R2 and S9-R8.

Findings and fixes:

1. **Wait returned the newest addressed item, not the documented next item.** `messages::addressed_item_above` ordered `DESC`, while every documented surface (`docs/agents.md`, `README.md`, `docs/system.md`, `docs/coordination.md`, the skill and `postquay --help`) promises the next item above `--after-seq`. Changed the query to `ORDER BY e.sequence ASC` and updated the unit test (`src/messages.rs`), so a stale cursor cannot skip earlier addressed items.

2. **Wait polling reused the 10 ms accept-loop tick instead of the designed 250 ms cadence.** `PendingWait::poll` ran on every accept-loop pass, which is `WORKER_POLL` = 10 ms; a 300 s wait would issue ~30,000 addressed-head scans instead of the documented 1,200. Added `WAIT_POLL_INTERVAL` (250 ms) and a per-wait `next_check`, while the immediate first check still answers an item already above the cursor. Retested `tests/agent_wait.rs` and the `tests/service.rs` bound.

3. **Documentation overclaimed that every agent response repeats the capability block.** Remote deferred responses (claim/renew/release and the other worker-answered verbs) use the existing `{"service":"local"}` context, so only `agent context` and the local read/message paths carry the block. The plan requires the block in `context`, not in every response. Reworded `README.md`, `docs/agents.md`, `docs/system.md` and the F-049 evidence in `docs/hld/16-development-backlog.md` to say the block is discovered from `agent context --json`; no code change.

4. **Help text said `inbox` lists "newest page first", but the query is ascending with a forward cursor.** Reworded the `postquay --help` description to "in committed order, one page at a time". `tests/cli.rs` still passes.

5. **Budget documentation was stale for `wait`.** `docs/agents.md` and `docs/system.md` said every other local command keeps the 2 s budget; a bounded wait uses `SECS + 5 s`. Corrected both, including the deferred-command paragraph in `docs/agents.md`.

6. **HLD evidence wording was inaccurate in two places.** An unknown verb names `postquay --help`, while only an unsupported argument shape names `postquay agent context --json`; and the fixture bodies are synthetic content, not "no content". Corrected the evidence text.

Deviations and notes (not defects):

- `action_not_allowed` is unreachable through the shipped daemon because every grant carries all actions. It is covered by the narrowed-grant unit test in `src/bindings.rs` and the deviation is recorded in the F-049 evidence.
- The fixture format has no per-fixture setup, so `service_paused`, `channel_stopped`, `membership_revoked`, `stale_generation` and `not_found` are exercised by the existing lifecycle, `agent_wait`, claims and server suites rather than the contract fixtures. The fixture suite covers the documented surface, the local/remote capability split, the inbox page/cursor/session binding, unknown/unsafe stdin fields, the documented refusal codes and the demo-marker check.
- No migration is added: server 001-015 and local 001-015 are unchanged (S9-R1). No environment-gated production hook is added; the test harness uses a disposable `POSTQUAY_HOME` (S9-R8). No real credential, keyring, IdP, host or agent message is used.

Retests (this pass):

- `cargo fmt --check` clean.
- Native `cargo clippy --locked --all-targets -- -D warnings` clean.
- Windows `x86_64-pc-windows-gnu` and macOS `aarch64-apple-darwin` strict cross Clippy clean.
- `cargo test --locked`: all binaries pass; `tests/agent_contract.rs` 4/4, `tests/agent_wait.rs` 7/7, `tests/service.rs` 31/31, `tests/cli.rs` 23/23.
- `python3 scripts/verify.py` exit 0, 1355 passed, 0 failed (82 result lines).

Verdict: clean
