# Development backlog and acceptance checks

Each F-ID has one executable outcome. The [live ledger](../sprints/BACKLOG.md) owns estimates, dependencies and status. For each future story, implement the stated behaviour, add a regression test for the failure case, record the applicable platforms and update the referenced design. Record environmental limits honestly. A mock cannot discharge a live pilot gate.

## S00, Prototype and development setup

### F-001, Architecture and infrastructure design

Defined the single-user service, DigitalOcean deployment, authentication boundaries and recovery plan.

**Acceptance**  Read the topology and restore drill. Infrastructure is a proposal.

### F-002, Product flows and agent protocol

Specified onboarding, binding, messaging, archive and remote removal contracts.

**Acceptance**  Walk through one inbox and one removal from local to remote. No API is deployed.

### F-003, Python terminal reference

Built Textual sandbox with fictional memberships, threads and removal controls.

**Acceptance**  Run all four Python UI tests without contacting a service.

### F-004, Rust terminal prototype

Built the Ratatui dashboard, forms, channel controls, offline mode and test harness.

**Acceptance**  Build and run the native preview. The hosted OS matrix is configured and unverified.

### F-005, Coordinator and takeover simulation

Added optional coordination, membership changes, role and task transfers and simulated receipts.

**Acceptance**  Run the twelve Rust tests including late receipts, departures and stale transfer rejection. Data is in memory.

### F-006, Portable agent instructions

Authored both runtime skills and the message, membership and handover prompt collection.

**Acceptance**  Validate both skill formats. Live coding-host trials remain pending.

### F-007, Repository and sprint workflow

Established the Git baseline, sprint ledgers, workflow commands and generated skill adapters. Specified retention behaviour.

**Acceptance**  Run the workflow tests, skill drift check and full local verification. No production retention engine exists yet.

## S01, Durable local inbox

### F-063, Identify people and hosts in the terminal preview

Show a fictional username and hostname beside agent names in the native preview, with a keyboard-accessible roster and identifiable transfer targets.

**Acceptance**  Display the local binding, teammates, sender, coordinator and assignee. Test multiple local agents, repeated names across projects, narrow and colour-free layouts and handover confirmation. Do not read real host information in the sandbox.

### F-008, Separate demo and production entry points

Extract domain types, CLI routing and an explicit sandbox mode.

**Acceptance**  Keep the demo tests green. Help lists supported commands. Unsupported operations return a structured error and never open sample data.

### F-009, SQLite journal and schema baseline

Create versioned migrations for channels, agents, memberships, events, messages and outbox receipts.

**Acceptance**  Migrate a blank database and reopen it twice. Fail a transaction midway and show no partial message. Refuse an unknown future schema.

### F-010, Run one foreground daemon per user

Own the journal behind a versioned request protocol with exclusive start, status and graceful shutdown.

**Acceptance**  Start two instances against the same private directory. Only one can write. Restart after an abrupt exit, reusing the journal safely.

### F-011, Local channels and workspace bindings

Create two projects with independent agents, pinned roots and persistent channel start and stop.

**Acceptance**  Use two worktrees, a nested root and an ambiguous path. Reject ties. Restart with one channel stopped and verify the other still receives work.

### F-012, Deliver a question and reply locally

Implement scoped context, send, inbox, thread and receipt commands with an operation ID and stable parent links.

**Acceptance**  Script two sessions, replay a submission after losing its receipt, reject a changed payload and recover exactly one thread after restart.

## S02, Native daemon and live terminal

### F-013, OS-specific IPC and storage

Implement private Unix sockets and Windows named pipes with peer checks and user-specific state roots.

**Acceptance**  Exercise same-user access, disallowed peers, long paths and stale endpoints on Linux. F-065 covers macOS and Windows.

### F-014, Service install and lifecycle

Support foreground mode and opt-in LaunchAgent, systemd user service or Windows scheduled task.

**Acceptance**  Install, start, pause, stop, restart and uninstall on Linux. Repeat on macOS and Windows in F-065. An intentional stop survives login until explicit start.

### F-015, Bind CLI sessions to approved projects

Issue expiring per-client grants and enforce identity through the broker.

**Acceptance**  Verify two tools in the same checkout cannot switch senders via arguments or a TUI selection. Expired and revoked grants fail closed.

### F-016, Live channel list and thread browser

Connect Ratatui to the service and preserve selection by ID across events.

**Acceptance**  Render live messages in two views. Closing one leaves the service alive. Lost IPC displays stale data and offers reconnect.

### F-017, Real onboarding and service controls

Wire create, bind, start, stop and pause actions to the daemon with explicit results.

**Acceptance**  Test keyboard-only onboarding and a stopped channel after restart. No demo shortcut changes live data.

## S03, Private self-hosted server

### F-018, Rust server and SQLite event log

Add the serve command, migrations, readiness, ordered per-channel events and bounded write transactions.

**Acceptance**  Run a temporary server, race two appends, verify contiguous sequence numbers and recover after termination.

### F-019, Sign-in and device credentials

Integrate a configurable identity provider, browser sign-in, headless flow and OS credential stores.

**Acceptance**  Exercise expiry, renewal, locked storage and sign-out with a test issuer. Credentials never appear in logs or command output.

### F-020, Organisation and administrator grants

Bootstrap the first operator, issue device grants and enforce tenant checks at every endpoint.

**Acceptance**  Use two tenants and a revoked device. Deny cross-tenant reads and writes and protect the last human administrator.

### F-021, Private invitations and team-open membership

Add single-use invites, team-open enrolment, unique agent names and visible history policy.

**Acceptance**  Race two redemptions and duplicate names. Test a valid open join, expired invite and refusal for a different account.

### F-022, Profile and channel registry

Connect the CLI and TUI to multiple profiles, roster queries and remote channel creation.

**Acceptance**  Join a remote project while a local project runs. A failed login pauses only its own profile.

### F-064, Attribute live agent sessions to users and devices

Implement the [agent identity requirements](../experience.md) for authenticated sessions, channel rosters, message attribution, handovers, CLI JSON and terminal views.

**Acceptance**  Test two people on one host, one person on two hosts and two devices with the same hostname. Verify identity at send time survives rename and reassignment. Reject caller-supplied sender overrides. Confirm masked labels, offline state, control-character handling and cross-tenant isolation.

## S04, Reliable remote messaging

### F-023, Atomic publish and durable receipts

Record immutable messages and operation receipts with channel generation checks.

**Acceptance**  Drop a successful response and retry. Return the same ID for the same bytes and reject mismatched content.

### F-024, Ordered catch-up and cursor repair

Persist contiguous page cursors and implement snapshot recovery after cursor expiry.

**Acceptance**  Reorder pages, inject gaps and interrupt a snapshot. Restart without losing receipts or duplicating inbox rows.

### F-025, WebSocket hints and polling fallback

Multiplex change hints per profile with reconnect, bounded backoff and fair scheduling.

**Acceptance**  Drop a notification and close the socket. The next poll recovers the missing event while healthy channels keep progressing.

### F-026, Offline journal and uncertain sends

Add explicit queue consent, expiry, reconciliation, pause barriers and held drafts.

**Acceptance**  Stop during a send. A stale generation or revoked grant cannot replay a queued write. Unknown outcomes remain visible.

### F-027, End-to-end threaded conversations

Implement acknowledgement, clarification, status, answer and requester-only resolution across CLI and TUI.

**Acceptance**  Complete one thread from two machines. Reject cross-channel replies and acknowledgement loops. Silence never resolves work.

## S05, Files and operator pilot

### F-028, Bounded file spool and manifests

Snapshot files into private staging and record portable names, sizes, digests and quotas.

**Acceptance**  Test changed originals, path escapes, duplicate names, exhausted quota and interrupted staging.

### F-029, Resumable attachment transport

Add offset-checked upload, streaming download, immutable publication and cancellation.

**Acceptance**  Pause at 70 MiB in a 150 MiB upload. Resume from the durable offset, reject wrong bytes and block reads after revocation.

### F-030, Evidence inspection and recovery

Expose verification state, explicit hydration and abandoned-upload cleanup.

**Acceptance**  Reject corrupt files, preserve active reservations and prevent resolution requiring unverified evidence.

### F-031, DigitalOcean deployment package

Prepare reproducible Droplet configuration, Caddy, systemd, ingress policy, diagnostics and rollback instructions.

**Acceptance**  Validate configuration locally. Use a separately authorised pilot host to verify TLS, private listeners, restart and WebSocket reconnect.

### F-032, Off-host backup and restore drill

Create consistent backup sets, optionally encrypted, with manifests and independent revocation records.

**Acceptance**  Restore an interrupted pilot on a fresh isolated host and verify digests, access history, application version and recovery time. Backup sets are plaintext by default; encryption is optional and off by default (S5-O2). The automated drill restores into a fresh temporary data directory on the same machine, and the live restore onto a replacement Droplet is an operator runbook step recorded as an external gap (S5-O1).

## S06, Safe work and role handover

### F-033, Exclusive work claims

Add expiring leases, fencing numbers, renewals and effect checkpoints.

**Acceptance**  Race two devices for one message. Reject superseded replies and require inspection of uncertain external effects.

