# S06 sprint review, pass 1 (DeepSeek)

Reviewed: `sprint/s06` at `df266d2` (HEAD), the full diff `s05..HEAD` (`s05` = `ce8de0c`), 107 files, +41,644/−1,246. Working tree clean; this review is the only new file. No source, documentation, ledger, plan or as-built file was changed; no git write, workflow transition or sub-agent was used.

## Scope

| F-ID | Story | Status | As-built | Final story review |
|---|---|---|---|---|
| F-033 | Exclusive work claims | done | `docs/sprints/as-built/S06/F-033.md` | `F-033-working-pass-4.md`, clean |
| F-034 | Optional channel coordinator | done | `docs/sprints/as-built/S06/F-034.md` | `F-034-working-pass-4.md`, clean |
| F-035 | Transfer proposals and consent | done | `docs/sprints/as-built/S06/F-035.md` | `F-035-working-pass-4.md`, clean |
| F-036 | Transfer work and selected duties together | done | `docs/sprints/as-built/S06/F-036.md` | `F-036-working-pass-4.md`, clean |
| F-037 | Leave, revoke and hand over | done | `docs/sprints/as-built/S06/F-037.md` | `F-037-working-pass-2.md`, clean |
| F-038 | Live coordination terminal | done | `docs/sprints/as-built/S06/F-038.md` | `F-038-working-pass-4.md`, clean |

All six stories are `done` in `CURRENT_SPRINT.md`, `BACKLOG.md` and `SPRINT_TRACKER.md`, with an as-built file and a final clean working review. `python3 scripts/sprint_workflow.py status` prints `S06 · 6 stories · 65 total`, `pending 25`, `in-progress 0`, `done 40`, `Ready: none` (from the verify log).

## Diff and compatibility

