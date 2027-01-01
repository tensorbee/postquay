# Sprint plan

Plan for roughly two weeks of focused work per sprint. The clock starts on the first feature start. Sizes are relative planning estimates, S about one day and M about two. Replan after measuring throughput. Sprint 0 is retrospective and carries no historical time estimates.

The [backlog](BACKLOG.md) owns state, assignments and dependencies. Read the [acceptance catalogue](../hld/16-development-backlog.md) for testable outcomes. The current branch follows [CURRENT_SPRINT](CURRENT_SPRINT.md). Run in listed order unless all dependencies and file boundaries permit parallel work. A milestone is demonstrable only after its exit checks pass.

| Milestone | Sprints | Evidence at exit |
|---|---|---|
| Foundations | S00 | Offline UI and reproducible workflow |
| Local client | S01–S02 | Durable local exchange on Linux, with remaining native checks in F-065 |
| Remote pilot | S03–S05 | Authenticated two-device exchange on a recoverable host |
| Coordination | S06 | Audited, revocable work and coordinator handovers |
| Operations | S07–S08 | Channel removal and selective retention with recovery tests |
| Agent integration | S09 | Host-by-host results for the five coding tools |
| Release | S10–S11 | Migration rehearsal, native packages and operational sign-off |
| Simple setup | S12 | One link to join, no identity provider, and a web app |
| Task memory & reviews | S13–S16 | Local and shared task memory, seven harnesses, and revision-linked reviews |
| Multi-repo fleets | S17–S20 | Web/CLI-first fleets, durable coordinator failover, continuity briefings, registries and approvals |
| Everyday collaboration | S21–S22 | Focused recovery, a guided first message and a durable conversation with the project coordinator |
| Product usability | S23 | First-time setup and everyday work validated through observed tasks, accessibility checks and before-and-after comparisons |

## Release boundaries

S00 records in-memory simulations, design contracts and development tooling. S01 starts the production path. S05 uses synthetic data and an explicitly authorised pilot. S10 prepares a migration with the old share intact. Provisioning, sending, real migration and publication are separate operator decisions. Keep live credentials, channel contents and customer data out of this repository.

## S00, Prototype and development setup

Milestone: Foundations

Goal: Record the existing product work and establish one shared backlog.

Exit: Run both offline previews and check the recorded evidence. Live services remain pending.

Design: [README.md](../../README.md)

- F-001 · Architecture and infrastructure design (M)
- F-002 · Product flows and agent protocol (M)
- F-003 · Python terminal reference (S)
- F-004 · Rust terminal prototype (M)
- F-005 · Coordinator and takeover simulation (M)
- F-006 · Portable agent instructions (S)
- F-007 · Repository and sprint workflow (M)

## S01, Durable local inbox

Milestone: Local client

Goal: Run a local service, deliver one message between two bindings and recover it after a restart.

Exit: Two CLI sessions exchange a question and reply through the service. A restart preserves IDs, threads and independent channel switches.

Design: [docs/system.md](../system.md)

- F-063 · Identify people and hosts in the terminal preview (S)
- F-008 · Separate demo and production entry points (S)
- F-009 · SQLite journal and schema baseline (M)
- F-010 · Run one foreground daemon per user (M)
- F-011 · Local channels and workspace bindings (M)
- F-012 · Deliver a question and reply locally (M)

## S02, Native daemon and live terminal

Milestone: Local client

Goal: Replace sample data in the primary terminal with daemon snapshots on Linux. Carry macOS and Windows acceptance to F-065.

Exit: Closing the terminal keeps the daemon running. Reboot, reconnect and resize tests pass on Linux.

Design: [docs/experience.md](../experience.md)

- F-013 · OS-specific IPC and storage (M)
- F-014 · Service install and lifecycle (M)
- F-015 · Bind CLI sessions to approved projects (M)
- F-016 · Live channel list and thread browser (M)
- F-017 · Real onboarding and service controls (S)

## S03, Private self-hosted server

Milestone: Remote pilot

Goal: Bring up an authenticated server locally and isolate two organisations.

Exit: Two registered devices can join one private channel. A different organisation cannot see it or its files.

Design: [docs/digitalocean.md](../digitalocean.md)

- F-018 · Rust server and SQLite event log (M)
- F-019 · Sign-in and device credentials (M)
- F-020 · Organisation and administrator grants (M)
- F-021 · Private invitations and team-open membership (M)
- F-022 · Profile and channel registry (S)
- F-064 · Attribute live agent sessions to users and devices (M)

## S04, Reliable remote messaging

Milestone: Remote pilot

Goal: Deliver durable messages between devices across intermittent networks.