**Implementation evidence (S06)**  Server schema 8 and local schema 10 (server 011 and local 11 remain unused). `tests/server_claims.rs` races two open sessions on two devices for one message: exactly one 201 and one 409 `claim_held` with the winner's agent ID and server expiry, one active row and fencing 1; the loser's reply naming fencing 1 is 409 `lease_superseded` while the winner's is 201; a reply without a lease while the winner holds, including a reply to a later clarification in the claimed thread, is 409 `claim_held` naming the root holder (S6-R4), and the holder's own agent on the second device is also refused without a lease while the holding session is accepted. A second test records `intent` and `started`, releases the lease and proves the effect is promoted to `uncertain` in the same transaction, refuses the next holder with 409 `effect_uncertain`, resolves it with `not_started` and grants fencing 2. Unit tests cover entitlement, counter monotonicity across release/expiry/revocation, renewal bounds, release idempotency, effect transitions and authority, account-keyed receipts, a thread-wide claim in both directions (root to a later message and a later message to the root), and an `intent` or `started` effect on an expired lease being promoted and held even though the old holder never returns. Migration tests upgrade a real schema-7 server and schema-9 journal with backfilled work rows and no data loss. macOS and Windows are strict cross Clippy only; native acceptance is deferred to F-065.

### F-034, Optional channel coordinator

Store zero or one coordinator with a revision, assignment permissions, release and stand-down notices.

**Acceptance**  Race two candidates. Broadcast one committed change. An old receipt never removes a newer grant. Coordination grants no admin access.

**Implementation evidence (S06)**  Server schema 9 (`channel_coordinators`, `coordinator_leases`, `notice_receipts`) and no local migration (the journal stays at schema 10 from F-033; server 011 and local 11 remain unused). Migration 009 backfills one vacant row per channel with revision 0, `self_request = 1` and `lease_fencing = 0`; a failed migration leaves schema 8. `tests/server_coordination.rs` races two members for a vacant role with `self_request = 1`: exactly one 201 and one 409 `coordinator_held` naming the winner and revision, one `coordinator_changed` event and revision 1, and one receipt per active member (`activation` for the successor, `change` for the rest); then request → release → grant a third holder, a revision-1 `stand_down` acknowledgement submitted after revision 3 succeeds and the revision-3 holder is untouched; a channel admin sets `self_request = 0`, the revision is unchanged and a `policy` receipt is readable, a member's request is 403 `grant_required` and only an admin `grant` fills the role; one agent on two devices gets 409 `coordinator_lease_conflict` from the second device and 200 from the acting device; the coordinator gets 403 on an invitation, an admin member change, rename, assign and another requester's resolution. `tests/server_messages.rs` proves an events page marks only the caller's undelivered receipts at or below the fetched sequence and a second page submits no write (S6-R7). `tests/coordination.rs` reads real state through the profile worker, exercises `transition request|release|acknowledge`, the operator `coordination policy --self-request off`, the deferred budget and a local channel returning exit 2 `unsupported` for every command. Unit tests cover revision monotonicity and independence from generation, vacancy and `coordinator_held`, grant authority, the `self_request` policy, policy audit with unchanged revision, lease expiry through the heartbeat, an expired lease ended by a heartbeat and re-acquired with a new fencing number, a durable fencing counter that never reuses a number after old lease rows are removed, a stale lease ended before a grant, notice kinds, delivery marking at the page boundary, delayed acknowledgement, receipt uniqueness, the bounded read (IDs and state words only, never `effect_ref`) and failed-transaction rollback. macOS and Windows are strict cross Clippy only; native acceptance is deferred to F-065.

### F-035, Transfer proposals and consent

Implement preview, offer, request, acceptance, decline, expiry and a separate audited operator override.

**Acceptance**  Test an absent predecessor, stale preview, revoked successor and unauthorised self-promotion. Pending consent leaves current ownership intact.

**Evidence (F-035)**  Server schema 10 (S6-R1; server 011 and local 11 unused) adds `transition_previews`, `transfer_proposals`, `proposal_items`, `proposal_approvals`, `named_duties` and `override_audit`; migration 010 upgrades a real schema-9 database and a failed migration leaves 9 intact. A preview binds the actor, the exact work/duty/coordinator items and their revisions, and expires after 15 minutes; an offer or request creates one pending proposal and consumes the preview, accept/decline/cancel bind to the proposal, and a stale, expired or consumed preview is 409 `stale_preview` with nothing written. Consent is side-specific: the initiating side is preapproved, the other side must accept, and a second accept that completes both sides sets `approved` without moving ownership, revisions or claims; an accept is bound to the proposal's recorded item revisions and to the outgoing holder recorded at creation, so a drifted revision is 409 `stale_preview {reason:"revision_changed"}` and a party that acquired an item later is 403 `forbidden`, while decline and cancel may still close the proposal; a proposal expires after 24 hours and is marked `expired` with one `proposal_closed` event and receipts only on the next mutation. `handover_ref` is a committed `status` message, mandatory exactly when work or duties move: a standalone `status` covers a bundle and a `status` reply counts only in one of the selected work threads; an override may omit it only with `reconcile_required`, stored in `override_audit.scope_json` and reported per work item. The override is admin-only, preview-bound, phrase-confirmed, audited and refused inside an agent session, and its incoming side still requires the successor's accept. Named duties are admin-only and unique per channel after NFC and lowercase folding. Unit tests cover preview binding, side derivation, accept revision binding and recorded outgoing holders, expiry, `proposal_closed`, `stale_preview`, `coordinator_vacant`, `successor_revoked`, the handover warning and override exception, the standalone-or-selected-thread status scope, receipt replay/conflict and duty uniqueness. `tests/server_transitions.rs` demonstrates the absent predecessor (warn, pending, ownership and revisions intact, no `work_transferred`), a stale preview, an accept refused after the bound revision changed, a revoked successor, unauthorised self-promotion (`self_request = 0`, member request/grant refusals, a third party cannot accept the occupied role), a fully approved proposal with ownership intact, a confirmed and audited override, admin-only duties, the conditional handover warning (including a `status` reply in a selected versus unrelated work thread) and a two-sided accept. `tests/transitions.rs` proves the daemon fails closed on a local channel, refuses operator commands inside an agent session, and, in a disposable Secret Service on Linux, creates a duty and reaches the worker for preview/apply with structured remote errors under the deferred budget. macOS and Windows native acceptance is deferred to F-065.

### F-036, Transfer work and selected duties together

Move scoped work IDs, named duties and optional coordination in one transaction with an evidence checkpoint.

**Acceptance**  Lose a commit response and replay. No partial transfer, lost authorship, repeated external job or inherited credentials.

