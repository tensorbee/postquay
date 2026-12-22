# S04 sprint review, pass 1

Reviewed revision: `sprint/s04` at `970b2ef`, cumulative diff `bca2496..970b2ef` (`s03..HEAD`), working tree clean. Read `.claude/WORKFLOW.md`, `CLAUDE.md`, the sprint-review and verify commands, `CURRENT_SPRINT.md`, `SPRINT_PLAN.md`, the S04 acceptance entries in `docs/hld/16-development-backlog.md`, the five plans, `S04-design-rulings.md`, every S04 as-built entry and every `F-023`-`F-027` working review, plus the S03 sprint reviews. No source, documentation, ledger, plan or as-built file was changed; this review is the only new file. No git write, workflow state transition or sub-agent was used.

## Scope

| F-ID | Story | Status | As-built | Acceptance evidence |
|---|---|---|---|---|
| F-023 | Atomic publish and durable receipts | done | `docs/sprints/as-built/S04/F-023.md` | `tests/server_messages.rs` 6 tests, including `publish_replay_conflict_receipt_and_single_commit`, `committed_messages_and_receipts_survive_a_restart` and `dropped_first_response_is_settled_by_the_receipt_or_replay` through `tests/support/proxy.rs`; schema 006 migration tests |
| F-024 | Ordered catch-up and cursor repair | done | `docs/sprints/as-built/S04/F-024.md` | `tests/server_sync.rs` 2; `tests/sync.rs` 3, including `three_messages_ingest_once_across_a_restart` and `repair_rebuilds_a_multipage_snapshot_across_a_restart`; `tests/journal_schema.rs` 2; schema 6 upgrade tests |
| F-025 | WebSocket hints and polling fallback | done | `docs/sprints/as-built/S04/F-025.md` | `tests/server_stream.rs` 5 real-binary socket tests; worker tests for 4001, 1008, panic containment and the 150-channel `ready` |
| F-026 | Offline journal and uncertain sends | done | `docs/sprints/as-built/S04/F-026.md` | `tests/queue.rs` 1 real-binary flow (parent plus disposable Secret Service child); `tests/journal_schema.rs` 2; service and worker tests for every barrier, receipt-only rows and `payload_unavailable` |
| F-027 | End-to-end threaded conversations | done | `docs/sprints/as-built/S04/F-027.md` | `tests/threads.rs` 2 two-daemon tests; `tests/server_messages.rs` `thread_kinds_and_requester_rules_are_enforced_over_http`; shared-rule unit tests |

All five stories are `done` in `CURRENT_SPRINT.md`, `BACKLOG.md`, `AS_BUILT.md` and `SPRINT_TRACKER.md`. `python3 scripts/sprint_workflow.py status` prints `S04 · 5 stories · 65 total`, `pending 36`, `in-progress 0`, `done 29` and `Ready: none`.

## Diff and compatibility

