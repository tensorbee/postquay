# F-038 working review, pass 2 (Claude microscope)

Reviewed: the working tree on `sprint/s06` over `5f76bbb` (F-037), against `.claude/plans/F-038-design.md`, S6-R11 and DeepSeek's pass 1. Pass 1 is DeepSeek's own review; its heading wrongly called it the Claude microscope and final review and has been corrected.

Confirmed sound:
- **Routing.** Agent IPC commands are renamed `agent_*` consistently in the client helpers, the deferred-timeout list, the agent-command set and `remote_command`. A request carrying a `session` to a non-agent command is refused with `operator_forbidden`, and an agent command without a session still gets `session_required`, except `receipt`, which without a session routes to the operator receipt read. CLI spellings are unchanged. Accepted as a daemon-internal deviation from the plan.
- **Identity.** Every operator handler takes the agent from `bindings::remote_session_target` on the profile's own channel binding, never from the request body. Local channels answer `unsupported`. `successor_agent_id` is refused on operator transitions, `override` is refused with `operator_forbidden`, and items are bounded to 50.
- **Cache.** It is in memory only, filled only for an operator read, invalidated by a generation change and by catch-up pages carrying `coordinator_changed`, `member_left`, `member_joined`, `work_transferred` or `proposal_closed` (all of which the server emits; see src/server/events.rs), and reported `stale` after 30 s. The terminal's mutation gate uses its own read time, and every successful mutation schedules a fresh read.
- **Privacy.** The worker allow-lists receipt fields. The terminal renders only `revision` and `state` from a receipt `result`. Labels and phases are sanitised and bounded. No `effect_ref`, reason, body or token reaches the snapshot or UI.
- **Keys.** Live C/H/T/J/V/L open the views, with V for departure and L for local-only detach (S6-R11). Typed `TRANSFER`, `LEAVE`, `JOIN` and `DETACH` confirmations are required. The PTY test is gated `#![cfg(target_os = "linux")]`, and no dependency was added.
- **Schema.** No migration (server 10, local 10).

Finding:
1. **Low: the invitation secret outlives a failed or abandoned join.** `LiveState::pending_join` (src/tui.rs) is set when the J form submits the preview, and cleared only after a successful `Join`. A failed preview, a preview with no usable data, Esc on the JOIN confirmation form, a mutation block on confirm, or a failed join all leave the invitation held in memory for the rest of the run, where a later JOIN confirmation could reuse it. Clear `pending_join` (and `join_preview`) on every non-success exit from the J flow, including leaving the Join view. Add a unit test for each exit path.

Verdict: changes requested