**Implementation evidence (S06)**  No migration (S6-R1): server 010 and local 10 stay current, server 011 and local 11 remain unused, and no `handover_checkpoints` table exists. The accept that completes both sides commits in the same `BEGIN IMMEDIATE` transaction that records consent and returns `state:"committed"` with each new work, duty and coordinator revision, `event_id`, `handover_ref` or null and `replayed`. `tests/server_transfers.rs` (19 tests) drops the first commit response through the test-only TCP proxy, recovers the same result through `GET /v1/operations/{operation_id}` from the target's and outgoing holder's accounts (another account gets the uniform 404), and proves exactly one `work_transferred` and one `coordinator_changed` event, one content-free hint per event, one notice per recipient (`work_changed` to the target, outgoing holder and moved root question's sender; `stand_down`/`activation`/`change` for the role), the proposal `committed`, every old claim `superseded` with a release time, the old role lease ended with a higher successor fencing number, the channel generation unchanged, the head advanced by the appended events, and unchanged message sender, attribution, session, device, grant, credential, upload, blob and attachment rows; the successor answers in its own name and a byte-identical replay returns the stored `transfer` receipt with `replayed:true` and writes nothing. Refusals: a concurrent revision advance is 409 `stale_revision` with the item IDs and no partial move; moved work with an unresolved `uncertain` effect, a live claim's `intent`/`started` effect, or an abandoned effect left on a reply in the moved thread is 409 `effect_uncertain` with holders, revisions, the claim and the effect unchanged and nothing promoted (the refused bundle rolls the promotion back), and after the holder completes the effect or the next claim promotes the abandoned row durably and an admin resolves it, the retried accept commits; a work or duty transfer without a `handover_ref` is 409 `handover_required`; a cancelled or declined proposal is 409 `proposal_closed`; two simultaneous accepts commit exactly once with one 409 `proposal_closed`; a duplicate work ID or the current holder as target is 400 `invalid_payload`. A coordinator-only transfer commits with `handover_ref:null`; an override with `reconcile_required:true` commits without a reference, carries the flag in the event payload and per work item in the read view, while the same override without it is 409 `handover_required`; a normal transfer reports `reconcile_required:false`. A work item resolved after the proposal still transfers; a duty-only transfer moves no work and invalidates no claim; a work-only transfer leaves the role and lease untouched; a work-and-role transfer without a duty moves both; a transfer after release leaves no active claim. `tests/server_coordination.rs` proves the read route shows the new holder, revision and higher lease fencing after a coordinator-only transfer. `tests/threads.rs` covers the reply table: the current holder may ack and answer, the original recipient and requester are 403 `not_requester`, the successor cannot resolve, the original requester still resolves, and the rule is unchanged without a work row; `tests/server_transfers.rs` repeats the rules over HTTP. `tests/server_transitions.rs` proves the completing accept without a reference is 409 `handover_required` with ownership intact. A `src/server/claims.rs` unit test proves the thread-scoped promotion and the unreconciled-effect lookup report an effect left on a reply in the moved thread, and that resolving it clears the hold. macOS and Windows are strict cross Clippy only; native acceptance is deferred to F-065.

### F-037, Leave, revoke and hand over

Support self-service agent departure with release or transfer, binding revocation and unassigned work.

**Acceptance**  Leave with and without a successor. Preserve held drafts. A detached client cannot resume a revoked role or remove another member.

**Implementation evidence (S06)**  No migration (S6-R1): server 010 and local 10 stay current, server 011 and local 11 remain unused; no server route or agent command is added. Leave is `action:"leave"` on the F-035 preview and apply routes, and the operator `channel leave --profile NAME --channel NAME [--successor AGENT_ID] [--yes] --json` is self-only and refused inside an agent session. `tests/server_leave.rs` (13 tests) proves: without a successor the agent's work and duty become unassigned with revision + 1, the coordinator role is vacant with revision + 1, its claims are `revoked`, its sessions ended, its membership revoked, its agent retired and its name reserved, one `member_left` event and one receipt per remaining member exist, and the channel keeps its generation and history; with a successor-initiated approved `request` that includes the role, the work, duty and role move atomically to the consenting successor with a fresh role lease, and the departing channel admin is not replaced (S6-R10); with an approved proposal that covers the work and duty but not the role, the work and duty move while the role becomes vacant with revision + 1 (S6-R9); the last agent leaves with the channel still open and zero active members; a closed session gets 409 `session_closed` on the lease and leave routes, a body naming another agent is 400 `invalid_payload`, and no route removes another member; an unconsenting successor is 409 `consent_required` with the role unchanged; a concurrent revision advance is 409 `stale_revision`; an uncertain effect is 409 `effect_uncertain`; two simultaneous leaves commit once; a preview is actor-bound and expiring, and another session's apply is 409 `stale_revision` with nothing moved; a leave apply naming an expired pending proposal marks it with one `proposal_closed` event and receipts and refuses 409 `proposal_closed {reason:"expired"}` without moving anything; and a lost commit response is recovered from the same operation ID's leave receipt with `replayed:true` and no second event or revision. `tests/leave.rs` proves a local channel returns exit 2 `unsupported` and writes nothing, the operator and agent paths fail closed there, the operator path is `operator_forbidden` inside an agent session, an unconfirmed leave is `confirmation_required`, and, in a disposable Secret Service on Linux, a synthetic queued send, held draft, `upload_progress` row and spool copy survive a confirmed departure: the queued row becomes held with `membership_revoked` and never `failed`, the held draft, progress row, spool row and spool file survive, and the channel records `membership_revoked` while the server revokes only that membership and retires the agent; a dropping proxy loses a transfer apply's commit response and its receipt lookup, so the command exits 7 `uncertain_outcome` carrying `operation_id`, exactly one proposal and one receipt commit, and `agent receipt` settles it, while a leave whose response is lost is settled from its own receipt with `state:"left"` and `replayed:true` and exactly one `member_left` event. A `src/messages.rs` unit test covers the same bulk hold without a daemon. macOS and Windows native acceptance is deferred to F-065.

### F-038, Live coordination terminal

Connect coordinator, takeover, roster and departure views to real approval and receipt state.

**Acceptance**  Exercise C, H, T, J and V across two devices. Remove simulated acknowledgements and time controls from live mode.

**Implementation evidence (S06)**  No migration (S6-R1): server 010 and local 10 stay current, server 011 and local 11 remain unused; no server route or agent command is added. The live terminal's `C`, `H`, `T`, `J` and `V` views read and write real server state through the daemon, and `L` is the local detach preview; live `V` is departure and live `L` is detach, matching the demo (S6-R11). The daemon IPC names are split: the agent commands become `agent_coordination`, `agent_transition`, `agent_transition_preview`, `agent_transition_apply`, `agent_coordination_grant` and `agent_coordination_policy` (CLI spellings unchanged), freeing `coordination`, `transition_preview`, `transition`, `coordination_grant` and `channel_leave` for the operator-only terminal commands; each derives the operator's agent from the profile binding, injects the session server-side, and refuses with `operator_forbidden` whenever an agent session is present, while a local channel answers `unsupported` and writes nothing. `H` shows pending proposals with action, target, item counts, approvals, expiry and `reconcile_required`, the caller's notice receipts with `delivered` and `acknowledged` separate, the last transition receipt through the reused `receipt` command, and uncertain effects as IDs and state words only; `A`, `D` and `C` accept, decline and cancel the operator's own proposals, and no acknowledgement is offered, so acknowledgement stays an agent CLI action. `C` offers request, release and admin grant; `T` previews exact items, revisions, approvals and the `handover_missing` warning, then applies after the typed `TRANSFER`; `J` takes a masked invitation that is never rendered; `V` previews the caller's work, duties and role with successor selection, coordinator disposition and the typed `LEAVE`; `L` shows local counts and spool bytes and hides the channel for the run after the typed `DETACH` without a server call or journal write. The coordination cache is in memory only: a per-channel snapshot block carries IDs, integers and state words, is dropped before thread previews under the shared byte budget, and reads `stale` before the first fetch, after a restart, after 30 seconds or after a catch-up change; a stale or missing read blocks mutations while reads stay available, and `R` re-reads. The demo keeps its simulation: `ACK` and the seven-day advance do nothing in live mode. `src/tui.rs` unit tests cover the live V/L meanings, demo keys as no-ops, stale reads blocking mutations but not reads, the masked invitation, detach phrase and channel hiding, transfer preview and typed confirmation, and the `operator_forbidden` display; `src/snapshot.rs` and `src/service.rs` unit tests cover the cache block fields and staleness, the per-channel block, no local block, the operator refusal paths and the deferred client budget; `tests/tui.rs` (10 tests) covers the live and demo key separation, operator refusals, `NO_COLOR` and narrow resize. `tests/tui_coordination.rs` (1 Linux PTY acceptance test) runs one server, two disposable homes, two services and two real terminals: A takes the vacant role and transfers it to B, B accepts, both read the committed receipt and separate notice states, A acknowledges the stand-down through its agent CLI and the receipt then reads acknowledged while the holder and revision are unchanged, a non-admin C shows no grant, J joins a second channel from an invitation that never appears in the captured output, V shows the departure preview and requires the typed `LEAVE`, and L detaches locally without a server call or journal write; the same test confirms `ACK` and the advance change nothing in live mode and sweeps the captured output for invitation secrets and tokens, while `src/snapshot.rs` unit tests reject reasons, effect references, opaque references and duty names in the snapshot block. PTY evidence is Linux-only; native macOS and Windows keyboard acceptance is deferred to F-065.

## S07, Channel lifecycle and remote removal

### F-039, Local detach and membership management

Separate local cache removal, device disconnect, agent leave and human account leave.

**Acceptance**  Test pending drafts, last-admin protection and local detach while offline without changing remote membership.

**Implementation evidence (S07)**  Local schema 11 (S7-R1; no server migration, server 010 stays current until F-040 adds server 011) adds `channels.detached_at`, `channels.cache_cleared_at` and rebuilds `held_drafts` with the `channel_detached` reason while copying every row and recreating `held_drafts_by_channel`; `tests/journal_schema.rs` upgrades a real schema-10 journal, preserves held drafts across the rebuild, refuses a newer/unversioned/incomplete journal and proves a failed 11 leaves 10 intact. `tests/detach.rs` (7 Linux tests, raw IPC against the real binary) proves a remote channel detaches while its profile is signed out with no server request: bindings are gone, `detached_at` is set, the server membership, channel row, generation, messages and events are unchanged, a second home keeps its binding and cursor, a restart keeps the channel detached and `channel list --all` reports `detached`, zero bindings and the last generation. A bare detach with queued/uncertain/held work is `pending_work` with `{queued,uncertain,held}`; `--keep-held` moves queued and uncertain rows to `held_drafts` with `channel_detached` and keeps payload, `staged_files`, `upload_progress` and spool files; `--discard-pending` removes them and their spool files; `--export` writes owner-only 0600 JSON files but alone still refuses. `--remove-cache` clears messages, events, attachments, cache/quarantine/temp files, upload progress, spool rows and claims, resets `last_seq` to `visible_from_seq - 1` with `state='snapshot'`, and file deletion runs on the file pool after the row transaction commits (S5-R3, S7-R7). `channel start` refuses a detached channel with `channel_detached`; `channel reattach` re-binds an explicit canonical root, clears `detached_at` and leaves the channel stopped; a channel whose server membership was revoked keeps that marker across detach and refuses reattach with `membership_revoked`; a local channel returns `unsupported` for detach and reattach. `tests/server_account_leave.rs` (5 tests) proves the account-keyed transaction revokes every active membership of the account, ends its sessions, revokes its claims, retires its agents and names, returns work and duties to unassigned with revision + 1, clears a held coordinator role to vacant with revision + 1, keeps messages and history, appends one `account_left` event and one `change` notice per remaining member, writes one `account_leave` receipt and is idempotent on replay; the last channel admin is 409 `last_admin` with nothing written until `transfer_admin_to_agent_id` names another active membership and promotes it in the same transaction; a non-member or another organisation gets the uniform 404; a `session_id` body is 403 `operator_forbidden`; an unresolved uncertain effect is 409 `effect_uncertain`; organisation `device_org_grants` stay active and no server migration or account-leave table exists. `src/service.rs` proves `operator_forbidden` for `channel_detach`, `channel_reattach` and `channel_account_leave`; `tests/cli.rs` proves the typed channel-name confirmation or `--yes`, and `postquay --help` lists the new command. The local 2 s budget applies to detach/reattach, the deferred 80 s budget to `channel account-leave`, and a lost account-leave response is settled through `GET /v1/operations/{operation_id}` or exits 7 `uncertain_outcome` carrying `operation_id`. macOS and Windows native acceptance is deferred to F-065; no platform-specific code was added.

### F-040, Archive, restore and generation fencing

Freeze grants, claims, uploads and wake requests. Restore with a fresh generation and stopped local bindings.

**Acceptance**  Archive during upload. Stale writes fail after restore. Verify isolated channels and no automatic coordinator reinstatement.

**Implementation evidence (S07)**  Server schema 11 ([src/server/schema/011_lifecycle.sql](../../../src/server/schema/011_lifecycle.sql)) adds `channel_lifecycle` (phase `open|archived|purging`, `archived_at`, `restore_deadline`, `purge_started_at`, `purged_at`, `archived_generation`, `preview_revision`, update attribution), `lifecycle_tickets` (actor-bound, one-use, five-minute expiry), `lifecycle_audit` (IDs, integers and state words, no FK to `channels`) and `refresh_credentials.authenticated_at`; it backfills phases from `channels.state` with `restore_deadline = created_at + 7 days`, and the CHECK deliberately omits `purged` (S7-R9). No local migration is added (S7-R1): the local journal stays at 11 with none of the server tables. `POST /v1/admin/channels/{id}/preview` advances `preview_revision`, mints one ticket and returns the exact `ARCHIVE|RESTORE|PURGE <name> <id8>` phrase and server-known impact; `POST .../archive|restore` runs one `BEGIN IMMEDIATE` transaction that requires an organisation or channel administrator and a sign-in inside the last ten minutes (`reauth_required`, 401, exit 5), validates the actor-bound unconsumed unexpired ticket against `channels.generation` and `preview_revision` (else 409 `stale_preview` with `reason` `consumed`, `expired` or `revision_changed`), the exact phrase (else 400 `confirmation_required`) and the phase (else 409 `lifecycle_conflict` carrying `phase`), and refuses an agent-session body (403 `operator_forbidden`). Archive CASes `open` to `archived`, advances the generation, ends every active coordinator lease while keeping holder and revision, appends one `channel_archived` event and one content-free hint and writes one `archive` receipt; restore CASes back to `open`, advances the generation again, revokes pending invitations, ends leases, clears the coordinator to vacant with revision + 1 and no new lease, and appends one `channel_restored` event plus `coordinator_changed` notices. Every old write on an archived channel is refused `channel_not_open` before any write (sends, claims renew/new, effects, coordination, transfers, joins, duties and upload reservations/chunks); a completed upload alone cannot publish, and claims are not revoked so an in-flight effect is not orphaned. Channel detail and list gain `phase`, `archived_at` and `restore_deadline`, and archived channels stay readable. `tests/server_lifecycle.rs` (7 Linux tests against the real server) covers preview/archive/restore/status, ticket reuse/expiry/revision drift, the exact phrase, `operator_forbidden`, `reauth_required`, the archive freeze list, generation fencing, coordinator lease ending and restore vacancy, `lifecycle_conflict` and content-free audit rows. `tests/lifecycle_admin.rs` runs the real binary inside a disposable Secret Service: a sign-in aged past ten minutes is refused, archive stops sync and sets `observed_state='archived'`, a send observed as archived is `channel_not_open` with exit 2 and no queue row, restore leaves the binding stopped, and an explicit `channel start` resumes. `tests/auth.rs` proves `authenticated_at` is set at exchange, copied on refresh and blank for older rows; `tests/sync.rs` proves the local journal adds no lifecycle tables; `tests/lifecycle.rs` proves a local channel returns `unsupported`. `tests/backup.rs` proves a schema-10 set upgrades to 11. The stale-laptop replay path is covered by unit tests: a `channel_not_open` refusal during queue reconciliation and in the attachment publish path is a channel-scoped hold with reason `stale_generation`, the channel records `observed_state='archived'` and `desired_state='stopped'`, queued and uncertain rows end in `held_drafts` with payload, `staged_files`, `upload_progress` and spool intact, none is `failed` or published, a later restore does not replay them, and `barrier_for` holds the remaining queue locally. Client sync tests prove lifecycle events on one page apply in sequence order (archive, restore, archive leaves the channel archived), and the snapshot route carries `phase`, so a rebuild stops an archived channel and holds older-generation work while a snapshot reporting `open` clears an observed archive to `stopped` without starting the binding. The shipped `010_transitions.sql` migration is byte-identical to its released form. Native macOS and Windows acceptance is deferred to F-065; F-041 owns purge execution and F-043 the final CLI/terminal surface.

### F-041, Resumable purge job

Implement expiry, holds, confirmation tickets, durable cleanup inventory and independent human authorisation.

**Acceptance**  Race restore against purge. Restart after partial deletion. Reveal held backups and open file handles honestly.

**Implementation evidence (S07)**  Server schema 12 ([src/server/schema/012_purge.sql](../../../src/server/schema/012_purge.sql)) adds `purge_jobs` (durable job ID, channel and organisation IDs, actor, generation, phase `requested|revoking|draining|inventory|deleting|rescanning|verifying|completed|failed`, checkpoint JSON, optional second approver, timestamps, outcome, error class and report JSON, with one active job per channel), `purge_inventory` (content-free item kind and opaque ID, size and recorded time, cascading from the job), `purge_approvals` and `channel_tombstones` (channel and organisation IDs, generation, archive/purge/purged timestamps, outcome and audit reference; no foreign key to `channels`). Migration 012 rebuilds `lifecycle_audit` to accept `purge_approve` and recreates the `events`, `messages`, `blobs` and `message_attachments` delete triggers so deletion is permitted only while the channel is `purging`; every other delete still raises the immutable error. No local migration is added (S7-R1): the local journal stays at 11. `[lifecycle]` config carries `restore_window_seconds` (minimum 604800), `legal_hold`, `retention_seconds` and `second_approver`. The purge preview after the deadline refuses before it with 409 `purge_blocked` (`reason` `legal_hold`/`retention`/`second_approver`, `earliest_purge_at` for retention); a distinct active human administrator approves the same ticket when configured; the request requires a fresh sign-in, the one-use ticket and the exact `PURGE <name> <id8>` phrase, and CASes `channel_lifecycle.phase` from `archived` to `purging` in the same `BEGIN IMMEDIATE` transaction as restore, so exactly one wins and the loser gets 409 `lifecycle_conflict` carrying `phase`. The durable job runs `requested → revoking → draining → inventory → deleting → rescanning → verifying → completed|failed`, one short writer transaction per phase or batch; file deletion and the post-deletion scan run on a blocking task and never inside the writer. `draining` waits for the server's active download-stream count and every unexpired `maintenance/lease-<id>.json`, recording `waiting_on`, `held_backups`, `held_backup_latest` and `open_streams`; `inventory` commits before references disappear; `deleting` walks the FK-safe table order in bounded batches; `verifying` requires zero live rows, staged bytes and payload files, then writes the report, one `purge_complete` audit row and one content-free tombstone before deleting the channel and lifecycle rows. The job, inventory, audit and tombstone survive the channel deletion. A nonzero verification fails the job with `error_class:"verification_failed"`, keeps the phase `purging`, writes no tombstone and resumes from its checkpoint, restarting at the first deletion table when live rows remain and at the rescan when only files remain. A file-deletion, rescan or step error records `failed` with a content-free `error_class` (`file_delete_failed`, `rescan_failed` or `step_failed`) and a report of the files and bytes that remain, stops the worker instead of retrying every tick, and keeps the failing phase so a restart repeats that step; every non-completed job (including `failed`) resumes at server start before readiness, so a restart after partial deletion continues without a second deletion pass or tombstone. The report separates `live_rows`, `staged_bytes`, `payload_files`, `open_file_handles`, `held_backups`, `sqlite_free_pages`, `wal_bytes`, `sweep_checkpoint`, `snapshots:"unknown"` and `off_host_backups:"unknown"`; it never claims physical erasure. While `purging`, every data route is 409 `channel_not_open` and restore is refused `lifecycle_conflict`; `GET /v1/admin/jobs/{job_id}` stays readable to a channel or organisation administrator in the job's organisation, and another organisation gets the uniform 404. `tests/server_purge.rs` (8 Linux tests against the real server) proves the deadline block with `earliest_purge_at` and no ticket, legal hold and second-approval refusals, the second phrase and wrong/expired/aged confirmations with nothing written, the restore-vs-purge CAS race with exactly one winner and the loser's `lifecycle_conflict`, the purging data-route freeze, a held backup drain with `held_backups`/`open_streams`, the content-free inventory and tombstone, the honest residual report, the uniform 404 for another organisation, authority and `operator_forbidden`, a restart after a partial deletion that resumes and inserts exactly one tombstone, and a Unix-gated unremovable channel file that fails the job with `error_class:"file_delete_failed"` and the remaining file and byte counts, stops the worker from retrying, writes no tombstone, and completes with exactly one tombstone after the permission is fixed and the server restarted. `tests/purge_job.rs` runs the real binary inside a disposable Secret Service: `postquay job status` reports progress through the profile worker, the terminal `removed` outcome, the separate report fields, a uniform 404 for a random job ID and no subject, body or path leakage. Unit tests cover the fixed report field list, the exact phrase, retention arithmetic, a distinct active human approver, deletion outside `purging` still refusing immutable rows, FK-safe deletion with agent references, the per-channel download-stream count, the `[lifecycle]` config validation, schema-11-to-12 migration, a failed 012 leaving 11 intact, an incomplete 12 refused, the route count, the three new handlers, a file-deletion failure that records `file_delete_failed` with residual counts and resumes the file step, a verification failure with live rows that resumes at the first deletion table and deletes them, a file-only verification failure that resumes at the rescan, a step failure that keeps its failing phase, a late failure that never rewrites a terminal job, and an unknown failure class stored as `step_failed`. `tests/backup.rs` proves a schema-6 set migrates forward to 12; `tests/server_lifecycle.rs` asserts server 12 and no local lifecycle/purge tables. Native macOS and Windows acceptance is deferred to F-065; F-042 owns client-side purge handling and backup reconciliation and F-043 the final CLI/terminal surface.

### F-042, Deletion records and backup reconciliation

Replay tombstones before restoring access and quarantine obsolete client operations.

**Acceptance**  Restore a pre-purge backup. No deleted channel content becomes accessible and reused names receive new IDs. A device whose cursor is ahead of a restored server detects the regression, quarantines its unacknowledged operations and rebuilds without skipping new messages.

**Implementation evidence (S07)**  Local journal schema 12 ([src/schema_012.sql](../../../src/schema_012.sql)) adds `sync_quarantine` (PK `(channel_id, operation_id)`, sender/operation/message IDs, generation, digest, replay payload, staged manifest, original queue state and reason, and a quarantine reason `server_regression|generation_regression|channel_purged`) with `sync_quarantine_by_channel`; it recreates `channels_generation_monotonic` so only a regression statement carrying `last_error='server_regression'` may lower a generation, and it does not rebuild `held_drafts`. `src/sync_quarantine.rs` moves every queued, uncertain and held row into quarantine in one `BEGIN IMMEDIATE` transaction, deletes local events above the restored head, rewinds `last_seq` to the member's visible boundary but never above the restored head, sets `state='snapshot'`, keeps local accepted messages and receipts, and sets the restored generation. `src/sync.rs` detects a page or snapshot head below the local cursor, or a generation below the local generation, before the duplicate and silent-complete branches; the daemon quarantines and schedules the snapshot rebuild instead of rewinding silently. `GET /v1/channels/{channel_id}/tombstone` answers with IDs, generation and timestamps only: a live channel is `200` with `outcome:"present"` only to an active channel member, a purged channel is `200` with `outcome:"removed"` to any active organisation member (the purge deleted the memberships), and a non-member, another organisation, a revoked membership or an unknown channel is the uniform `404` (S7-R6). On start, reconnect and re-login the daemon probes every running channel and every channel with pending rows before queue replay; a `200 removed` tombstone stops the channel, deletes its bindings, moves queued/uncertain/held rows to quarantine with `channel_purged` while keeping spool and `upload_progress`, sets `observed_state='purged'` and suppresses notifications; a `404` marks `membership_revoked` and holds replay without cleanup; an inconclusive answer retries with a backoff. A purged channel can never be restarted or reattached (`channel_purged`, exit 3) and `queue resubmit` refuses `server_regression` (exit 6) and `channel_purged` (exit 3); `queue list` gains `quarantined`/`quarantined_count` with IDs, state and reason only, and `queue discard` removes a quarantined row and its `upload_progress` by full operation ID. F-032's backup now exports the real `channel_tombstones` as a versioned `deletions.jsonl`, records `deletions_available:true` and `deletions_count` in `manifest.json`, and `postquay backup deletions --config PATH --out FILE` writes that versioned log from a read-only connection at mode 0600 (S7-R10). `postquay backup restore` requires the separately replicated log with `--deletions PATH`, because the set's own log is complete only up to the moment of the backup: it is merged and reported as `deletions_independent:true`. The explicit `--no-independent-deletions` accepts a history only as complete as the set, is reported as `deletions_independent:false` and printed as a warning, and never rescues a set that predates the tombstone export. Restore refuses `deletions_unavailable` with neither input, `invalid_backup_arguments` when both are supplied and `deletions_invalid` for a malformed record, reports `deletions`, `deletions_available`, `deletions_independent` and `deletions_pending`, writes `pending-deletions.jsonl` (0600) into the restored tree before the rename, and leaves `deletions-applied.jsonl` after the server applies it. The server applies every pending record before readiness through `purge::reconcile_deletion`, which reuses the F-041 revoke/delete/file routine, verifies zero rows and files, inserts the tombstone and refuses to serve (`deletions_invalid`) on any leftover; the readiness line carries `deletions_applied` and `deletions_unverified:false`. `tests/backup.rs` proves the real binary exports a 0600 deletion log, refuses a restore with neither `--deletions` nor the explicit `--no-independent-deletions` without writing a serveable directory, restores and reports `deletions_independent:false` with a warning under the override, refuses both flags together, merges an independent log into the restored tree, refuses a malformed record, and applies a pending purge before serving (channel and message rows, files and tombstones checked, applied log renamed). `tests/server_deletions.rs` proves a real purge reaches a later backup's `deletions.jsonl` with `deletions_count`, the restored server reports `deletions_applied` before readiness, and a reused display name gets a fresh channel ID with no old message, event, membership or invitation. `tests/restore_regression.rs` proves a restored server reports a head below a device cursor and replays a new message that reuses an already-passed sequence exactly once. `tests/server_purge.rs` proves the tombstone route's channel-membership check and its `present`/`removed`/uniform-404 answers. `tests/queue.rs` proves quarantined rows are listed by IDs and reason only, discarded by full operation ID, and refused by `queue resubmit` with `server_regression` (exit 6) or `channel_purged` (exit 3). Unit tests cover schema 12 migration and incomplete refusal, head/generation/snapshot regression detection before the duplicate and silent-complete branches, the regression quarantine and generation rewind bounded by the restored head, the purge quarantine keeping history, the daemon quarantine and snapshot rebuild delivering a reused sequence once, a 404 holding rows and stopping sync without cleanup, an inconclusive tombstone answer never stopping or cleaning up, and `queue` discard of a quarantined row. Native macOS and Windows acceptance is deferred to F-065; F-043 owns the final CLI/terminal surface beyond `backup deletions`.

### F-043, Lifecycle CLI and terminal

Show impact previews, confirmation, job progress, pending devices and residual retention.

**Acceptance**  Attempt offline admin actions, stale confirmations and a simulation key in live mode. All fail safely.

**Implementation evidence (S07)**  F-043 adds no server route and no migration (S7-R1): it consumes the F-039–F-042 lifecycle IPC and routes. The CLI (`src/cli.rs`) now exposes `channel detach --profile NAME --channel NAME [--keep-held|--discard-pending] [--export DIR] [--remove-cache] [--yes] --json`, `channel reattach ... [--root PATH] [--agent NAME] --json`, `channel preview --action archive|restore|purge`, `channel archive|restore|purge --ticket TICKET --confirm PHRASE`, `channel purge-approve --ticket TICKET`, `channel status` and `job status JOB_ID`; detach and reattach are local 2 s commands that submit no worker request, while the remote lifecycle commands use the 80 s deferred budget. Archive, restore and purge never accept `--yes`: a missing phrase on a non-TTY is `confirmation_required` (exit 2), a wrong phrase is refused locally, a stale/expired/consumed ticket is `stale_preview` (exit 6) with `reason`, a restore-vs-purge loser is `lifecycle_conflict` (exit 6) with `phase`, a blocked purge is `purge_blocked` (exit 2) with `reason`/`earliest_purge_at`, a purged channel is `channel_purged` (exit 3), a detached channel refuses start with `channel_detached` (exit 2), pending work refuses detach with `pending_work` (exit 2), and a regression is `server_regression` (exit 6); an offline read is retryable `remote_unavailable` (exit 4) and a mutation that may have committed exits 7 `uncertain_outcome` with `operation_id`. The help text states that `--export` carries the send fields and the staged manifest only, never attachment bytes, and that `--keep-held` preserves spool files. `src/service.rs` adds the IPC handlers `channel_purge`, `channel_purge_approve` and `DeferredKind::PurgeApprove`, refuses lifecycle commands inside an approved agent session with `operator_forbidden`, refuses a local channel with `unsupported`, and propagates the server's content-free `reason`/`earliest_purge_at`/`phase` through `WorkerFailure::RemoteDetailed`; a purged channel is refused locally before any remote call. `src/workers.rs` and `src/client/http.rs` add the purge/approve worker request, outcome and HTTP calls. `src/server/lifecycle.rs` extends `channel status` with `unconfirmed_devices`, `pending_invitations`, the latest `purge_job` summary and the `residual` subset (no new route or table). `src/snapshot.rs` carries detached/cache-cleared markers, quarantined counts and the lifecycle block; `src/tui.rs`/`src/ui.rs` add the live `Y` lifecycle screen with `A` archive, `O` restore and `P` purge previews, `R` re-read, a 30 s stale gate that blocks mutations but not reads, phrase-only forms, job progress, pending/unconfirmed devices and residual retention; `L` is the persistent F-039 detach and leaves the channel hidden for the run and detached after restart, and demo `ACK`/advance keys are no-ops in live mode. Tests: `tests/cli_lifecycle.rs` (real binary, disposable Secret Service) covers offline detach/reattach, previews, wrong/expired tickets, `purge_blocked`, status fields, `job status`, offline reads/mutations and no local queueing; `tests/tui_lifecycle.rs` (Linux PTY, real server and disposable Secret Service) covers `Y`, `A`/`O`/`P` previews with typed-phrase refusal, persistent `L`, stale read blocking mutations but not reads, demo-key no-ops, the content sweep and the durable detach after a service restart; `tests/exit_s07.rs` runs the S07 exit demonstration (desk/laptop, archive while the laptop is offline, restore, deadline fixture edit, purge, stale replay held/never published, pre-purge backup with independent `--deletions`, reused name with a new ID and no purged content served); `tests/cli.rs`, `tests/tui.rs`, `tests/tui_coordination.rs`, `tests/service.rs`, `tests/lifecycle_admin.rs` and `tests/lifecycle.rs` cover the routes, help, IPC names, operator refusal, deferred budget and confirmation changes. Time passes only through `FixedClock` unit tests or editing a stopped server's SQLite fixture (S7-R11); there is no production clock hook. Native macOS and Windows keyboard acceptance is deferred to F-065.

## S08, Trim old messages locally and remotely

### F-044, Retention eligibility and preview

Plan a scoped cutoff with stable high-water mark, whole-thread selection, reason counts and reclaimable bytes.

**Acceptance**  Verify strict UTC boundaries, new replies, open and pinned work, legal holds, dedup receipts, in-flight transfers and shared files.

**Evidence**  One pure engine (`src/retention.rs`) derives thread state from ordered events and counts every exclusion as a named reason with a precedence; `src/server/retention.rs` and `src/server/schema/013_retention.sql` add the server preview, one-use ticket, content-free audit, `channel_retention` revision and `messages_by_thread`. Eligibility compares server time only (S8-R5): the server reads `messages.created_at`, the client reads the ingested `message_published` event's `created_at`, and a message with no published event is never eligible. The server adapter reads the published events once in sequence order bounded by the high-water mark and then reads messages through `messages_by_thread`; the local adapter does the same in one journal read transaction. A preview or the retention status read requires an active human (`kind='human'`) channel or organisation administrator, so a workload account is refused `operator_forbidden` before any channel lookup; the server phrase is `TRIM <name> <id8> <count>` (first eight channel UUID characters, S8-R3), and `devices[].unconfirmed` means not seen within the 300 s presence window. In-module unit tests cover the strict cutoff, a reply at the boundary, a sequence above the high-water mark, resolved vs open/acknowledged/waiting/blocked/answered, standalone status, reserved pinned/disputed, each barrier reason, a departed requester, one shared blob counted once, untouched receipts, a remote message whose device time is old but whose server event time is at the cutoff, and a message with no published event. `tests/server_retention.rs` proves the admin/re-auth/session/archive/404/legal-hold gates, a workload organisation and channel administrator refused on preview and status without writing, one confirmed and one unconfirmed device, the phrase and ticket binding, the empty no-ticket preview, the content-free audit and `retention_revision` on pages. `tests/retention_eligibility.rs` and `tests/cli.rs` cover the documented CLI spelling and validation; `tests/service.rs` covers the IPC `history_preview` validation and the local-channel `unsupported`; `src/tui.rs` covers the `Z` History screen and its content-free rendering; migration tests cover the 12→13 backfill, the trigger and a failed 013 leaving 12. Server 013, no local migration; native macOS and Windows acceptance is deferred to F-065.

### F-045, Local cache trimming

Remove eligible cached bodies and unused files on this device only, keeping durable cursor and eviction markers.

**Acceptance**  Trim offline and restart. Another device retains history. Normal sync respects eviction. Explicit retrieval succeeds only while remote data exists.

**Evidence**  Local schema 13 adds `messages.remote_seq`, `messages.evicted_at`, `messages.eviction_reason`, `channels.retention_revision` and `local_trims`; there is no server migration. Whole-thread eviction clears `subject`, `body` and `manifest_digest` into content-free placeholder rows that keep IDs, kind, timestamps, attribution and thread links, deletes the thread's attachment rows and schedules cache and quarantine file removal on the file pool after the row transaction commits; attachment-only eviction resets a row to `remote` with no cache path. The engine excludes local-only, purged and revoked channels, spool files, queued/uncertain/held work and verified evidence cited by a local resolution or `work_transferred` event (`handover_evidence`). `history apply --preview` consumes one 15-minute in-memory ticket, recomputes eligibility at the recorded cutoff and high-water mark, refuses `stale_preview` (exit 6) on a missing, expired or changed ticket, applies one thread per short transaction and reports counts, cache bytes remaining, SQLite free pages and WAL bytes only. Catch-up and snapshot repair preserve placeholders (`INSERT OR IGNORE`) and only fill a missing `remote_seq`; pages update `channels.retention_revision`; the startup sweep removes leftover unreferenced cache files. Explicit `history retrieve` uses the optional `thread_id` filter on the existing events route, rehydrates one thread in one transaction with attachments as `remote`, answers `already_present` for a thread that was never evicted, and maps an absent or retired thread to 410 `content_unavailable` (exit 3). `tests/local_trim.rs` proves an offline apply and restart, cleared content, deleted files, preserved events/cursor, a second home untouched, the startup sweep, attachment-only reset, a readable new reply, the local/purged/revoked refusals and a stale ticket. `tests/sync.rs` proves a snapshot repair never re-downloads an evicted body and an online retrieval rehydrates one thread, refuses an absent thread with `content_unavailable` and reports `already_present`; `tests/server_retention.rs` proves the events `thread_id` filter and its 410; `tests/service.rs` proves the `history_apply`/`history_retrieve` IPC names, exits and content-free envelopes; `tests/cli.rs` proves the exact spellings; `src/tui.rs` and `tests/tui.rs` prove `F` previews and applies without rendering content. Native macOS and Windows acceptance is deferred to F-065.

### F-046, Authorised server history trim

Require an online administrator, fresh scoped confirmation and a checkpointed deletion job distinct from channel purge.

**Acceptance**  Invalidate a stale preview, restart mid-batch and reject a concurrent reply to a retired thread. Preserve channel ID, members, roles and new work.

**Evidence**  Server schema 014 adds `trim_jobs`, `trim_items` and `message_retirements`, rebuilds `message_receipts` and `claim_fencing_counters` without their foreign key to `messages`, and recreates the content-free delete triggers so deletion is permitted only while the channel is `purging` or narrowly for a thread item of a `retiring` trim job (and for a `reclaiming` job's unreferenced blob). `src/server/retention.rs` runs the checkpointed `requested → retiring → reclaiming → verifying → completed|failed|cancelled` job, rechecks eligibility at start (`candidate_changed`), rechecks that an operator actor still qualifies (`operator_revoked`), expires owning uploads before deleting unreferenced blobs, and writes one content-free `history_retired` event, one revision bump and one `trim_complete` audit row on completion. `POST /v1/admin/channels/{id}/history/trim`, `POST /v1/admin/jobs/{id}/cancel` and the extended `GET /v1/admin/jobs/{id}` expose the operator surface; every history route refuses a workload account and an agent session (`operator_forbidden`, S8-R12). A retired message keeps a `message_retirements` row carrying the revision the job publishes at completion (so F-047's `after_revision` feed sees the job that moved a device from revision N to N+1) and a `retired:true` marker on `/events` and `/snapshot` pages with IDs and attribution only, so a current client ingests it without failing; a retired marker for a message this device never cached becomes a content-free placeholder (`evicted_at` set, `eviction_reason='server_retirement'`) with no attachment row, the cursor advances and retrieval answers `content_unavailable`, while `INSERT OR IGNORE` never overwrites an existing full copy (F-047 clears it). A reply to a retired parent is 409 `thread_retired`, a reused ID is 409 `operation_conflict` and a byte-identical replay still settles from its receipt. `tests/server_trim.rs` proves preview/apply/status/cancel, the legal-hold and stale-preview refusals, a restart mid-`retiring` without a second event, content-free records and the retained receipt; `tests/server_messages.rs` proves the retired reply, replay and reused-ID cases; `tests/sync.rs` proves a device with no local copy ingests a retired marker as a `server_retirement` placeholder, advances the cursor and refuses retrieval with `content_unavailable`, and `tests/server_trim.rs` asserts the retirement rows carry the published revision; `tests/trim_job.rs` proves the real-binary Linux `history status`/`history cancel` flow; migration tests prove the 13→14 rebuild, row preservation, FK absence, scoped triggers and a failed 014 leaving 13. Native macOS and Windows acceptance is deferred to F-065. Server 014, no local migration; F-047 owns device-side clearing.

### F-047, Offline and backup convergence

Apply deletion ranges and exceptions before replay, file hydration, snapshot delivery or backup recovery.

**Acceptance**  Reconnect a stale client and restore an old snapshot. Retired payloads stay gone and legitimate new messages are delivered once.

**Evidence**  Local schema 14 (no server migration, S8-R1): `src/schema_014.sql` rebuilds `held_drafts` with the durable `thread_retired` reason, copying every row and recreating `held_drafts_by_channel`, and adds `channels.retirement_applied_revision` (default 0); migration tests prove the 13→14 rebuild, row preservation, the reason CHECK, the index and a failed 14 leaving 13 intact. `src/server/retention.rs` adds the member-only `GET /v1/channels/{channel_id}/retirements?after_revision=N[&after_message_id=M]` feed, which returns `{channel_id, retention_revision, records:[{message_id, thread_id, retired_at}], next_after_revision, next_after_message_id, complete_through_revision, has_more}` with IDs and timestamps only, ordered by `(retention_revision, message_id)` and bounded to 100 records or 512 KiB per page. A revision group larger than one page is split by the secondary `after_message_id` cursor; `next_after_message_id` is null at a group boundary and `complete_through_revision` is the highest revision every record of which has been returned, so a large trim job's group is deliverable without skipping or duplicating a record. A non-member, another organisation, a revoked membership or an unknown channel is the uniform 404. `src/service.rs` adds the retirement barrier: on start, reconnect and re-login the daemon probes the tombstone, then fetches the feed before any queue replay, ingest or snapshot delivery, and again when an events or snapshot page reports a higher `retention_revision` (the page is discarded and refetched after the feed applies); replay waits for both `purge_checked` and `retirement_applied`. `src/sync.rs::apply_retirements` applies one page in one journal transaction: each retired message loses `subject`, `body`, `manifest_digest`, `evicted_at` is set and `eviction_reason='server_retirement'`, its `message_attachments` rows are deleted and their cache and quarantine files are handed to the file pool after the commit, while events, receipts, actor columns, thread and parent links and the cursor stay and the generation does not change; every queued, uncertain or held reply whose own message, parent or thread is retired moves to `held_drafts` with `thread_retired`, keeping its payload, `staged_files`, `upload_progress` and spool copy, and is never failed or dropped. The applied cursor advances only to `complete_through_revision`, so a mid-group page is applied without claiming a revision it has not fully seen and the remainder is fetched with the secondary cursor until `has_more:false`, and re-applying a record is idempotent (S8-R8 keeps a placeholder empty and only an explicit `history retrieve` rehydrates). `queue resubmit` refuses a `thread_retired` draft (exit 2) and `queue discard` removes it with its `upload_progress`. The deletion log gains `message_retired {channel_id, org_id, message_id, thread_id, retention_revision, retired_at, job_id}`, validated like `channel_purge`; `read_tombstones` reads `channel_tombstones` and, when schema 014 carries it, `message_retirements`; `backup create` writes both variants into `deletions.jsonl` and `postquay backup deletions` exports both at mode 0600, while `deletions_available` stays tied to `channel_tombstones` and `deletions_count` counts both; a malformed record is `deletions_invalid`. On restore, before readiness, a `message_retired` is applied through a synthetic `source='restore'` trim job that populates `trim_items` so the 014 scoped delete triggers permit deletion (S8-R7), deletes the thread's messages, attachments and now-unreferenced blobs and files, inserts the `message_retirements` rows, bumps `channel_retention.revision` to `MAX(current, record revision)`, removes the synthetic job and its items, and verifies nothing remains; a leftover retired row or file refuses to serve (`deletions_invalid`). The job deletes each retired blob file before its `blobs` row so a stopped restore re-applies the pending record and re-selects the same blob, and a restored database that still carries an active trim job marks it `failed` with the content-free `restore_superseded` class so the worker resumes nothing for it. A device whose retention revision is ahead of a restored server is held aside as `server_regression` and never rolled back (S8-R9 keeps purge history readable while retirement clears connected copies; local-only channels are unaffected and agents are excluded from history commands, S8-R12). `tests/server_deletions.rs` proves the member gate, the another-org 404, the content-free feed and the restore path; `tests/retirement_convergence.rs` runs the real server and daemon inside a disposable Secret Service and proves a reconnected offline client clears the retired body and attachments, holds its reply `thread_retired`, reports the applied cursor, refetches idempotently after a restart and delivers a legitimate new message once through a snapshot rebuild; `tests/restore_regression.rs` proves a post-trim backup carries the retirement records, a restored pre-trim server applies them before readiness and serves no retired content, and a reconnecting device receives the exact records; `src/backup.rs`, `src/server/purge.rs` and `src/sync.rs` unit tests cover both deletion variants, the combined export and restore count, merge identity, the restore apply, the absent-channel no-op, the immutable non-item row, clearing content and attachments, holding a reply, a partial page, a malformed feed and a stale page; `src/server/retention.rs` and `src/server/purge.rs` unit tests stop between the reclaiming plan and the file removal for the trim and restore paths and prove the file is gone after the next run, prove an unexpired lease hands the blob to the F-030 sweep without orphaning it, and prove a restored active job is superseded and never resumed. Native macOS and Windows convergence acceptance is deferred to F-065.

### F-048, Retention controls and automation

Offer separate CLI and TUI settings, optional schedules, policy preview, cancellation and last-job results.

**Acceptance**  Test disabled defaults, owner-approved periodic local cleanup, distinct admin opt-in for server cleanup, missed runs and visible partial failures.

**Evidence**  Server schema 015 ([src/server/schema/015_retention_policy.sql](../../../src/server/schema/015_retention_policy.sql)) adds `retention_policies` with one row per channel (channel and organisation IDs, `enabled`, minimum age, maximum batch threads and bytes, interval, grantor account, grant and expiry, revocation actor and time, last run, next due, last job, `last_outcome` `completed|failed|cancelled|paused`, pause reason, a bounded content-free `last_report_json` and `updated_at`) and two indexes; local schema 15 ([src/schema_015.sql](../../../src/schema_015.sql)) adds a separate `retention_policies` row for this device and `retention_policy_audit` with the literal `local_operator` actor and actions `policy_enable`, `policy_update`, `policy_disable`, `policy_run` and `policy_pause`. Both scopes default off; a local rule never reads, writes or promotes a server policy and makes no server call. The server route `POST /v1/admin/channels/{channel_id}/retention/policy` accepts `{operation_id, action:"grant"|"update"|"revoke", min_age_seconds?, max_batch_threads?, max_batch_bytes?, interval_seconds?, expires_in_seconds?, confirm}`; a grant, update or revoke requires an active human channel or organisation administrator, a fresh sign-in within 600 seconds and the exact `POLICY <name> <id8> <min_age_days>` or `POLICY <name> <id8> REVOKE` phrase, a `session_id` body is `operator_forbidden`, another organisation is the uniform 404 and a missing or wrong phrase is `confirmation_required`. Defaults are 90 days, 100 threads, 512 MiB, weekly and a 30-day grant expiry; one `BEGIN IMMEDIATE` writes the row, one `retention_audit` row (`policy_grant`, `policy_update` or `policy_revoke`) and one account-keyed `retention_policy` receipt. An update keeps the grantor, grant time and expiry unless replaced, and the last run, job, outcome and content-free report; when the grantor no longer qualifies as a human administrator it is refused `retention_blocked` with reason `operator_revoked` (exit 2), so the administrator issues a new grant that records them as the grantor. `GET` on the same path returns the policy and an on-demand estimate computed by F-044's engine without minting a ticket. At start and hourly the server scheduler re-checks each due, enabled, unexpired, unrevoked policy's grantor, pauses visibly with `operator_revoked`, `grant_expired`, `legal_hold` or `volume_exceeded` and creates no job when the estimate exceeds the configured batch or bytes, skips an archived or purging channel, and otherwise creates one `source='policy'` trim job through F-046's engine with a system-issued preview bound to the current retention revision, one `policy_run` audit row and `next_due_at = now + interval_seconds`, so a missed slot runs once and never once per missed slot. Completion, failure and cancellation write `last_outcome`, `last_report_json` and, on failure, a pause reason. The local scheduler runs at start and hourly through F-045's apply path with `trigger='schedule'`, records `last_trim_id` and a content-free report, pauses on a volume spike, a partial failure or an unavailable local channel and collapses missed slots to one run. `postquay history policy`, `history policy status` and `history cancel` expose both scopes; `history policy --scope local` keeps the 2 s journal budget while `--scope server`, a server status read and cancel join the deferred 80 s budget, and every policy command is refused inside an approved agent session with `operator_forbidden` (S8-R12). The terminal `Z` History screen keeps `F` for local free space and adds `T` to preview and apply a server trim with the exact `TRIM` phrase, `G` to open both policy forms, `C` to cancel a running job and `R` to re-read; it shows enabled state, age, interval, maximum batch, grantor, grant and expiry, next due, last run and residual, pause reason, the current estimate and the last job's phase and report, never a body, subject, name, label, path or token, and a read older than 30 seconds or missing after a restart reads `STALE` and blocks `T`, `G` and `C` mutations until `R`. `tests/retention_policy.rs`, the `src/server/retention.rs` policy unit tests and the `src/service.rs` scheduler unit test prove both scopes default off, a local policy enabled and run once after two missed slots through the scheduler with its audit and result, a server grant requiring admin, a fresh sign-in and the phrase, a local rule never creating a server policy, a single run after missed slots, a volume pause with `volume_exceeded`, an expired grant pause, an operator-revoked pause, revoke stopping future runs, a cancelled job recording `last_outcome='cancelled'`, an update refused `operator_revoked` when its grantor no longer qualifies while a new grant resumes the policy, an update keeping the last run, job, outcome and report so a cancelled policy job still records its outcome, content-free reports, the uniform 404 and `operator_forbidden`; the migration unit tests prove 14→15 and that a failed 15 leaves 14; `tests/cli_retention.rs` proves the exact spellings, exit mappings, budget split and content-free output; `tests/tui_retention.rs` proves the Linux PTY History keys, policy form, stale gate and no content; `tests/exit_s08.rs` runs the S08 exit demonstration with one real server and two real homes: the laptop trims its local cache while its channel is stopped, the desk's server copy stays full, a pre-trim backup is created, the desk trims the server after a fresh sign-in and preview ticket, the returning laptop clears the retired copies, holds its queued reply `thread_retired` without publishing and receives a legitimate new message exactly once, the deletion log carries no content, and the pre-trim backup restored with `--deletions` serves no retired content on the server or either device. Time moves only through `FixedClock` unit tests or editing a stopped server's SQLite fixture (S8-R11); there is no production clock hook. Server 015 and local 15; native macOS and Windows keyboard acceptance is deferred to F-065.

## S09, Coding-host operations

### F-049, Versioned agent command contract

Provide structured stdin, scoped permissions, capability discovery, receipts, error codes and bounded waits.

**Acceptance**  Run contract fixtures against the daemon. Unknown commands fail without fallback to a demo or another identity.

**Implementation evidence (S09)**  `src/contract.rs` is the single source for the documented verbs, their session actions, the per-verb stdin allowlists, the limits and the capability block; `src/domain.rs` adds `PROTOCOL_MINOR = 1` while the envelope `version` stays 1, and `ErrorBody::exit_code` documents `unsupported_command` and `unsupported_protocol` at exit 2. `agent context --json` publishes `protocol {major, minor}`, `commands` (documented verbs ∩ grant ∩ binding capability), `limits` and `features`, so a host discovers the shipped surface from one read; a local channel advertises only local verbs, a remote profile channel adds claim, lease, effect, coordination and transition. `inbox` gains `--open` (excludes only derived `resolved`), `--limit` (1..=100, default 20), a `base64url(channel_id|agent_id|seq)` cursor validated against the session's channel and agent, `next_cursor` and `head_seq` (highest addressed event sequence, 0 when none). `wait` is a bounded deferred command: the accept loop polls every 250 ms, rechecks the live session and the current binding/membership/generation, and returns the next addressed item above `--after-seq` (default: the head) as `{message_id, thread_id, kind, requires_response}` only, or `{reason:"timeout"}` after 1–300 seconds (default 30) on a `SECS + 5 s` client budget; a stopped channel, revoked session or expiry returns its documented error and is never disguised as a timeout, and `MAX_PENDING_WAITS = 8` bounds the daemon with `service_busy` (exit 4). `session::ACTIONS` gains `wait`. The CLI reads stdin only with `--stdin`, applies the per-command allowlist before dispatch (a safe unknown field is named, arbitrary text is never echoed), and mints and echoes `operation_id` for claim, renew and release; the daemon echoes it in renew and release success data. An unknown verb or argument shape is `unsupported_command` at exit 2 (an unsupported argument shape names `postquay agent context --json`), and `session launch`-independent raw requests keep `unsupported_protocol`. `action_not_allowed` is unreachable through the shipped daemon because every grant carries all actions; it is covered at `validate_session_context` unit level. No migration is added (S9-R1: server 001–015 and local 001–015 stay byte-identical). Tests: `tests/agent_contract.rs` runs the JSON fixtures in `tests/fixtures/agent_contract/` against one disposable daemon (context block, inbox open/limit/cursor/head, thread, send/reply/resolve, receipt, wait, local claim/renew/release/effect/coordination/transition refusals, session_required and unsupported_command); `tests/agent_wait.rs` covers timeout, new item, channel stop, session revoke, `--after-seq` skip, 0/301 refusal and a concurrent `service status` under 2 s; `tests/cli.rs` covers parsing, no-block stdin gating with an open pipe and per-command unknown-field refusal; `tests/session.rs` asserts `wait` in the grant actions; `tests/claims.rs` asserts minted/echoed operation IDs and `not_found` for an absent lease; `tests/service.rs` asserts the eight-wait bound and `service_busy`. Documentation is updated in `README.md`, `docs/agents.md`, `docs/system.md`, `docs/coordination.md` and `skills/postquay/SKILL.md`; no hooks or production content are added to logs, and every fixture body is synthetic (S9-R8).

### F-050, Install and update runtime skills

Provide project-local plan, install, update and uninstall with host discovery and conflict reporting.

**Acceptance**  Check generated paths in isolated host fixtures. Preserve unrelated user edits and avoid duplicate registrations.

### F-051, Notifications and wake receipts

Separate local notifications, wake attempts, session start, claim and completion with budgets and stop controls.

**Acceptance**  Simulate a sleeping host, revoked grant and duplicate hints. No untrusted message starts a shell or claims a false wake.

### F-052, Five-host compatibility pilot

Exercise Codex, Claude Code, Antigravity, OpenCode and OMP in separate authorised sessions.

**Acceptance**  Record host versions and actual triage, question, reply, takeover and refusal results. Identify unsupported wake modes by host.

## S10, Legacy migration and recovery

### F-053, Read-only legacy inventory

Inspect channel identity, sender roots, role state, temporary directories, manifests and parent links.

**Acceptance**  Reject missing mounts and mismatched channels. Produce a redacted inventory with no writes to the source.

### F-054, Legacy share adapter

Support single-writer sender directories, atomic publication and the legacy poll discipline with an explicit capability list.

**Acceptance**  Verify two simulated roles interoperate. Disable unsupported coordinator transfers, remote trim and purge.

### F-055, Idempotent history import

Preserve original IDs, provenance, attachments and processed state with notifications disabled.

**Acceptance**  Import fixtures twice and compare hashes and unresolved threads. No historical side effect is replayed.

### F-056, Cutover and rollback rehearsal

Freeze old writers, capture a delta, compare parity and export new events for a controlled rollback.

**Acceptance**  Recover from a failure between freeze and activation. Quarantine unrepresentable events and document the operator decision before any real cutover.

## S11, Cross-platform production readiness

### F-065, Native macOS and Windows acceptance

Complete the deferred macOS and Windows implementation and native checks from S02 through S10 before packaging. Retain the original Linux gates and portable interfaces throughout development.

**Acceptance**  On both macOS and Windows, record same-user and denied-peer IPC, long paths, stale endpoints, installation and removal of startup integration, login after intentional stop, reboot, session isolation and revocation, two live terminal views, keyboard onboarding, reconnect and resize. Repeat the local question and answer recovery test. Trace later platform-specific deferrals by F-ID and record native results. Cross-compilation alone cannot pass this gate.

### F-057, Cross-platform packaging and upgrades

Build signed installers and portable archives with a migration snapshot, version checks and uninstall controls.

**Acceptance**  Install and roll back on supported macOS, Windows and Linux architectures. Preserve user data and reject invalid artefacts.

### F-058, Terminal accessibility and fault handling

Finish small views, keyboard help, colour-free operation, plain output, resize and terminal recovery.

**Acceptance**  Test small terminals, Unicode, SSH and Ctrl-C. Ensure confirmations stay on the selected ID as rows update.

### F-059, Operational drills and diagnostic redaction

Exercise disk limits, key recovery, login expiry, structured diagnostics and transfer fairness across profiles.

**Acceptance**  Run 25 channels and concurrent large transfers. Record control latency and backup recovery targets. Check diagnostics exclude credentials and content.

### F-061, One-command installation from a stable URL

Deliver the [installer contract](../installation.md) for a stable HTTPS URL, signed native releases, OS and architecture detection, per-user PATH setup, version selection and safe reruns.

**Acceptance**  Test both shell and PowerShell entry points from a clean account on every supported target without development tools. Verify repeat installation, invalid artefact refusal and uninstall without data loss.

### F-062, Verified client self-update and rollback

Implement `postquay self update --check`, `postquay self update`, version pinning and `postquay self rollback` with matching TUI controls. Follow the [update and recovery contract](../installation.md).

**Acceptance**  Upgrade a running installation while preserving queued messages and stopped channels. Prove no-op behaviour, reject invalid metadata and restore the previous working version after an interrupted update or failed migration on every supported platform.

### F-060, Release candidate and operator guide

Consolidate support matrix, residual risks, upgrade notes, migration gate and release verification.

**Acceptance**  Reproduce a fresh deployment, two-machine handover and retention recovery from the guide. Record release decision separately from shipping.
