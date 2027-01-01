# Multi-repo fleet coordination, web-first operations and durable continuity

This design covers S17–S20 (`F-084`–`F-100`). [Story acceptance](16-development-backlog.md) defines the verification evidence required for each story.

## Product principles

1. **Agents call the server; the server never calls agents.** Every workstation, coding harness and local MCP client initiates outbound connections to `postquay serve` (HTTP/JSON plus outbound WebSocket hints or long-polling). The server never dials into a workstation, opens inbound ports on developer machines or triggers remote execution on an agent host.
2. **Web App plus CLI only.** The embedded Web App served by `postquay serve` (`postquay web`) is the operator control plane across all projects and machines. The CLI (`postquay`) handles installation, onboarding, status checks, scripting and agent calls. The Ratatui TUI (`postquay tui`, `postquay demo`) and the Python Textual reference (`preview.py`) are retired in `F-084` once CLI and Web App parity is confirmed, eliminating duplicate UI maintenance, shrinking the binary and removing the `textual` dependency from local verification.
3. **Three-level tenancy: Organisation → Project (Fleet) → Roles & Channels.** An Organisation is the tenant (people, devices, script keys, org admins and baseline security policy). One Organisation hosts many multi-repo **Projects** (for example a five-repository engineering platform alongside unrelated products). Each Project owns its addressable **Roles** (`infra`, `int`, `acme2`, `build`, `proto`, `docs`, `validator` or dynamic workers), topic and direct **Channels** (`#releases`, `#main-holds`, `#migrations`, `#alerts`), **Pinned Decisions Ledger**, **Allocation Lock Pools**, **Deploy Checklist** and **Git repo bindings**. Single-repository setups (`postquay here`) continue to work in one command as a minimal one-channel project.
4. **Zero-friction installation and onboarding.** Running a server needs no external database: provide both a single binary (`install.sh`) and an official `Dockerfile` / `docker-compose.yml` with embedded SQLite and guided setup printing one join link. Joining a workstation takes two commands: `postquay connect <link>` once per machine, then `postquay here --project <project> --role <role>` in each checkout, which binds the role, auto-detects the harness (Claude Code, Codex, Antigravity, OpenCode, Pi, Oh My Pi, Grok Build) and installs the runtime skill and local MCP configuration automatically.

## Retiring the TUI and easy onboarding

`F-084` audits every operator capability previously exposed only through `postquay tui` (task creation/sharing/resume inspection, review queue inspection, update preview/rollback, retention/lifecycle previews, channel pause/resume and service status) and ensures every one has a clean CLI command and Web App view where remote. It then removes `postquay tui`, `postquay demo`, the `ratatui`/`crossterm` dependencies, TUI-only PTY suites, `preview.py` and `tests/test_preview.py`, updates `scripts/verify.py` so `python3 scripts/verify.py` no longer requires `textual`, and updates both HTML guides so every example uses CLI + Web App.

`F-085` streamlines both halves of setup:
- **Server:** official multi-arch container image definition (`packaging/Dockerfile`, `deploy/docker-compose.yml`) with a single mounted data volume, loopback/reverse-proxy defaults and `postquay serve --init` (non-interactive or interactive) printing the first operator setup/join link.
- **Agent workstation:** `postquay here --project <project> --role <role> [--harness auto|claude-code|codex|antigravity|opencode|pi|omp|grok] [--yes]` creates or adopts the project binding, registers the role metadata (repo, worktree, branch, resume command), installs the project-local skill and optional MCP entry, and runs a quick connectivity check.

## Multi-repo project fleets, durable role leases and mobility

`F-086` introduces the **Project** (`projects`, `project_memberships`, `project_repos`, `roles`, `role_leases`) tables on the server and mirrored read cache locally. A **Role** is permanent and addressable across all channels inside its Project, completely decoupled from machine, harness or session ID.

Each Role carries a durable server-side **Role Lease**:
- `role_id`, `project_id`, `name`, `status` (`active | building | parked | blocked | offline`)
- `lease_epoch` (monotonic integer fenced on every handover)
- `device_id`, `machine_name`, `harness`, `harness_session_id`
- `repo`, `worktree_path`, `branch`, `head_sha`
- `resume_command` (stored verbatim, for example `claude --resume <id>` or `codex resume <id>`, bounded and control-character stripped)
- `last_heartbeat_utc`, `active_job_summary`

`postquay fleet [--project NAME] [--json]` prints every role across all machines with its status, machine, harness, repo/branch, running job and copy-pasteable `resume_command`, surviving machine reboots automatically.

