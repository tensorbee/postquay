# Everyday collaboration

Planned in [S21 and S22](../sprints/SPRINT_PLAN.md#s21-focused-resume-briefings). The design extends [task memory and reviews](18-task-memory-and-reviews.md) and [fleet coordination](19-fleet-coordination.md). The stories are pending. External product capabilities below are based on their documentation. No comparative benchmark has been run.

## Product decisions

- Give users two starting choices, **On this computer** and **Connect to a team**. A local first exchange needs the executable and the local daemon. A team uses the same executable on the workstations and one self-hosted server. An installed coding harness runs on its workstation.
- The server never launches, embeds or controls a coding harness. It authenticates, stores, routes and displays conversation messages. Agent-side notification and wake integrations are optional and subject to the approved session. Use the inbox when wake is unavailable.
- All core flows work without a Postquay model key. Optional server AI is deferred. A future proposal could use a separately configured, opt-in model API and would need its own scope and data review.

## Focused resume briefings

F-101 through F-104 extend F-071 and F-092. Reuse the local task resume view and the remote role briefing's existing access paths. Support an explicitly selected task or review as the focus when the caller can read it. The view carries the source revision, applicable worktree and Git target, and the last confirmed sync information where available. A project briefing without a task focus remains available for orientation.

1. **Select visible records.** Authorise the binding, worktree, project, channel, membership and history scope as applicable. Read existing journals and review records. Filter first, then rank. A source's visibility also governs links, omission reasons, counts and summaries.
2. **Put required evidence first.** Start with the task goal, currently applicable decisions, unresolved blockers and the exact review targets. Keep project-wide blockers that explicitly apply even when a task is selected. Flag a check for a different revision as stale and a source that has fallen out of the caller's view as unavailable only when the caller already has a visible reference. Distinguish a tested result from an agent's progress claim. If a required set exceeds the bound, show the incomplete view with a cursor or direct link to continue. Give supplementary updates the remaining space using a stable tie-breaker.
3. **Preview and reuse.** Render Markdown and JSON from the same structured result. Show the selection reason and source for each visible inclusion. Show omission detail only when requested and authorised. Read against a consistent revision. If the revision moves after a preview, show that the view has changed instead of claiming the earlier preview still matches. A preview is read-only.
4. **Resume on demand first.** Use the normal approved workstation session for CLI and MCP. A tested host adapter can attach the same briefing on startup when enabled for that task. Deduplicate callbacks using the host session or logical startup, scope and selected revision. If the adapter is absent, declined or unsure of identity, the manual command stays available for an authorised agent. The adapter never injects a raw transcript.

Measure the old and new views on identical synthetic scenarios. Score relevant facts retained, unrelated facts presented, obsolete evidence accepted as current, appropriately unknown answers, tokens or bytes and time to obtain the view. In local mode, recover after killing the daemon and harness without an exit hook. In shared mode, take the origin offline and verify the second device can see what was synced. Exercise outdated decisions, a moved checkout, stale evidence from a previous pass and an item that cannot be retrieved.

## First-run setup

F-105 extends existing setup and diagnostics rather than adding another installer. From a clean install, guide local users to bind two folders, start their existing agents, then send and receive a first message. Guide a team operator to start the server and create a join link, and guide the invited user to redeem that link on the workstation and bind a checkout. Show the next action with its shell, directory, machine and example values. Keep details of storage, hooks and providers under a secondary help path.

Diagnose installation, daemon, server connection, project binding and harness separately. Show which steps worked and one concrete next step. Report verified automatic wake independently from manual inbox access and identify the relevant harness version. A successful connection is different from a successful first exchange. Re-running setup must preserve unrelated settings and handle expired invitations and a missing harness without requiring the operator to start over. Keep the normal flow keyboard accessible and usable on a narrow window.

The pilot measures completion and time from an installed executable and available harness. Record install time separately. Set the initial UX target at a first exchange within five minutes for a newcomer using prepared prerequisites, then record observed time, prompts, wrong turns and recovery. If no first-time participant is available, label the result a scripted rehearsal. Avoid inferring real user experience from a passing fixture.

## Coordinator conversation

### What users see

In the web app, open **Project → Chat with coordinator**. The header shows the current coordinator and whether the agent is reachable. An authorised operator can type “What is blocked today?” or “Ask the API and web roles to stop landing checkout changes until the schema review is finished.” **Ask for status** creates a normal open request addressed to the coordinator. A separate **Project status** view displays existing fleet facts, including observed job state, pending reviews or approvals where visible, and their update times. The agent reply is labelled with the actual author and time.

Show a short delivery sequence. **Saved** means the server committed the request. **Waiting for coordinator** means a saved request is awaiting a holder or handling. **Acknowledged** requires an explicit agent receipt. **Replied** requires a committed reply. Only report a harness notification or wake when the available transport supports that evidence. If the server cannot be reached, keep the operator's draft available in the composer and show the uncertainty. A lost response to a send is resolved with the same operation ID.

### Routing and authority

- F-098 currently publishes operator status messages with `requires_response = 0`. Reuse its operator identity, policy checks and receipt mechanisms where compatible. Add a request-and-reply flow with a stable conversation ID scoped to the project and authorised operator audience. An ordinary question in this conversation creates one logical request for the coordinator. It does not fan out.
- Resolve the coordinator and its active lease using project identity and the current revision. Keep durable requests while a coordinator is offline or absent, when the project is open and the operator may send. Reuse the role inbox when there is a valid holder. Preserve one authoritative conversation even when delivery identity changes. On promotion, transfer only unresolved work through the authorised transition. Use a transaction or a durable operation boundary to prevent dual live deliveries and fence stale acknowledgement and reply after a role change. Retain original attribution and completed replies.
- The project operator's message is submitted under their own permission. The coordinator may use its usual scoped access to read status, request updates from roles and respond. Free text never adds a permission, grants an approval or overrides an action gate. Enforce server access on thread reads, inbox and reply paths, cursor replay, exports and audit projections. Reuse retention, archive and revocation barriers. A recipient's agent and any new holder see only what they are authorised to receive.
- **Send project instruction** is a separate action. An operator may start from an original message or an agent-drafted proposal. Show the final text and resolved audience of selected roles or the whole project. Bind confirmation to that text, scope and audience revision, expire it on change and need a fresh preview before send. Reuse F-098's durable per-recipient fanout and idempotent receipt. The coordinator can acknowledge and report progress in chat. A proposal or acknowledgement carries no broadcast or approval authority.

### Project agent routing

F-110 makes the coordinator the route for communication between fleet project agents. An agent can ask in plain language, for example, “Can you ask the API role which response shape is final?” The server delivers that request to the current coordinator. The coordinator decides whether it can answer from records it is authorised to see or needs to ask the API role. If the API role replies, the coordinator relays the result to the requester. Postquay links forwarded messages and responses to the original request. The sender, original author and acting coordinator remain distinguishable. A structured role reference may help routing when needed. The agent can express the request without knowing a topic name.

Enforce the route on fleet agent writes at the server, including replies, mentions, topic delivery and replay from older clients. Review requests and task notifications that carry a worker's message go through the coordinator as well. Keep the original review participant and target revision so message routing does not change who may review or what was reviewed. Use the current coordinator's fenced lease. Existing internal messages retain their historical attribution and visibility. A stale direct reply can be resubmitted as a new coordinator request with an authorised source reference. When the coordinator is unavailable, keep the request pending and use the established failover workflow. Authorised human broadcasts, first-party system notices and standalone non-fleet messaging keep their separate authority. Content supplied by an agent cannot acquire system authority just because an existing feature formats it as a notice.

### When topics help

A topic is a named subscription list. It helps when a predictable audience should receive recurring events, such as release notifications sent to interested roles. The additional setup pays off only if the same group needs many such updates and subscriptions should outlive a session.

Topics are unnecessary for asking the coordinator a question or passing an instruction to a project. The coordinator can understand the message in context, choose the people involved and track their responses. A human can choose explicit recipients or the whole project for an announcement. Keep existing topics available for configured system integrations, such as GitHub PR or CI events. Test that worker agents cannot use them to bypass the coordinator. The normal S22 setup, chat and agent workflow require no topics.

### Operating boundary

The browser sends to Postquay. The server writes the request and exposes it to the coordinator's approved workstation session. The harness on that workstation generates the reply using its own model setup. The server validates, stores and displays the reply. An offline coordinator yields a pending message and, when accessible, a timestamped factual snapshot. Neither retry nor failover silently starts a model session. The initial S22 test uses a synthetic agent and disposable homes. Real provider or deployment evidence is a separate operator exercise.

## Product lessons carried into stories

| Source | Learning and application |
|---|---|
| [Concord MCP](https://github.com/Get-Concord-AI/concord-mcp) | Reports harness capability and reachability separately and exposes task handoff evidence. F-102 keeps evidence inspectable. F-105 shows a capability-specific next step. |
| [ChatterBox](https://github.com/UnlikeOtherAI/ChatterBox) and [AgentBus](https://github.com/jahwag/agentbus) | Directed inboxes, explicit acknowledgement and restart recovery make delivery understandable. F-106 reuses durable delivery and F-107 exposes the receipt states rather than inferring that the agent saw a notification. F-109 tests failure and recovery in the first usable flow. |
| [Agent Relay](https://github.com/AgentWorkforce/relay) | Cross-harness messaging is already a useful stand-alone product. F-105 and F-109 measure time to a first real exchange and distinguish the local and shared setup paths. |
| [Beads](https://github.com/gastownhall/beads) and [Mem0](https://docs.mem0.ai/core-concepts/how-it-works) | Lead with ready work and blockers. Use explicit scope and typed source metadata before relevance scoring. F-101 reuses local and fleet records for those checks. |
| [MemOrch implementation](https://github.com/sermakarevich/memorch) | The selection is inspectable and harness adapters handle their own lifecycle. F-102 exposes a preview and F-103 tests opt-in delivery without repeated injection. |

## Research findings and limits

| Paper | What transfers to Postquay |
|---|---|
| [Lost in the Middle](https://aclanthology.org/2024.tacl-1.9/) | Its retrieval experiments show that the position of relevant information can affect model performance. Put the urgent decision and unresolved work near the start of the brief. Compare a focused view against the existing brief instead of treating more context as better. F-101 and F-104. |
| [LongMemEval](https://arxiv.org/abs/2410.10813) | Its benchmark separates cross-session reasoning, temporal reasoning, updates and abstention. Build analogous fixtures for a superseded rule, reviewed revision A versus B, a result that never synced and a status question with no known answer. Report each case separately. F-104. |
| [Memory Is Not Enough](https://arxiv.org/html/2612.45291v1#S7) | Distinguishes retrieval from appropriate use. Its evaluation supplies memory candidates and approximates assistant harnesses, so results do not establish end-to-end coding-agent gains. Test relevant, stale, distracting and private items separately. Start with deterministic selection and inspectable reasons. F-101, F-102 and F-104. |
| [Why Do Multi-Agent LLM Systems Fail?](https://proceedings.neurips.cc/paper_files/paper/2025/hash/b1041e52d3be19f0a9bc491657488e4a-Abstract-Datasets_and_Benchmarks_Track.html) | Its taxonomy distinguishes specification, coordination and verification failures. Carry the operator's request, ownership, evidence and unresolved state through handover. Test each failure explicitly. Datapoints from the benchmark do not establish gains for this implementation. F-106 through F-109. |
| [A Scalable Communication Protocol for Networks of Large Language Models](https://arxiv.org/abs/2410.11905) | Use natural language for the user's intent and structured fields for recurring routing, scope, delivery and authorisation. This design uses Postquay's existing protocol. F-106 and F-108. |
| [Guidelines for Human-AI Interaction](https://www.microsoft.com/en-us/research/publication/guidelines-for-human-ai-interaction/) | Set expectations on first use and make correction or dismissal easy. Show what a status request will do and what the product knows if the agent is unavailable. F-105, F-107 and F-109. |
| [Enabling Large Language Models to Generate Text with Citations](https://aclanthology.org/2023.emnlp-main.398/) | A citation can be present without fully supporting a claim. If a model-generated status draft is later evaluated, score claim support, freshness and coverage against the deterministic snapshot. Use human-checked synthetic fixtures. |