- **Server migrations.** `src/server/migrate.rs:13` sets `SCHEMA_VERSION = 10` and lists 001–010 in order; `008_claims.sql` (F-033), `009_coordination.sql` (F-034) and `010_transitions.sql` (F-035) are the only additions. 001–007 are unchanged and no migration was renumbered. `cargo test --locked --bin postquay server::migrate` passed 37 tests, including a blank install, 8→9 coordinator backfill, 9→10 transition tables, a failed 010 leaving 9 intact, incomplete/newer/foreign refusals, the partial unique active-lease backstop and foreign-key enforcement.
- **Local journal.** `src/journal.rs:24` sets `SCHEMA_VERSION = 10`; only `src/schema_010.sql` is added (F-033: `claim_leases`, `claim_effect_intents`); schemas 1–9 are unchanged. `tests/journal_schema.rs` upgrades the schema-1 fixture to 10 across restarts and refuses newer, unversioned and incomplete journals; `cargo test --locked --bin postquay journal` passed 49 tests. No migration was renumbered.
- **IPC.** `PROTOCOL_VERSION` stays 1 (`src/domain.rs:12`, `src/ipc/mod.rs:11`); the new commands and fields are additive. The agent/operator split renames the agent commands to `agent_*` and frees `coordination`, `transition_preview`, `transition`, `coordination_grant` and `channel_leave` for operator-only use; each operator command is refused with `operator_forbidden` when an agent session is present and writes nothing (`src/service.rs:1641-1661`, `5528-5617`; `tests/tui.rs:1456-1488`), and `channel_leave` is likewise refused (`tests/leave.rs:377`).
- **Exit codes.** The new codes are mapped in `src/domain.rs:732-819` and asserted in `src/domain.rs:981-997`: `successor_revoked`, `coordinator_vacant`, `consent_required`, `stale_preview`, `proposal_closed`, `handover_required`, `duty_exists` exit 6; `grant_required`, `not_coordinator`, `operator_forbidden` exit 5; `confirmation_required`, `unsupported` exit 2.
- **Claims vs transfer and leave.** A transfer promotes abandoned effects, refuses any unresolved `uncertain` or running `intent`/`started` effect in a moved thread, then marks every active claim in the moved thread `superseded` (`src/server/transitions.rs:1218-1235`, `src/server/claims.rs:571-605`). Leave revokes the departing agent's claims and promotes its unfinished effects (`src/server/claims.rs:614-655`), then supersedes other claims on its former work (`src/server/transitions.rs:2429-2435`). A superseded or revoked lease cannot commit a reply.
- **Role lease vs transfer and delayed stand-down.** `move_role` ends every active role lease and grants the successor a fresh lease on its own latest live session, with the durable fencing counter incremented (`src/server/coordination.rs:2008-2053`). `acknowledge` is bound to `event_id` + `revision` + recipient and only sets `acknowledged_at`; it never changes the holder or revision (`src/server/coordination.rs:1441-1495`). The delayed revision-1 stand-down after revision 3 leaves the holder at revision 3.
- **Proposal expiry vs accept.** An accept runs in `BEGIN IMMEDIATE` and checks terminal state and expiry before recording consent (`src/server/transitions.rs:2776-2796`); two accepts serialise and the loser reads `proposal_closed`. A completing accept re-checks every recorded revision and holder and refuses with `stale_revision` (`:1158-1198`).
- **Leave token drift.** The stateless leave preview token binds the session, resolved proposal, requested scope and every held revision; a drifted scope returns `stale_revision` with the item IDs and an expired token returns `stale_preview {reason:"expired"}` (`src/server/transitions.rs:2193-2225`). The token is a truncated SHA-256, not a MAC; that was accepted in `F-037-working-pass-2.md` because forging it only reproduces the caller's own current scope.
- **Membership, authorship, dedup.** Every new route requires an active member (or admin for grant/policy/duty/override), resolves the open channel and session, and checks an account-keyed operation receipt before writing (`src/server/coordination.rs:854-1439`; `src/server/transitions.rs:3057-3083`, `3556`; `src/server/duties.rs:119-126`). Transfers and leave never rewrite message rows, sender attribution or the channel generation; the acceptance test dumps sessions, devices, grants, refresh credentials, tokens, uploads, blobs and attachments and finds them unchanged.
- **Caching and privacy.** A catch-up page that carries `coordinator_changed`, `member_left`, `member_joined`, `work_transferred` or `proposal_closed`, or a generation change, invalidates the in-memory coordination block (`src/service.rs:10788-10871`; `src/snapshot.rs:205-301`). The block carries IDs, integers and state words only; the coordination read never exposes `effect_ref` or a proposal reason (`src/server/coordination.rs:1611`, `1794-1818`), the worker allow-lists receipt fields (`src/workers.rs:2689-2704`), and the snapshot redaction unit test rejects a reason, `effect_ref`, opaque reference and duty name (`src/snapshot.rs:1535-1539`). Logs and fixtures are synthetic and carry no bodies or credentials.
- **Queue interactions.** After a leave the daemon holds every queued and uncertain row with `membership_revoked` in one journal transaction, never `failed`, and keeps held drafts, `staged_files`, `upload_progress` and spool copies (`src/service.rs:9800-9819`; `src/messages.rs:1513-1528`). After a transfer, a queued reply from the old holder is refused `not_requester` and marked failed with that result, while membership/grant/generation barriers hold (`src/workers.rs:3580-3592`, `3742-3749`); this is consistent with the F-027 rule that only the current work assignee may acknowledge or answer.

## Exit demonstration

"Transfer a task and coordinator role atomically. A delayed stand-down cannot revoke the replacement." Replayed with the existing real-binary tests read-only, on disposable loopback servers, synthetic OIDC fixtures and temporary state directories:

