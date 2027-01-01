# Backlog

The execution ledger for the [sprint plan](SPRINT_PLAN.md). Use `python3 scripts/sprint_workflow.py status` for current counts and the ready queue. Detailed scope and test gates live in the [acceptance catalogue](../hld/16-development-backlog.md).

Valid states are `pending`, `in-progress` and `done`. A dash means unassigned or no dependencies. S00 sizes are retrospective classifications. Use one row per F-ID and keep the run order consistent with the plan.

| F-ID | Title | Sprint | Size | Status | Owner | Depends on |
|---|---|---|---|---|---|---|
| F-001 | Architecture and infrastructure design | S00 | M | done | - | - |
| F-002 | Product flows and agent protocol | S00 | M | done | - | F-001 |
| F-003 | Python terminal reference | S00 | S | done | - | F-002 |
| F-004 | Rust terminal prototype | S00 | M | done | - | F-002 |
| F-005 | Coordinator and takeover simulation | S00 | M | done | - | F-004 |
| F-006 | Portable agent instructions | S00 | S | done | - | F-002, F-005 |
| F-007 | Repository and sprint workflow | S00 | M | done | - | F-003, F-004, F-005, F-006 |
| F-063 | Identify people and hosts in the terminal preview | S01 | S | done | - | F-004, F-005 |
| F-008 | Separate demo and production entry points | S01 | S | done | - | F-004, F-007 |
| F-009 | SQLite journal and schema baseline | S01 | M | done | - | F-008 |
| F-010 | Run one foreground daemon per user | S01 | M | done | - | F-009 |
| F-011 | Local channels and workspace bindings | S01 | M | done | - | F-010 |
| F-012 | Deliver a question and reply locally | S01 | M | done | - | F-011 |
| F-013 | OS-specific IPC and storage | S02 | M | done | - | F-010 |
| F-014 | Service install and lifecycle | S02 | M | done | - | F-013 |
| F-015 | Bind CLI sessions to approved projects | S02 | M | done | - | F-011, F-013 |
| F-016 | Live channel list and thread browser | S02 | M | done | - | F-012, F-015 |
| F-017 | Real onboarding and service controls | S02 | S | done | - | F-014, F-016 |
| F-018 | Rust server and SQLite event log | S03 | M | done | - | F-009 |
| F-019 | Sign-in and device credentials | S03 | M | done | - | F-013, F-018 |
| F-020 | Organisation and administrator grants | S03 | M | done | - | F-019 |
| F-021 | Private invitations and team-open membership | S03 | M | done | - | F-020 |
| F-022 | Profile and channel registry | S03 | S | done | - | F-017, F-021 |
| F-064 | Attribute live agent sessions to users and devices | S03 | M | done | - | F-015, F-021, F-022, F-063 |
| F-023 | Atomic publish and durable receipts | S04 | M | done | - | F-012, F-020, F-064 |
| F-024 | Ordered catch-up and cursor repair | S04 | M | done | - | F-023 |
| F-025 | WebSocket hints and polling fallback | S04 | S | done | - | F-022, F-024 |
| F-026 | Offline journal and uncertain sends | S04 | M | done | - | F-023, F-024 |
| F-027 | End-to-end threaded conversations | S04 | M | done | - | F-025, F-026 |
| F-028 | Bounded file spool and manifests | S05 | M | done | - | F-023 |
| F-029 | Resumable attachment transport | S05 | M | done | - | F-028 |
| F-030 | Evidence inspection and recovery | S05 | S | done | - | F-027, F-029 |
| F-031 | DigitalOcean deployment package | S05 | M | done | - | F-018, F-020 |
| F-032 | Off-host backup and restore drill | S05 | M | done | - | F-029, F-031 |
| F-033 | Exclusive work claims | S06 | M | done | - | F-027 |
| F-034 | Optional channel coordinator | S06 | M | done | - | F-021, F-033 |
| F-035 | Transfer proposals and consent | S06 | M | done | - | F-033, F-034 |
| F-036 | Transfer work and selected duties together | S06 | M | done | - | F-035 |
| F-037 | Leave, revoke and hand over | S06 | S | done | - | F-036 |
| F-038 | Live coordination terminal | S06 | S | done | - | F-037 |
| F-039 | Local detach and membership management | S07 | S | done | - | F-022, F-037 |
| F-040 | Archive, restore and generation fencing | S07 | M | done | - | F-026, F-037 |
| F-041 | Resumable purge job | S07 | M | done | - | F-030, F-040 |
| F-042 | Deletion records and backup reconciliation | S07 | M | done | - | F-032, F-041 |
| F-043 | Lifecycle CLI and terminal | S07 | S | done | - | F-039, F-042 |
| F-044 | Retention eligibility and preview | S08 | M | done | - | F-027, F-033 |
| F-045 | Local cache trimming | S08 | M | done | - | F-044 |
| F-046 | Authorised server history trim | S08 | M | done | - | F-041, F-044 |
| F-047 | Offline and backup convergence | S08 | M | done | - | F-042, F-045, F-046 |
| F-048 | Retention controls and automation | S08 | S | done | - | F-043, F-047 |
| F-049 | Versioned agent command contract | S09 | M | done | - | F-015, F-027, F-030, F-038 |
| F-050 | Install and update runtime skills | S09 | S | done | - | F-006, F-049 |
| F-051 | Notifications and wake receipts | S09 | M | done | - | F-025, F-049 |
| F-052 | Five-host compatibility pilot | S09 | M | done | - | F-050, F-051 |
| F-053 | Read-only legacy inventory | S10 | S | done | - | F-028 |
| F-054 | Legacy share adapter | S10 | M | done | - | F-012, F-053 |
| F-055 | Idempotent history import | S10 | M | done | - | F-047, F-053 |
| F-056 | Cutover and rollback rehearsal | S10 | M | done | - | F-052, F-054, F-055 |
| F-065 | Native macOS and Windows acceptance | S11 | L | done | - | F-014, F-015, F-016, F-017, F-052, F-056 |
| F-057 | Cross-platform packaging and upgrades | S11 | M | done | - | F-014, F-049, F-065 |
| F-058 | Terminal accessibility and fault handling | S11 | S | done | - | F-038, F-048 |
| F-059 | Operational drills and diagnostic redaction | S11 | M | done | - | F-032, F-047, F-051 |
| F-061 | One-command installation from a stable URL | S11 | S | done | - | F-057 |
| F-062 | Verified client self-update and rollback | S11 | M | done | - | F-057, F-061 |
| F-060 | Release candidate and operator guide | S11 | M | done | - | F-056, F-057, F-058, F-059, F-061, F-062 |
| F-066 | Invite links and keys replace OpenID | S12 | L | done | - | F-019, F-020, F-021 |
| F-067 | Passkeys and approval of deletions | S12 | L | done | - | F-042, F-046, F-066 |
| F-068 | One-command setup for people and folders | S12 | M | done | - | F-022, F-050, F-066 |
| F-069 | Server web app | S12 | L | done | - | F-025, F-066, F-067 |
| F-070 | Durable local task journal | S13 | M | done | - | F-015, F-049 |
| F-071 | Resume and parallel worktree progress | S13 | M | done | - | F-070 |
| F-072 | Incremental capture and Claude Code–Codex recovery | S13 | L | done | - | F-071, F-050 |
| F-073 | Local controls, private preferences and recovery runbook | S13 | M | done | - | F-071, F-072 |
| F-074 | Authorised task publication and remote event storage | S14 | L | done | - | F-070, F-073, F-066 |
| F-075 | Offline replay, sync state and concurrent edits | S14 | L | done | - | F-074, F-071 |
| F-076 | Retention, deletion and backup for shared memory | S14 | L | done | - | F-074, F-075, F-047 |
| F-077 | Grok Build, Antigravity, OpenCode, Pi and Oh My Pi adapters | S15 | L | done | - | F-072, F-050 |
| F-078 | Optional local MCP bridge | S15 | M | done | - | F-072, F-074 |
| F-079 | Seven-host pilot and operator guide | S15 | L | done | - | F-073, F-075, F-076, F-077, F-078 |
| F-080 | Request a review of a fixed Git revision | S16 | M | done | - | F-071, F-075 |
| F-081 | Findings, verdicts and re-review | S16 | L | done | - | F-080 |
| F-082 | Review queue and evidence export | S16 | M | done | - | F-081 |
| F-083 | Local and cross-machine review pilot | S16 | M | done | - | F-082, F-079 |
| F-084 | Retire TUI and Python preview with CLI and web parity | S17 | M | done | - | F-069, F-083 |
| F-085 | One-command server Docker/binary setup and harness onboarding | S17 | M | done | - | F-084, F-068, F-079 |
| F-086 | Multi-repo project fleets and durable role leases | S17 | L | done | - | F-085, F-064 |
| F-087 | Atomic cross-machine role handover and durable coordinator failover | S17 | L | done | - | F-086, F-034 |
| F-088 | Universal wake-up bridge, active job telemetry and topic routing | S17 | M | done | - | F-087, F-049 |
| F-089 | Pre-send security, secret, PHI and style guardrails | S17 | M | done | - | F-086, F-028 |
| F-090 | Project pinned decisions ledger | S18 | M | done | - | F-086, F-088 |
| F-091 | Pending operational and deploy runbook checklist | S18 | S | done | - | F-086, F-090 |
| F-092 | Deterministic role briefing and explicit session handoffs | S18 | M | done | - | F-087, F-088, F-090, F-091, F-075 |
| F-093 | Full-surface local MCP server | S18 | L | done | - | F-092, F-078 |
| F-094 | Disjoint allocation locks and atomic sequence pools | S19 | L | done | - | F-087, F-092 |
| F-095 | Touched-file sync registry and overlap warnings | S19 | M | done | - | F-086, F-094 |
| F-096 | Searchable audit trail and Markdown export | S19 | M | done | - | F-090, F-092, F-082 |
| F-097 | Generic human-in-the-loop action approval gates | S20 | L | done | - | F-067, F-088, F-089 |
| F-098 | Web fleet cockpit and operator direct-send | S20 | L | done | - | F-069, F-087, F-094, F-096, F-097 |
| F-099 | Optional GitHub PR and CI outbound event bridge | S20 | M | done | - | F-088, F-098 |
| F-100 | Five-repo fleet pilot and migration playbook | S20 | M | done | - | F-093, F-095, F-098, F-099 |
| F-101 | Task- and revision-aware briefing selection | S21 | M | pending | - | F-071, F-081, F-092 |
| F-102 | Explain and preview the selected briefing | S21 | M | pending | - | F-101, F-096 |
| F-103 | Opt-in briefing on supported harness startup | S21 | M | pending | - | F-072, F-093, F-102 |
| F-104 | Resume quality and recovery pilot | S21 | M | pending | - | F-079, F-100, F-103 |
| F-105 | Guided first message and setup diagnostics | S22 | M | pending | - | F-085, F-088 |
| F-106 | Durable coordinator conversation and handover | S22 | L | pending | - | F-087, F-089, F-098 |
| F-107 | Chat with coordinator and request project status | S22 | M | pending | - | F-106 |
| F-108 | Preview and send project instructions | S22 | M | pending | - | F-106, F-107 |
| F-110 | Route fleet agent communication through the coordinator | S22 | L | pending | - | F-087, F-088, F-106 |
| F-109 | First-run and coordinator conversation pilot | S22 | M | pending | - | F-104, F-105, F-107, F-108, F-110 |
| F-111 | Expert UX audit and usability baseline | S23 | M | pending | - | F-104, F-109 |
| F-112 | Project navigation and visual hierarchy | S23 | M | pending | - | F-111 |
| F-113 | Setup, CLI and guide usability | S23 | M | pending | - | F-105, F-111 |
| F-114 | Improve chat, review and approval interactions | S23 | L | pending | - | F-107, F-108, F-110, F-112 |
| F-115 | Accessibility and responsive usability checks | S23 | M | pending | - | F-112, F-113, F-114 |
| F-116 | Usability retest and final fixes | S23 | M | pending | - | F-113, F-114, F-115 |