Exit: Disconnect after commit and reconnect from two devices. Each sees the right thread exactly once in its inbox.

Design: [docs/system.md](../system.md)

- F-023 · Atomic publish and durable receipts (M)
- F-024 · Ordered catch-up and cursor repair (M)
- F-025 · WebSocket hints and polling fallback (S)
- F-026 · Offline journal and uncertain sends (M)
- F-027 · End-to-end threaded conversations (M)

## S05, Files and operator pilot

Milestone: Remote pilot

Goal: Move large evidence packages safely and run the first isolated DigitalOcean pilot.

Exit: Resume a 150 MiB transfer over a broken link, verify bytes and restore a synthetic project on a replacement host.

Design: [docs/digitalocean.md](../digitalocean.md)

- F-028 · Bounded file spool and manifests (M)
- F-029 · Resumable attachment transport (M)
- F-030 · Evidence inspection and recovery (S)
- F-031 · DigitalOcean deployment package (M)
- F-032 · Off-host backup and restore drill (M)

## S06, Safe work and role handover

Milestone: Coordination

Goal: Coordinate a team without tying task ownership to one coding session.

Exit: Transfer a task and coordinator role atomically. A delayed stand-down cannot revoke the replacement.

Design: [docs/coordination.md](../coordination.md)

- F-033 · Exclusive work claims (M)
- F-034 · Optional channel coordinator (M)
- F-035 · Transfer proposals and consent (M)
- F-036 · Transfer work and selected duties together (M)
- F-037 · Leave, revoke and hand over (S)
- F-038 · Live coordination terminal (S)

## S07, Channel lifecycle and remote removal

Milestone: Operations

Goal: Make local detach, reversible archive and irreversible purge distinct and recoverable.

Exit: Archive with a laptop offline, restore once, then purge a test channel and prove the laptop cannot recreate it.

Design: [docs/removal.md](../removal.md)

- F-039 · Local detach and membership management (S)
- F-040 · Archive, restore and generation fencing (M)
- F-041 · Resumable purge job (M)
- F-042 · Deletion records and backup reconciliation (M)
- F-043 · Lifecycle CLI and terminal (S)

## S08, Trim old messages locally and remotely

Milestone: Operations

Goal: Reclaim storage for one channel while preserving its membership and current work.

Exit: Trim only a laptop, then trim the server with another device offline. Reconnect and restore a backup without resurrecting deleted content.

Design: [docs/retention.md](../retention.md)

- F-044 · Retention eligibility and preview (M)
- F-045 · Local cache trimming (M)
- F-046 · Authorised server history trim (M)
- F-047 · Offline and backup convergence (M)
- F-048 · Retention controls and automation (S)

## S09, Coding-host operations

Milestone: Agent integration

Goal: Give coding agents an end-to-end command surface and observable wake behaviour.

Exit: Complete the same question, response and handover with each supported host using a test channel.

Design: [docs/agents.md](../agents.md)

- F-049 · Versioned agent command contract (M)
- F-050 · Install and update runtime skills (S)
- F-051 · Notifications and wake receipts (M)
- F-052 · Five-host compatibility pilot (M)

## S10, Legacy migration and recovery

Milestone: Release

Goal: Migrate the OWNER and INFRA workflow without duplicating work.

Exit: Replay a synthetic legacy channel twice. Freeze, import the delta and roll back without modifying the source share.

Design: [docs/delivery.md](../delivery.md)

- F-053 · Read-only legacy inventory (S)
- F-054 · Legacy share adapter (M)
- F-055 · Idempotent history import (M)
- F-056 · Cutover and rollback rehearsal (M)

## S11, Cross-platform production readiness

Milestone: Release

Goal: Package, test and recover the first release on all supported systems.

Exit: Demonstrate one-command URL installation, verified self-update, rollback and recovery on every supported target.

Design: [docs/delivery.md](../delivery.md) and [installation requirements](../installation.md)

- F-065 · Native macOS and Windows acceptance (L)
- F-057 · Cross-platform packaging and upgrades (M)
- F-058 · Terminal accessibility and fault handling (S)
- F-059 · Operational drills and diagnostic redaction (M)
- F-061 · One-command installation from a stable URL (S)
- F-062 · Verified client self-update and rollback (M)
- F-060 · Release candidate and operator guide (M)

## S12, Links, keys and the web app

Milestone: Simple setup

Goal: Let a team start and join a server without an identity provider or a configuration file.

Exit: Set up a server in a browser, add a second person with one link, exchange a message, then approve an archive with a passkey.

Design: [docs/hld/17-keys-and-web-app.md](../hld/17-keys-and-web-app.md)