- `cargo test --locked --test server_transfers -- --nocapture` → 19 passed, 0 failed (3.80 s). `acceptance_lost_response_is_recovered_by_the_transfer_receipt` drops the commit response through `DroppingProxy`, recovers the same `transfer` receipt from both party accounts (another account gets 404), and asserts work/duty/coordinator revisions 2/2/2, one `work_transferred` and one `coordinator_changed`, one hint per event, the generation unchanged, the old claim `superseded`, the old role lease ended and the successor's active lease with a higher fencing number, plus a byte-identical replay.
- `cargo test --locked --test server_transitions -- --nocapture` → 8 passed, 0 failed (1.26 s). Covers the absent predecessor, stale preview, revoked successor, unauthorised self-promotion, a fully approved proposal with ownership intact, the audited override, admin-only duties, the conditional handover reference and the two-sided accept.
- `cargo test --locked --test server_coordination -- --nocapture` → 4 passed, 0 failed (1.91 s). `race_release_grant_delayed_ack_policy_and_no_admin_access` acknowledges the revision-1 stand-down after revision 3 and asserts `(holder, revision, self_request) = (third_agent, 3, 1)`, then a policy change keeps revision 3 and the coordinator still gets 403s.
- `cargo test --locked --test server_leave -- --nocapture` → 12 passed, 0 failed (2.38 s). Leave without a successor (work/duty unassigned with revision + 1, role vacant with revision + 1, claims revoked, sessions ended, membership revoked, agent and name retired, one `member_left` and one receipt per remaining member), with a consenting request (work, duty and role move atomically, fresh role lease, no admin transfer), with a request excluding the role, the last agent, a closed session, an uncertain effect, a stale preview and a lost-response replay.
- `cargo test --locked --test tui_coordination -- --nocapture` → 1 passed, 0 failed (7.01 s, Linux PTY). Two homes, two services, one loopback server: role request, transfer preview with `handover_missing`, accept, transfer back, a late stand-down acknowledgement through the agent CLI that leaves the holder and revision unchanged, invitation join with no secret in the PTY output, the non-admin C view, the departure preview with a typed `LEAVE`, local detach, and `ACK`/`g` as no-ops.

## Checks I ran

- `cargo fmt --check` → exit 0.
- `cargo clippy --locked --all-targets -- -D warnings` → exit 0.
- `cargo test --locked` → exit 0; 47 suite result lines, 1064 passed, 0 failed, 0 ignored.
- `python3 scripts/verify.py` → exit 0; cargo test 1064 passed, 0 failed; Python `scripts` 10 tests OK; Python `tests` 12 ran OK (3 skipped); `git diff --check` and `git diff --cached --check` pass.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -- -D warnings` → exit 0.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -- -D warnings` → exit 0.
- Focused migration gates: `server::migrate` 37 passed; `journal` 49 passed; `tests/journal_schema` 2 passed.
- `tests/queue.rs::kill_during_and_before_a_send` passed 5 of 5 isolated runs; the full `cargo test --locked` and `verify.py` runs also passed it.

## Issues

### Low 1: `queue resubmit` can report `queued` for a draft held on `stale_generation` before catch-up (pre-existing F-026; carried by F-037)

`src/service.rs:6303-6314` evaluates `messages::barrier_for` against the current local `channels.generation`; `src/messages.rs:1932-1957` builds a held `ResubmitSource` without `held_drafts.reason`; `src/messages.rs:1484` returns `stale_generation` only when the local generation differs from the draft's pinned generation; `src/sync.rs:824,901` refresh the local generation from catch-up. At startup the daemon replays queued rows (`src/service.rs:419-435`) before `background_sync` (`:436-450`). Scenario: a queued row pinned to generation N, server at N+1; the replay holds it `stale_generation`; an operator resubmits before the catch-up page lands, so `barrier_for` sees N == N and returns None, the receipt lookup 404s, `resubmit_commit` queues the row with generation N (`src/messages.rs:2173`), and the CLI reports `queued`; the next publish is refused `stale_generation` and the row is held again. `tests/queue.rs:686-692` asserts `stale_generation` and flakes when the catch-up wins. Deterministic fix: carry `reason` into `ResubmitSource` and, for a held `stale_generation` draft, return that barrier without the remote lookup (never rebase, per S4-R3), or force a catch-up and re-evaluate the barrier before replying. Not applied here.

### Low 2: a lost transition or leave response cannot be settled with `agent receipt` through the daemon

`src/service.rs:7936` mints a fresh operation UUID for every agent transition; `:6128` does the same for the operator leave; `:9789-9832` returns `WorkerOutcome::Failed` as a plain error with no receipt lookup; `src/workers.rs:2648-2667` calls `remote_body`, which does not reconcile a transport failure. The server route is correct and tested (`tests/server_transfers.rs:969+` and `tests/server_leave.rs:1399+` with an explicit operation ID), and `docs/agents.md:74` says either party can settle a lost response with `agent receipt OPERATION_ID`. Through the agent/operator CLI the operation ID is only returned on success, so after a dropped commit response the daemon reports exit 4 `remote_unavailable` and the agent has no ID to pass; it must read `agent coordination` to see the committed state. No duplicate commit is possible because the preview is consumed and the proposal closed. Fix: return the generated `operation_id` in the failed reply, or perform `GET /v1/operations/{id}` inside the deferred handler on `WorkerFailure::Unavailable`, as `queue_reconcile` does.