- **Server migrations.** `src/server/migrate.rs:13-22` sets `SCHEMA_VERSION = 6` and lists 001-006 in order. `cargo test --locked --bin postquay migrate::` passed 24 tests: a blank install, 1→6, 2→6 (dropping the org-less credentials), 3→6, 4→6, 5→6, failed-006 rollback, idempotent reopen, newer/unversioned/foreign/incomplete refusal, and schema-six plaintext storage, immutability and maximal message. `src/server/schema/006_messages.sql` was created in `68ec8cb` and `git log --oneline -- src/server/schema/006_messages.sql` shows no later edit, so no migration was renumbered or rewritten.
- **Local journal.** `src/journal.rs:21-30` sets `SCHEMA_VERSION = 7` and lists 1-7. `cargo test --locked --test journal_schema` passed 2 tests, including the committed `tests/fixtures/journal_schema1.sqlite` (`user_version` 1) upgrading to 7 through the real daemon across restarts. Unit tests cover 1→6, 6→7, 4→6, failed-007 rollback, refusal of version 8, incomplete 5/6/7 and schema-seven consent/held-draft checks. Local 5 (`68ec8cb`), 6 (`039ff5a`) and 7 (`bcd14c8`) were each created in their story commit and never edited later.
- **S4-R8 numbering.** Server 006 is F-023; local 5 is F-023 (`outbox.remote_seq`), local 6 is F-024 (`sync_cursors` and `memberships.origin`), local 7 is F-026 (queue consent, uncertain time, payload and `held_drafts`). F-025 and F-027 add no migration; the per-file history confirms each migration was created by its owning story and never rewritten.
- **IPC.** `PROTOCOL_VERSION` remains 1 (`src/ipc/mod.rs:11`, `src/domain.rs:12`); `git diff s03..HEAD -- src/ipc/` is empty. The new commands are additive. Deferred remote commands use the existing 80 s budget (`src/ipc/mod.rs:21`, `src/service.rs:1219-1220`); local `queue list`/`queue discard` keep 2 s, `queue resubmit` and remote `send`/`reply`/`resolve`/`receipt` defer.
- **CLI exit codes.** The new F-027 codes `invalid_kind` (2), `not_requester` (5), `thread_resolved` and `thread_not_answered` (2) are wired in `src/cli.rs:1459-1467` and `src/domain.rs:566-574`; F-025 adds none. One latent mismatch is recorded as Low 3.
- **Data compatibility.** Server 006 adds `messages` and `message_receipts` with plaintext columns, immutability triggers and the `(channel_id, sender_agent_id, operation_id)` receipt key; 001-005 are untouched. Local 5 adds only `outbox.remote_seq`; 6 adds the cursor and membership origin; 7 adds the queue columns and `held_drafts`. No migration was renumbered.
- **Interface compatibility.** The new routes are Tenant-scoped: `POST /v1/channels/{id}/messages`, `GET /v1/operations/{id}`, `GET /v1/channels/{id}/events`, `GET /v1/channels/{id}/snapshot` and `GET /v1/events`. Existing routes are unchanged. Cross-tenant reads and writes return the uniform 404; stream frames carry no body, subject, label or token; the route table and unauthenticated-401 tests pass.

## Sprint exit demonstration

Commands and results on the reviewed tree:

1. `cargo test --locked --test threads` — `2 passed; 0 failed`: `acceptance::two_daemons_complete_one_thread_and_reject_invalid_replies` and `acceptance::reassignment_keeps_the_thread_open_and_refuses_the_new_holder`.
2. `cargo test --locked --test sync` — `3 passed; 0 failed`: `acceptance::three_messages_ingest_once_across_a_restart`, `acceptance::repair_rebuilds_a_multipage_snapshot_across_a_restart` and `sync_status_and_repair_preserve_receipts_across_a_restart`.
3. `cargo test --locked --test queue` — `1 passed; 0 failed` (`kill_during_and_before_a_send`, parent plus the disposable Secret Service child).
4. `cargo test --locked --test server_stream -- --test-threads=1` — `5 passed; 0 failed`.
5. `cargo test --locked --test server_messages` — `6 passed; 0 failed`.

The exit test spawns a real `postquay serve` on `127.0.0.1:0` with a disposable data directory, a synthetic TOML config, the in-test ES256 OIDC issuer and two daemons with separate state directories acting as two machines. A asks, B acknowledges and answers, A asks for clarification, B answers and A resolves; both daemons are then killed and restarted. Each daemon reads `agent thread` with `count == 6`, kinds in committed order and state `resolved`, and `agent inbox` rows for the thread show `thread_state: resolved`. The sync acceptance test independently proves one inbox row per message across a restart (`inbox_messages.len() == 3`, `inbox_count == 13` in the larger case), so the "exactly once" exit claim is covered; the threads test's own inbox assertion is weaker and is recorded as Low 6. The queue test kills the daemon mid-send and shows receipt reconciliation, consented replay, non-consented `not_committed`, a generation barrier and the operator commands. The server-message test drops the first response through the proxy and settles it by the receipt or a replay. No live channel, deployment, TLS endpoint, real identity provider, real keyring or agent message was contacted; all data is synthetic and disposable.

## Verify