- F-066 · Invite links and keys replace OpenID (L)
- F-067 · Passkeys and approval of deletions (L)
- F-068 · One-command setup for people and folders (M)
- F-069 · Server web app (L)

## S13, Local task memory and recovery

Milestone: Resume after an abrupt restart

Goal: Resume a task with another bound local agent without server setup.

Exit: In a disposable checkout, record a brief and decision, edit a file and kill the agent and daemon. Resume in another authorised harness, recover the saved context, find the edit through Git and identify the outstanding check. Verify the local setup and recovery HTML examples.

Design: [docs/hld/18-task-memory-and-reviews.md](../hld/18-task-memory-and-reviews.md)

- F-070 · Durable local task journal (M)
- F-071 · Resume and parallel worktree progress (M)
- F-072 · Incremental capture and Claude Code–Codex recovery (L)
- F-073 · Local controls, private preferences and recovery runbook (M)

## S14, Opt-in cross-machine task memory

Milestone: Resume while the origin device is offline

Goal: Share task memory explicitly and retrieve an authorised, confirmed version on another device.

Exit: Use two disposable homes and a loopback server. Resume a synced decision with the origin offline. Save an update on the offline origin, reconnect and verify ordered replay and deduplication. Verify the sharing, sync and recovery HTML examples.

Design: [docs/hld/18-task-memory-and-reviews.md](../hld/18-task-memory-and-reviews.md)

- F-074 · Authorised task publication and remote event storage (L)
- F-075 · Offline replay, sync state and concurrent edits (L)
- F-076 · Retention, deletion and backup for shared memory (L)

## S15, Seven-harness rollout

Milestone: One resume contract across seven harnesses

Goal: Make task discovery, save and resume usable across the supported harnesses.

Exit: Record per-harness local resume, explicit save, automatic capture where supported and manual fallback. Run a cross-device handoff using different harnesses and identify every unverified host or OS. Verify the per-host and MCP HTML instructions.

Design: [docs/hld/18-task-memory-and-reviews.md](../hld/18-task-memory-and-reviews.md)

- F-077 · Grok Build, Antigravity, OpenCode, Pi and Oh My Pi adapters (L)
- F-078 · Optional local MCP bridge (M)
- F-079 · Seven-host pilot and operator guide (L)

## S16, Revision-linked review requests

Milestone: Verify a fix at its exact revision

Goal: Make requests, findings, re-review and verdict history easy to follow locally and across devices.

Exit: Request review at A, record a finding, fix at B and verify B in a new pass. Repeat across two disposable homes and a loopback server, with an unavailable commit and reconnect retry. Verify the review, recovery and export HTML examples.

Design: [docs/hld/18-task-memory-and-reviews.md](../hld/18-task-memory-and-reviews.md)

- F-080 · Request a review of a fixed Git revision (M)
- F-081 · Findings, verdicts and re-review (L)
- F-082 · Review queue and evidence export (M)
- F-083 · Local and cross-machine review pilot (M)

## S17, Web/CLI-first fleets, role mobility and pre-send guardrails

Milestone: Multi-repo fleets

Goal: Retire the TUI in favour of the web app and CLI, simplify server and agent setup, add multi-repo project fleets with durable role leases and coordinator failover, and enforce pre-send secret and PHI guardrails before pilot traffic.

Exit: Start a server from the streamlined setup, onboard two disposable homes into one multi-repo project, hand over a role atomically across homes, prove coordinator offline detection and deputy failover, wake on topic/@mention messages while distinguishing active builds from stalls, and refuse a secret/ARN/PHI payload before send or storage.

Design: [docs/hld/19-fleet-coordination.md](../hld/19-fleet-coordination.md)

- F-084 · Retire TUI and Python preview with CLI and web parity (M)
- F-085 · One-command server Docker/binary setup and harness onboarding (M)
- F-086 · Multi-repo project fleets and durable role leases (L)
- F-087 · Atomic cross-machine role handover and durable coordinator failover (L)
- F-088 · Universal wake-up bridge, active job telemetry and topic routing (M)
- F-089 · Pre-send security, secret, PHI and style guardrails (M)

## S18, Context-clear continuity, decisions and full MCP

Milestone: Multi-repo fleets

Goal: Let any freshly cleared or rotated coding session across Claude Code, Codex and Antigravity inherit open questions, pinned rulings, deploy actions and handoff context in one command or MCP call.

Exit: Clear and rotate a session across two harnesses; `agent brief` and `agent mcp` return identical open `requires_response` items, active pinned decisions, pending deploy actions and the latest handoff note without copying prompts.

Design: [docs/hld/19-fleet-coordination.md](../hld/19-fleet-coordination.md)