### Low 3: `docs/agents.md` says a departure answers `state:"committed"`

`docs/agents.md:74` (F-037) says a departure answers `state:"committed"` with the successor, work and duty counts and coordinator disposition. The route returns `state:"left"` (`src/server/transitions.rs:2669`) with the item revisions, and all five leave assertions expect `left` (`tests/server_leave.rs:700,823,1423,1432,1449`). Correct the sentence to `state:"left"` and to the revisions actually returned.

### Low 4: a leave apply naming an expired proposal does not mark it

`src/server/transitions.rs:1798-1799` returns `consent_required` when the named proposal is expired and writes nothing; the F-035 accept path instead commits `mark_expired` and returns `proposal_closed {reason:"expired"}` (`:2779-2796`, unit test `:5109-5226`). `docs/coordination.md:42` says an expired pending proposal is marked by the next mutating route with one `proposal_closed` event and receipts. Consequence: the proposal stays `pending` in the database (reads report `expired` by time) and no `proposal_closed` event or receipt is written until an F-035 accept/decline/cancel touches it. Either mark it on the leave path and return `proposal_closed`, or document that leave deliberately treats an expired proposal as `consent_required` without a write.

### Low 5: F-037 plan exit-code erratum

`.claude/plans/F-037-design.md:39` lists `successor_revoked` as `(409, exit 5)`. `docs/agents.md:74` (F-035) and `src/domain.rs:796` map it to exit 6, and the exit-code unit test asserts 6 (`src/domain.rs:992`). The implementation follows the docs; the plan line should be corrected to 6.

### Low 6: F-037/F-038 backlog evidence counts and sweep

`docs/hld/16-development-backlog.md:261` says `tests/server_leave.rs` has 11 tests; the suite now has 12 (including the lost-response replay and the no-migration test), and the list omits the lost-response replay that the as-built records. `:269` says `tests/tui_coordination.rs` "sweeps the captured output and snapshot for secrets, bodies, reasons, effect references and tokens"; the PTY test sweeps only the captured output for two invitation secrets and one token (`tests/tui_coordination.rs:1023-1029`), while snapshot-level redaction is covered by `src/snapshot.rs:1535-1539`. Correct the counts and attribute the snapshot sweep to the unit test.

### Low 7: the sync acceptance test reserves a loopback port and releases it before the server binds

`tests/sync.rs:348-351` binds `127.0.0.1:0`, reads the port and drops the listener; `serve` then binds the same port. F-038 pass 3 observed `tests/sync.rs::acceptance::repair_rebuilds_a_multipage_snapshot_across_a_restart` fail once with `bind_failed` under a second verify run; our run passed. This is a test-harness race, not a product defect. Deterministic fix: hold the listener until the server starts or retry the server start on `bind_failed`.

## Residual gaps

- **F-065:** native macOS and Windows acceptance for the server, Keychain/Credential Manager, browser, PTY, TUI and sockets remains pending; only strict cross-target Clippy was run here.
- **S5-O1:** the live DigitalOcean pilot (TLS chain, private listeners, restart, WebSocket reconnect) and the live off-host restore onto a replacement Droplet remain operator-run and were not run here.
- **S07:** archive/restore and generation fencing (F-040) and persistent local detach/membership management (F-039); `L` in the live terminal detaches the view for the run without a server call or journal write.
- **S08:** retention of coordination records, proposals, duties, previews, claims, effects, held drafts and spools; the retention rules are documented but not implemented.
- **`messages (channel_id, thread_id)` index:** loading a thread still scans the channel until a later server migration adds the index; the same gap S04 recorded.
- **Stale-generation drafts:** held drafts pinned to a stale generation are never rebased; only discard is available (accepted S4-R3 decision).
- **Synthetic data only:** no live channel, deployment, real identity provider, real keyring or real agent message was exercised; all data is synthetic and disposable.

Verdict: clean
