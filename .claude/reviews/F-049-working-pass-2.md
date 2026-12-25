# F-049 working review, pass 2 (Claude, coordinator microscope)

Reviewed: the uncommitted F-049 working diff on `sprint/s09` over e8f2d30 (23 files, +1352/-148, plus `src/contract.rs`, `tests/agent_contract.rs`, `tests/agent_wait.rs`, `tests/support/agent.rs`, `tests/fixtures/agent_contract/`). Checked against `.claude/plans/F-049-design.md`, S9-R1, S9-R2 and S9-R8.

Checks traced in code:

- Capability discovery: `contract::commands` filters the documented verbs by binding (remote-only verbs need a profile and server channel) and by every grant action; `features` follows the same split. A local channel advertises no claim, effect, coordination or transition verb.
- Unknown commands: `postquay frobnicate`, `postquay frobnicate --json` and `postquay agent frobnicate --json` all return `unsupported_command` at exit 2 with no TUI, demo or other identity; a bogus session returns `session_required`.
- Wait: parsing refuses 0, 301, negative and non-integer values; `after_seq` defaults to the caller's head; `PendingWait::poll` runs on a 250 ms cadence, rechecks the live session and `validate_session_context` (binding, membership, generation) each time, reads only IDs and flags, holds no transaction, and returns the documented error on stop, revoke or expiry. `MAX_PENDING_WAITS` answers `service_busy`. The `dispatch_with` loop that caps a wait at `WORKER_RESULT_TIMEOUT` is `#[cfg(test)]` only.
- Inbox cursor: `base64url(channel|agent|seq)`, bounded length, refused unless the channel and agent match the session.
- Operation IDs: the CLI mints one only when the body omits it; claim, renew and release keep their existing dedup keys.
- The addressed-head query reuses the existing inbox event join; a 40,000-event synthetic journal answers in well under the 250 ms cadence.
- No migration: `git diff --stat src/server/schema/ src/schema_0*.sql` is empty (S9-R1). No hooks, no content in logs (S9-R8).

Known limit (accepted, not a defect): a wait whose client disconnects keeps its slot until its own timeout (at most 300 s), so eight abandoned waits can make a ninth `service_busy` for up to five minutes. The IPC connection offers no portable liveness probe; recorded for the S09 sprint review.

Evidence:

- `python3 scripts/verify.py`: rc 0, 1355 passed, 0 failed.
- Windows `x86_64-pc-windows-gnu` and macOS `aarch64-apple-darwin` strict cross Clippy: rc 0 and rc 0.

Platform limits: native macOS and Windows runs remain F-065.

Verdict: clean
