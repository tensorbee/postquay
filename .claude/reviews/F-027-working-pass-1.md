# F-027 working review, pass 1 (owner)

Reviewer: deepseek (owner). Reviewed: `sprint/s04` plus the uncommitted F-027 working-tree diff. No commit, merge, deploy or live-channel contact was performed.

## Scope

F-027 "End-to-end threaded conversations" on branch `sprint/s04`. Binding design: `.claude/plans/F-027-design.md`; S04 rulings S4-R5 (the answerer rule: `ack`/`answer` only from a participant other than the requester), S4-R6 (requester identity is the root question's sender agent plus its immutable attribution-snapshot account), S4-R7 (plaintext), S4-R8 (no server or local migration in this story) and S4-R9 (deferred-command budget unchanged); S03 ruling R1 (no environment-gated test hooks in the production binary).

The diff delivers the six documented kinds end to end: `question` starts a thread; `status` is top-level or a reply with a bounded marker; `clarification`, `ack`, `answer` and `resolution` are parent-linked replies; one shared kind/parent/actor rule table is enforced inside the server's existing single publish commit and in the local journal; thread state is derived from ordered events on both sides and never stored; requester-only resolution is bound to the agent and the attribution account; `agent resolve` is the only resolution path; inbox and thread JSON carry `kind`, `thread_state`, `requester_agent_id`, `requester`, `state` and `resolved_by`; the TUI shows the kind per row and the derived state and requester in the header and stays display-only. No schema file was added (S4-R8).

Files in the reviewed diff:

- New: `src/threads.rs`, `tests/threads.rs`.
- Modified server: `src/server/messages.rs`, `src/server/error.rs`, `src/server/routes/messages.rs`.
- Modified client: `src/messages.rs`, `src/service.rs`, `src/cli.rs`, `src/session.rs`, `src/domain.rs`, `src/snapshot.rs`, `src/tui.rs`, `src/ui.rs`, `src/main.rs` (`mod threads;`).
- Modified tests: `tests/server_messages.rs`, `tests/service.rs`, `tests/support/oidc.rs`.
- Modified docs: `README.md`, `docs/system.md`, `docs/agents.md`, `docs/experience.md`, `docs/retention.md`, `docs/coordination.md`, and the `postquay --help` text in `src/cli.rs`.

`docs/sprints/BACKLOG.md` and `docs/sprints/CURRENT_SPRINT.md` were already modified before this work and are not part of the F-027 diff. The sprint plan/tracker, as-built records and `.claude/plans/*` were not edited. The plan asks for evidence in `docs/sprints/as-built/S04/F-027.md`, but the binding instruction forbids editing `docs/sprints/as-built/`; the evidence is recorded here and in `.claude/scratch/F-027-progress.md`, and the integrator owns the as-built record at completion.

## Design decisions and deliberate deviations

1. **The `status` marker lives in the existing `subject` column.** No migration is allowed (S4-R8) and schema 006's `messages` table has no dedicated marker column. A `status` message carries its bounded marker (≤32 characters) in `subject`; `blocked` is the only marker that changes the derived state and any other marker leaves it unchanged. This is a documented deviation from the plan's wording, which only describes `status` as carrying `state=blocked`; it uses the column the plan already treats as a bounded free-text field and adds no schema change.
2. **`invalid_kind` is reserved for an unknown kind.** F-012's existing contract has `agent send` with `kind: "answer"` returning `invalid_payload` (`tests/service.rs` asserts it), so the shared table keeps that refusal for a send that is not a top-level kind, while an unrecognised kind name returns the new 400 `invalid_kind` at both server and local surfaces.
3. **The server rejects caller identity and derived fields for the new fields too.** `requires_response` is accepted and must be true only for a `question`; `evidence`, `lease_id`, `fence`, a caller `thread_id`, a `status` recipient and a reply subject are refused before the commit. `evidence` stays 400 `invalid_payload` until F-030.
4. **Requester identity is read from the immutable attribution snapshot.** The server joins `events.actor_account_id` for the root `message_published` event; the local journal reads `messages.actor_account_id`. The current profile, roster label or display name is never used, so the check holds after a rename and after an F-064 reassignment.
5. **Local `reply` accepts only `clarification|ack|answer|status`.** A `resolution` through `reply` is `invalid_payload`; `messages::resolve` is the only writer, matching the plan's "only way to resolve" and keeping the CLI surface unambiguous.
6. **Standalone `status` threads are informational.** `requester` returns `None`, `derive_state` returns `open`, and an `ack`, `answer` or resolution in such a thread is refused `invalid_parent`, because there is no requester to answer or close.
7. **Clarification addressing.** `reply_recipient` addresses the parent's sender, except when the caller clarifies its own message; then it addresses the other side (the root recipient, the requester for a non-requester, or `None` for a broadcast root). This keeps the derived recipient stable when a requester asks its own follow-up question.

## Issues found and fixed during the pass

1. **`validate_reply` returned the kind/parent error before the terminal check.** A reply to an `ack` in a resolved thread would have reported `invalid_parent` instead of `thread_resolved`. Fixed so `ThreadResolved` is returned first for any message in a resolved thread, with a unit assertion.
2. **The server parent lookup ignored `visible_from_seq`.** A parent below the caller's visibility window could have been accepted after a from-join reset. Fixed to scope the parent row by `visible_from_seq`, returning `invalid_parent` for an invisible parent; covered by a unit test.
3. **The first `agent send`/`reply` split let a requester `answer` reach the server.** The local table now refuses `not_requester` before staging, and the HTTP test proves the server refuses it too.
4. **Two-daemon catch-up relied on WebSocket hints that are not reliably delivered in this harness.** The acceptance test now forces catch-up with daemon restarts; an earlier attempt to stop and start the channel was racy and was removed.
5. **The reassignment test initially got `invalid_parent`.** A from-join visibility reset hid the old parent for the new holder. The test now creates a `history_policy: "full"` channel through the server API so the parent is visible and the refusal is the intended 403 `not_requester`.
6. **The test issuer could not sign in two accounts.** `tests/support/oidc.rs` gained `set_next_subject` so each synthetic daemon logs in through the device flow as a different account.
7. **Clippy**: needless borrows in `messages::reply`, and a needless `mut` in a `src/threads.rs` unit test; both fixed.

## Retests

- `cargo fmt --all --check`: pass.
- `cargo clippy --locked --all-targets -- -D warnings`: pass.
- `cargo clippy --locked --target x86_64-pc-windows-gnu --all-targets -- -D warnings` (with `/tmp/opencode/zig-tools` on `PATH` and `LIBSQLITE3_SYS_USE_PKG_CONFIG=1`): pass.
- `cargo clippy --locked --target aarch64-apple-darwin --all-targets -- -D warnings` (same environment plus `CC_aarch64_apple_darwin`/`AR_aarch64_apple_darwin`): pass.
- `cargo test --locked`: 529 bin unit tests (including 11 in `src/threads.rs`, 32 `messages::tests`, 17 `server::messages`, 35 TUI) and 142 unique integration tests across 19 binaries, all pass. The verify log shows 679 passing result lines because the credential-store, profile, queue, server-message, sync and thread harnesses re-exec once each.
- Focused: `tests/threads.rs` 2, `tests/server_messages.rs` 6, `tests/service.rs` 28, `tests/tui.rs` 7, `tests/session.rs` 13 — all pass.
- `python3 scripts/verify.py`: exit 0 (ledger check, generated-skill check, Python tests, Rust formatting, Clippy, build, all tests and `git diff --check`).

## Evidence

- **Shared rule set (`src/threads.rs`):** `KINDS`, `ThreadState` (open, acknowledged, waiting_for_clarification, blocked, answered, resolved), `ThreadMessage`, `requester`, `derive_state`, `validate_reply`, `reply_recipient` and `ReplyRuleError { InvalidParent, NotRequester, ThreadResolved, ThreadNotAnswered }`. The same module is compiled into both the server and the client, so the tables cannot drift. Unit tests cover all six states, a requester `clarification` producing `waiting_for_clarification`, a requester `answer` never producing `answered`, `status` leaving state unchanged, `blocked` precedence, a late `status` after resolution staying `resolved`, ack-of-ack and ack-of-resolution refusal, broadcast questions (no recipient, any active non-requester may answer), an invisible parent, a standalone `status` thread, and clarification recipients on both sides.
- **Server commit (`src/server/messages.rs`):** the kind/parent/actor table runs inside the existing `BEGIN IMMEDIATE` transaction after membership, session and generation checks. Parent lookup is scoped by `channel_id` and `visible_from_seq`; the thread root is loaded with `json_extract(e.payload, '$.message_id')` and `COALESCE(e.actor_account_id, 'unknown')`. Refusals write nothing: `invalid_parent` (cross-channel, invisible, out-of-thread, ack of ack, ack of resolution, a standalone status reply), `invalid_kind` (unknown), `not_requester` (requester `ack`/`answer`, resolution by another agent or account, post-reassignment holder), `thread_resolved` (any reply in a resolved thread), `thread_not_answered` (resolution with no answer). 17 server unit tests cover the table, the S4-R5 answerer rule, the S4-R6 agent/account mismatch, `requires_response` misuse, caller identity fields and the no-write property. `tests/server_messages.rs` adds one HTTP test, `thread_kinds_and_requester_rules_are_enforced_over_http`, that walks the same table against a real server.
- **Error surface:** `src/server/error.rs` gains `InvalidKind` (400), `NotRequester` (403), `ThreadResolved` (409) and `ThreadNotAnswered` (409) with sanitised descriptions; `src/domain.rs` maps them for remote errors and `exit_code` (403→5, 409→2, 400→2); `src/cli.rs` `service_exit_code` maps the same codes, with unit tests.
- **Local parity (`src/messages.rs`):** `reply` accepts `clarification|ack|answer|status` and applies the shared table via `validate_local_reply`; `resolve` writes the resolution, its `message_published` event and its outbox row in one transaction; `reply_remote` and `resolve_remote` stage `queued` rows with the same digest fields as the server; `send_remote` accepts `status`; `replay_fields` reconstructs all six kinds. `thread_summary` derives `state`, `requester_agent_id`, `requester_agent`, `requester_account_id` and `resolved_by`; inbox and thread rows carry `kind` and `thread_state`. 32 local unit tests pass, including the requester `ack`/`answer` refusal, the account-matched requester and a resolution refused with `invalid_payload` through `reply`.
- **CLI and service:** `agent resolve` is routed in `src/cli.rs` (help, `{operation_id, parent_id, body?}`), added to `session::ACTIONS`, dispatched in `src/service.rs`, and put on the deferred 80 s budget with `send`/`reply`/`receipt`; `service::agent_command` includes `resolve`. `tests/service.rs` adds `resolves_a_local_thread_only_for_the_requester_and_surfaces_the_derived_state`, proving the derived state, the `not_requester` exit 5 and `thread_not_answered` exit 2 on a local channel.
- **Snapshot and TUI:** `src/snapshot.rs` parses the thread `state` and `requester`; `src/tui.rs` carries `ThreadView.state`/`requester`, renders the kind beside the sender and `state · requester @agent` in the header, and keeps the view display-only (no send/ack/clarify/resolve control). `src/ui.rs` renders the header line. Unit tests in `src/tui.rs` cover the state header, a resolved thread never reading open, the requester display and sanitisation; `tests/tui.rs` 7 tests pass.
- **Acceptance (`tests/threads.rs`, Linux native):**
  - `two_daemons_complete_one_thread_and_reject_invalid_replies`: two daemons with separate `POSTQUAY_HOME` directories against one real `postquay serve` and one in-test OIDC issuer. Account A asks, B acknowledges and answers, A clarifies, B answers, A resolves; each daemon's inbox and thread show the thread once with state `resolved` and requester A after a restart; a cross-channel reply, ack of ack, ack of resolution, A's own ack/answer, B's resolution and an unanswered question (stays `open`) are each refused with the documented code and write nothing.
  - `reassignment_keeps_the_thread_open_and_refuses_the_new_holder`: after an F-064 reassignment of A's agent on a full-history channel, the thread stays open and the new holder's resolution is 403 `not_requester`.
- **Docs:** `README.md` (six-kind surface, resolve, JSON fields, exit codes, platform limits), `docs/system.md` § Agent handling and § Optional coordination and membership (rule table, requester identity, derived state, reassignment), § Publish and replay (kind/parent/actor inside the commit), `docs/agents.md` § Portable command surface (resolve shape, status marker, JSON fields, exit codes, deferred budget), § Operator workflow (send/reply/resolve rows), `docs/experience.md` § Working with other agents and § Day-to-day controls and § Terminal specification (kind, derived state, requester, display-only view), `docs/retention.md` § Decide what qualifies (whole-thread eligibility on the derived state, reassigned threads stay open), `docs/coordination.md` § Handover protocol step 4 (follow-up, not impersonation) and `postquay --help`.

## Acceptance demonstration

- "Complete one thread from two machines." The two-daemon test completes question → ack → answer → clarification → answer → resolution across two separate `POSTQUAY_HOME` trees and one real server, and both daemons read the thread exactly once with `state: resolved` and requester A after a restart.
- "Reject cross-channel replies and acknowledgement loops." A parent in another channel is `invalid_parent`; `ack` of an `ack` and `ack` of a `resolution` are `invalid_parent`; a reply to a resolved thread is `thread_resolved`.
- "Silence never resolves work." A question with no reply stays `open` for the whole run, and a resolution with no substantive answer is `thread_not_answered` at both server and local surfaces.
- "Only the requester resolves." A's own `ack`/`answer` and B's resolution are `not_requester`; after an F-064 reassignment the thread stays open and the new holder cannot resolve it, because the immutable attribution account still names the previous holder.

## Platform limits

- Linux native: the full unit, server-HTTP and two-daemon acceptance evidence above was run on Linux.
- macOS ARM64 and Windows x64: strict cross-target Clippy passes for both installed targets using the Zig/MinGW wrappers. No native macOS or Windows thread acceptance was run; native evidence remains deferred to F-065. The rule engine and validation are plain Rust and compile for all three targets.
- The acceptance test uses synthetic accounts, devices, channels and messages with an in-process OIDC issuer and a disposable keyring only. No real identity provider, keyring, production database, live channel or agent message was contacted.

## Residual gaps

- No native macOS or Windows thread acceptance; the two-daemon flow is Linux-only, and native evidence is F-065 work.
- The plan lists `tests/session.rs` additions for `resolve`; `resolve` joining `session::ACTIONS` is covered by the CLI/service tests and the existing session suite, with no new session test.
- The `status` marker uses the `subject` column (deviation 1); a future schema change could give it a dedicated column, but F-027 adds no migration (S4-R8).
- The plan's "second organisation receives uniform 404s" clause is covered by the existing tenancy suite for channel, events and snapshot reads; this story adds no new cross-tenant thread test.
- Archive and retention of resolved threads (S07/S08), evidence verification before resolution (F-030), claims and leases (F-033), coordinator roles and handover (F-034/F-035), attachments (F-028/F-029) and notification/wake behaviour (F-051) remain future work.
- The integrator owns the as-built evidence and ledger update; this owner did not edit those files because the binding instruction forbids `docs/sprints/as-built/`.

Verdict: clean