`F-087` delivers **atomic cross-machine role handover** and **durable coordinator failover**:
- `postquay role claim <role> --project <project> [--force-handover] [--resume-command CMD]` atomically advances `lease_epoch`, revokes the previous device's waiter/session grant for that role (preventing split-brain), and transfers the role's unread ack cursor and briefing state to the new machine with zero local path rewrites.
- **Durable Coordinator failover:** Because the Postquay server—not the coordinator's terminal—stores messages, fleet leases, locks, decisions and checklists, spokes continue working if the coordinator (`infra`) crashes, reboots or hits rate limits. When the coordinator misses its heartbeat past the configured TTL (default 120 s), the server transitions it to `offline` and publishes a `coordinator_offline` event to `#alerts` and the Web App. Every coordinator-privileged write carries `coordinator_revision`; a sleeping laptop waking later is refused with `coordinator_superseded`. Recovery supports three explicit, 100% agent/operator-initiated paths:
  1. **Same-role restart:** fresh coordinator session runs `postquay role claim <role> --force-handover` and `postquay agent brief`.
  2. **Operator-promoted deputy (default):** project declares an ordered deputy list; an administrator promotes a deputy from the Web App or `postquay coordinator grant`.
  3. **Opt-in standby claim:** after a configured offline grace period with no active build job, a live deputy waiting on `agent wait` receives `coordinator_offline` and may call `postquay coordinator claim` to take a new fenced revision.
- Allocation locks and branch holds held by an offline coordinator are flagged `holder_offline` (never silently dropped) and reclaimed only via an explicit audited `postquay lock reclaim --force --reason "..."`.

## Universal wake-up bridge, active job telemetry and topic routing

`F-088` hardens `postquay agent wait` into a single cross-harness wait bridge across Claude Code, Codex, Antigravity and other harnesses:
- `postquay agent wait [--heartbeat 30s] [--timeout SECS] [--json]` holds an outbound stream/poll against the server while refreshing the role lease heartbeat.
- Exits cleanly with structured JSON and distinct exit codes: `10` (new actionable message or `@mention`), `11` (human approval decided), `12` (coordinator offline / failover notice), `13` (lease revoked — role moved to another machine), `4` (server unreachable after retry budget), `0` (clean timeout with no events).
- **Active job telemetry:** `postquay agent job start|progress|finish --label "..." [--stage "..."]` updates `active_job_summary` and refreshes the lease heartbeat so watchdogs and the Web cockpit distinguish a 90-minute build/test gate (`building`) from a genuinely stalled or dead poller (`stalled` / `offline`).
- **Topic channels and routing metadata:** Messages support optional `blocking: bool`, `priority: low|normal|high|urgent`, `@mentions: [role]`, structured `git_ref` (`repo`, `branch`, `commit_sha`, `pr_url`, `ci_status`), multi-role topic channels (`#releases`, `#main-holds`, `#migrations`, `#alerts`) with per-role subscriptions, and server-managed per-role read/ack cursors (`postquay agent ack`).

## Pre-send security, secret, PHI and style guardrails

The CLI and daemon check send, reply, resolution and topic text. The daemon obtains the applicable tenant policy from the server before staging a remote send. The server checks current policy on publication, reviews and text uploads. Future handoff and decision endpoints use the same validator.

Built-in rules cover recognised AWS key and ARN formats, twelve-digit account IDs, PEM private-key headers, recognised bearer and API token formats, private and link-local IP literals, and labelled medical record identifiers, patient names and dates of birth. These are deterministic format checks.

An organisation administrator sets the organisation policy through `postquay policy set --stdin`. A project owner adds project rules with `--project NAME`. The command takes a JSON object with a `rules` array. A rule has an `id`, a regular expression in `pattern`, and an optional `field` such as `body` or `attachment`. An empty array clears that scope. The authenticated server stores tenant rules with SQLite. For example:

```json
{"rules":[{"id":"release-language","field":"body","pattern":"(?i)ship[ ]it[ ]now"}]}
```

A workspace adds rules with `.postquay/policy.toml`. Each scope accepts up to 16 rules. Built-in, organisation, project and workspace rules all apply to remote sends from that workspace. The daemon also applies built-in and workspace rules to local sends.

```toml
[[rules]]
id = "workspace-language"
field = "subject"
pattern = "(?i)draft[ ]only"
```

Recognised text extensions and printable UTF-8 payloads are checked before spool or stage writes. Text attachments must be valid UTF-8 and fit in one upload chunk of up to 1 MiB. A split text upload is refused. The binary upload path supports resumable chunks.

A refusal returns `content_policy_rejected` with a rule ID, field, line number and an attachment index where applicable. This metadata is safe to share. A connected remote send fetches current tenant rules. For a send with queue consent, an offline daemon can use the last policy verified within 24 hours under the same sign-in. Without a verified policy the send waits for the server before it can enter the outbox. The daemon checks current rules again before publishing queued text. Remote sends require a server that exposes the content policy endpoint.

## Context-clear continuity: decisions, runbook checklist, briefings and full MCP