- F-090 · Project pinned decisions ledger (M)
- F-091 · Pending operational and deploy runbook checklist (S)
- F-092 · Deterministic role briefing and explicit session handoffs (M)
- F-093 · Full-surface local MCP server (L)

## S19, Multi-repo coordination registries and searchable audit trail

Milestone: Multi-repo fleets

Goal: Prevent cross-repo migration, story-key and file-edit collisions with server-enforced registries and make messages, decisions and lease history searchable and exportable.

Exit: Race two roles for disjoint SQL migration slots and story keys with strict unique winners, trigger a live touched-file overlap warning before PR conflict, trace a past decision with FTS5 search and export its thread to Markdown while keeping retired/purged content absent.

Design: [docs/hld/19-fleet-coordination.md](../hld/19-fleet-coordination.md)

- F-094 · Disjoint allocation locks and atomic sequence pools (L)
- F-095 · Touched-file sync registry and overlap warnings (M)
- F-096 · Searchable audit trail and Markdown export (M)

## S20, Web operator cockpit, action approvals and GitHub PR/CI bridge

Milestone: Multi-repo fleets

Goal: Give operators one web control plane for multi-repo fleets, human approval gates for high-risk agent actions, optional outbound GitHub PR/CI notifications and a verified five-repo migration playbook.

Exit: An agent requests approval for a synthetic production infrastructure change and waits; the operator approves in the web app with re-authentication, waking the agent with a signed decision; the operator messages a role from the web cockpit; outbound PR/CI polling wakes the reviewer channel; and the five-repo synthetic fleet pilot passes.

Design: [docs/hld/19-fleet-coordination.md](../hld/19-fleet-coordination.md)

- F-097 · Generic human-in-the-loop action approval gates (L)
- F-098 · Web fleet cockpit and operator direct-send (L)
- F-099 · Optional GitHub PR and CI outbound event bridge (M)
- F-100 · Five-repo fleet pilot and migration playbook (M)

## S21, Focused resume briefings

Milestone: Everyday collaboration

Goal: Give a returning agent the task, current decisions, unresolved work and applicable review evidence in one bounded briefing. Let the operator inspect the selection before enabling it at session startup.

Exit: Recover a task in a second harness after abrupt shutdown, surface a stale Git check and an unresolved review finding, and compare the focused and existing briefings on the same local and cross-machine fixtures. The flow works without a model API.

Design: [Focused briefings and research](../hld/20-everyday-collaboration.md#focused-resume-briefings)

- F-101 · Task- and revision-aware briefing selection (M)
- F-102 · Explain and preview the selected briefing (M)
- F-103 · Opt-in briefing on supported harness startup (M)
- F-104 · Resume quality and recovery pilot (M)

## S22, First-run setup and coordinator conversation

Milestone: Everyday collaboration

Goal: Help users send their first message with a guided setup. Give each fleet project a coordinator conversation for operators, route communication between project agents through that coordinator, and let an authorised operator explicitly distribute an instruction to selected roles or the whole project.

Exit: From a fresh workstation setup, send a first message. On a shared project, ask for status in the web app, recover the unanswered request after a coordinator handover, and broker a request and reply between two project agents through the coordinator. Preview and send a project instruction with an inspectable receipt. Complete the flow without topic subscriptions or a Postquay model API.

Design: [First-run setup and coordinator conversation](../hld/20-everyday-collaboration.md#coordinator-conversation)

- F-105 · Guided first message and setup diagnostics (M)
- F-106 · Durable coordinator conversation and handover (L)
- F-107 · Chat with coordinator and request project status (M)
- F-108 · Preview and send project instructions (M)
- F-110 · Route fleet agent communication through the coordinator (L)
- F-109 · First-run and coordinator conversation pilot (M)

## S23, Product usability and accessible interaction

Milestone: Product usability

Goal: Review the complete product experience from a first-time user's perspective. Improve the web app, interactive CLI and guides so users can set up Postquay, reach the coordinator, resume work and understand what happened without learning internal terminology.

Exit: Run the same core tasks before and after the redesign. A first-time user can tell what goes on each machine, complete the first exchange, ask the coordinator for status, and recover from an offline or uncertain send. Check the core web journeys on narrow and wide screens with keyboard and assistive technology. Record improvements, remaining friction and the limits of the evidence.

Design: [Usability review](../hld/21-product-usability.md)

- F-111 · Expert UX audit and usability baseline (M)
- F-112 · Project navigation and visual hierarchy (M)
- F-113 · Setup, CLI and guide usability (M)
- F-114 · Improve chat, review and approval interactions (L)
- F-115 · Accessibility and responsive usability checks (M)
- F-116 · Usability retest and final fixes (M)