- `cargo fmt --check` — exit 0.
- `cargo clippy --locked --all-targets -- -D warnings` — exit 0.
- `cargo test --locked` — exit 0; 682 passed, 0 failed across 28 `test result: ok` lines: 532 unit tests plus 19 integration test binaries, with six targets re-executing a child under the disposable Secret Service, the proxy or a snapshot flow. The per-target counts are 9 attribution, 14 auth, 10 CLI, 1+1 `credential_store`, 2 `journal_schema`, 10 lifecycle, 1+1 `profiles`, 1+1 `queue`, 12 server, 8 `server_membership`, 1+6 `server_messages`, 5 `server_stream`, 2 `server_sync`, 8 `server_tenancy`, 28 service, 13 session, 1+1+3 `sync`, 1+1+2 `threads` and 7 TUI.
- `python3 scripts/verify.py` — exit 0. The workflow check reports S04 with 5 stories, 29 done and no ready queue; 22 skills are in sync; 10 workflow unit tests passed; 5 Python tests passed with 1 skipped; formatting, strict Clippy, locked build, the full test suite and the diff checks passed.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -- -D warnings` — exit 0.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -- -D warnings` — exit 0. Both cross-target runs are static checks only.

## Interactions checked

- **F-023 receipts vs F-026 resubmit.** Resubmit reuses the stored `message_id` under a fresh operation ID; the server keys receipts by operation ID and messages by `(channel_id, message_id)`. The normal path is sound; a narrow race is recorded as Low 4.
- **F-025 hints vs F-024 cursor and snapshot.** Hints are content-free, coalesced to the highest head and only schedule a fetch; the fetch is exclusive, bounded, refuses gaps, repairs from a fixed-head snapshot and preserves receipts. The hint generation is carried but unused; recorded as Low 2.
- **F-026 queued replay vs F-027 reply rules.** A replay uses the stored validated payload and the server re-runs the shared kind/parent/actor table inside the F-023 commit, so a held draft cannot bypass the reply rules or the derived thread state. A reply whose root predates `visible_from_seq` is stored as an event only.
- **Held drafts vs stale generation.** The barrier compares the stored generation with the server-observed local generation. A stale-generation draft cannot be rebased; `queue resubmit` refuses and only `queue discard` is available. This was accepted by the coordinator in the F-026 design review and is documented in `docs/agents.md:126`; it is not a defect.
- **Stream pause vs reconciliation trigger.** A 1008 close marks only the profile `reauth_required` and clears its stream; background reconciliation skips `reauth_required`, `locked` and `offline` profiles and is re-armed by reconnect or re-login. A stale `Connected` report cannot clear the pause. No defect found.
- **F-023 receipts vs F-064 reassignment.** The receipt route joins the current `channel_agents.account_id`; after a sender reassignment the old account gets 404 and the new account owns the receipt. This is consistent with the account-scoped route table (`docs/digitalocean.md:97`) and S4-R4, but the prose in `docs/system.md:109` and `docs/digitalocean.md:96` overstates the surviving case; recorded as Low 1.
- **Content and credentials.** Queue listings and held-draft listings return IDs, states, timestamps, barrier reasons and results, never a body, subject or replay payload. Stream hints carry no content. Logs emit only method, matched route, status and latency. Tests, fixtures and configs use synthetic accounts and messages; no credential or message text appeared in the reviewed output.
- **Plaintext wording per S4-R7.** `docs/system.md`, `docs/digitalocean.md` and `docs/retention.md` state that bodies and subjects are stored unencrypted, that optional encryption would be off by default, and that no key file or crypto code exists. Schema 006 stores plaintext columns and bounds length only.

## Issues

### Low 1: the replay prose overstates sender reassignment

`docs/system.md:109` and `docs/digitalocean.md:96` say a byte-identical replay survives a "reassignment". The publish path checks the session, the agent assignment and the membership before the receipt (`src/server/messages.rs:243-289`), and F-064 assignment ends the sender's sessions (`src/server/agents.rs:373-377`). The tested case is a *recipient* rename and reassignment (`src/server/messages.rs:1491-1576`). After the sender's agent is reassigned, the old account's receipt lookup joins the current `channel_agents.account_id` (`src/server/messages.rs:473-489`) and returns 404; per S4-R4 a non-consented uncertain row becomes `failed` with `not_committed` even though the message committed, and a consented row is held or fails at replay. There is no data loss: the message is committed and the new account owns the agent and can read it. Fix the prose to "recipient rename or reassignment" and state that a sender reassignment moves the receipt to the new account. No code change is required.