- **Pinned Decisions Ledger (`F-090`):** Pin standing architectural rulings directly or from a message/thread (`postquay agent decision pin|supersede|list`), storing immutable author, timestamp, thread provenance, scope (`project` or `channel`) and `active | superseded` chain.
- **Pending Operational / Deploy Runbook Checklist (`F-091`):** Attach deploy-time actions (`postquay agent checklist add|done|list`) such as pre-upgrade SQL drains, alarm script reruns or token rotations to a project or upcoming merge. Items remain pending in briefings until explicitly marked executed with actor and verification note.
- **Deterministic Role Briefing & Explicit Session Handoffs (`F-092`):** `postquay agent brief [--format md|json]` compiles a bounded, deterministic bootstrap packet for any fresh or context-cleared session:
  1. Open `requires_response: true` inbox and outbox threads plus active `blocking` items;
  2. Active Pinned Decisions Ledger;
  3. Active Shared Allocation Locks and branch holds held by or affecting this role;
  4. Pending Operational Runbook Checklist items;
  5. Latest versioned Session Handoff Note (`postquay agent handoff --note "..."`) plus recent thread summaries, current repo/branch/PR references and active jobs.
- **Full-Surface Local MCP Server (`F-093`):** Expands `postquay agent mcp` (still 100% local stdio/socket routing through the approved session and daemon, never server-called) to expose `postquay_inbox`, `postquay_send`, `postquay_reply`, `postquay_ack`, `postquay_brief`, `postquay_handoff`, `postquay_decisions`, `postquay_checklist`, `postquay_lock`, `postquay_sync_check`, `postquay_job`, and `postquay_approval_request` alongside the existing S15 `postquay_memory_*` tools.

## Multi-repo coordination registries and searchable audit trail

- **Disjoint Allocation Locks & Atomic Sequence Pools (`F-094`):** Server-enforced named pools with atomic reservation, release and fencing (`BEGIN IMMEDIATE` transactions):
  - Keyed locks (for example `migrations:root:V0034`, `branch:acme-app:main`);
  - Atomic monotonic sequence allocators (for example `story-keys:F-Z` returning `F-Z025` to winner 1 and `F-Z026` to winner 2 under concurrent contention);
  - Explicit `holder_offline` flagging when the owning role's lease expires and audited `lock reclaim --force --reason`.
- **Touched-File Sync Registry (`F-095`):** `postquay agent sync-check --repo NAME --branch NAME --paths ...` (or `--from-git` reading changed files locally) registers active workspace edits per role and immediately returns any overlapping files touched by another active role on the same repository before PR conflicts accumulate.
- **Searchable Audit Trail & Export (`F-096`):** SQLite FTS5 index over visible messages, pinned decisions, handoff notes and role lease history (`postquay search QUERY`, `postquay decisions --active`, `postquay thread ID --export md`), strictly enforcing project/channel visibility, retention boundaries and purge tombstones so retired or purged content is removed from FTS5 immediately and never resurrected on restore.

## Web operator cockpit, action approvals and optional GitHub PR/CI bridge

- **Generic Human-in-the-Loop Action Approval Gates (`F-097`):** Extends F-067's passkey/password approval machinery to agent-requested operational gates (`kind: approval_request` carrying action class, target repo/environment, scope and diff/plan digest). Operators approve or reject in the Web App (or `postquay server approve`), writing an immutable signed `human_decision` event onto the thread and waking waiting agents with exit code `11`.
- **Web Operator Fleet Cockpit & Direct-Send (`F-098`):** Upgrades the embedded React Web App into the single operator dashboard across all projects: live Role cards (status, harness, machine, repo/branch, running job progress, copyable `resume_command`), Coordinator health banner with 1-click **Promote Deputy**, Approvals queue, Pinned Decisions, Allocation Locks & Branch Holds, Search, and **Direct-Send / Broadcast** so operators can message any role or topic channel without switching terminals.
- **Optional GitHub PR & CI Outbound Event Bridge (`F-099`):** Built-in opt-in outbound poller inside `postquay serve` using a read-only GitHub token and `ETag` (`If-None-Match`) conditional requests against `api.github.com` (works on localhost, home LAN or private VPN with zero public IP, zero inbound ports and no Tailscale required), plus an optional HMAC-verified inbound webhook endpoint for public HTTPS deployments. Posts PR opened, CI green/red, review requested and PR merged events into configured project channels so reviewers wake immediately.
- **Five-Repo Fleet Pilot & Migration Playbook (`F-100`):** End-to-end synthetic five-repository, multi-machine, multi-harness pilot exercising role handovers, coordinator crash and deputy failover, concurrent SQL migration/story-key lock races, touched-file overlap warnings, pre-send secret/PHI refusal, human approval gate, outbound PR/CI stub events and legacy SMB cutover, updating both HTML guides and verifying every CLI example with `tests/guide.rs`.
