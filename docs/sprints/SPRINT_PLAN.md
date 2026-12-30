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