### Low 2: the hint generation is stored but never consumed

`src/sync.rs:197` stores `hint_generations`, `:344-367` updates it on each hint, and `:421-424` removes it in `take_hint`; no code outside `src/sync.rs` reads it (`src/service.rs:4446` discards the value). `.claude/plans/F-025-design.md:19` says the generation in the hint lets an archive/restore or generation change be "noticed without a fetch". The client only notices on the next fetch or a 409, so the stated benefit is not implemented. Compare the hint generation with the local channel generation and schedule a snapshot/generation refresh, or remove the field and correct the plan; S07 owns archive/restore.

### Low 3: `cursor_expired` maps to exit 2 at the CLI, while the docs say 4

`src/cli.rs:1421-1471` does not list `cursor_expired`, so it falls to `_ => 2`, while `src/domain.rs:538` and `docs/agents.md:60` document exit 4. The mismatch is latent because the sync path handles a 410 internally by rebuilding from a snapshot, so no CLI command currently surfaces it. Add `cursor_expired` to the exit-4 arm and a unit test, or document the CLI exception.

### Low 4: a duplicate `message_id` under a different operation ID is answered 500

`src/messages.rs:1478-1530` queues the stored payload with the reused `source.message_id` and a fresh operation ID. The messages primary key `(channel_id, message_id)` (`src/server/schema/006_messages.sql:33`) rejects a second insert, and `src/server/messages.rs:388-409` maps that constraint failure to `AuthError::Internal`, i.e. 500 `internal_error`, not a documented conflict. Any authenticated client that reuses a `message_id` under a different operation ID gets the 500. The resubmit path can reach it only in a narrow race where the original request commits after the resubmit's receipt lookup returned 404; the worker is sequential per profile, so the normal resubmit finds the receipt and accepts instead. Still, the server should handle a duplicate message ID deterministically: reconcile by message ID and return the existing receipt, or return a stable conflict (`operation_conflict` or `invalid_payload`).

### Low 5: the F-026 as-built describes a payload lifetime that does not exist

`docs/sprints/as-built/S04/F-026.md:18` says the stored payload exists while a row is "queued, uncertain, failed but still resubmittable, or held". `src/messages.rs:1414-1422` refuses a `failed` row, and `:630` clears the payload on failure. Correct the sentence to "queued, uncertain or held".

### Low 6: the two-daemon exit test does not assert inbox exactness directly

`tests/threads.rs:856-864` asserts only that the thread's inbox rows are non-empty (`"the thread appears in the inbox once or more"`). Exactness is covered elsewhere by `tests/sync.rs:845` (`inbox_messages.len() == 3`) and `:1044` (`inbox_count == 13`) and by the thread count of 6, but the exit demonstration should assert the per-side count (three rows for each participant) or the distinct message IDs, so the acceptance claim is tested where it is claimed.

## Residual gaps

- F-065 remains the home for native macOS and Windows server, Keychain/Credential Manager, browser, PTY, TUI and socket acceptance. This review ran Linux natively; Windows x64 and macOS ARM64 are strict cross-target Clippy static checks only.
- S08 owns server-side content retention, the retained-floor value and session/event cleanup. F-024's 410 `cursor_expired` is implemented but dormant until S08 defines the floor.
- S07 owns archive/restore and generation fencing. The unused hint generation (Low 2) is relevant there.
- F-027's as-built records a known limit: loading a thread scans that channel's messages until a later migration adds a `(channel_id, thread_id)` index. No index was added in S04; this is a performance gap, not a correctness defect.
- A sender-agent reassignment is not covered by a test; the existing reassignment tests cover the recipient (F-023) and the requester's thread rights (F-027). Low 1 records the documentation consequence.
- Held drafts with a stale generation cannot be rebased; only discard is available. This is the accepted coordinator decision, not a defect.
- No live deployment, TLS/Caddy, backup/restore drill, PostgreSQL, real identity provider, real keyring or real agent message was exercised; all data is synthetic and disposable.

Verdict: clean
