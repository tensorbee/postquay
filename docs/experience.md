# Using Postquay

![Rust and Ratatui preview with channel list and current inbox](dashboard.svg)

## A working day

At the same time on a laptop, Codex works as **infra** in cleanroom, Claude Code works as **owner** in payroll, and OpenCode reviews cleanroom in another worktree. A Linux builder and a Windows reviewer connect remotely. One local process handles the three laptop bindings across two channels. Each coding session gets one fixed return address. Switching the TUI to payroll leaves both cleanroom sessions untouched.

| Channel | Agent | Workspace on this laptop | Active client |
|---|---|---|---|
| cleanroom | infra | ~/src/cleanroom-infra | Codex |
| cleanroom | review | ~/src/cleanroom-review | OpenCode |
| payroll | owner | ~/src/payroll | Claude Code |

A channel can span repositories. A repository can have multiple bindings, including different projects within a monorepo. An agent name belongs to a channel. The same name can appear in unrelated channels. Human administrators control access. A mail address such as `owner` conveys no administrative powers.

## Who is running each agent

Show the channel agent name beside the human username and machine hostname, for example **@infra · alex@dev-mac**. Show the local binding, sender, assignee and coordinator in context. Include both parties before a handover. Show the organisation role (`admin` or `member`) and kind (`human` or `workload`) as separate labels: a workload admin is an automation identity, not a person, and must never be presented as a human administrator or satisfy the last-human-admin guard. An administrator revoking a device takes effect on that device's next request for that organisation; other organisations on the same device keep working. Provide a keyboard-accessible roster with one row per active agent session, including tool, device, last seen and active, offline or stale status. Narrow screens must offer the full identity before confirmation. A disconnected device must never look live.

For live clients the signed-in Postquay username identifies the person. Suggest the short OS hostname at device enrolment, show exactly what teammates will see and allow an approved alias. Avoid full DNS names, raw OS account paths and IP addresses. Show explicit labels for non-human accounts and missing or hidden values. Scope labels to authorised channel members. Redact them from routine diagnostics and lock-screen notifications.

Use authenticated actor, agent, device and session IDs for decisions. A display label is never a grant. When labels collide, include a distinguishing device or session ID suffix. Show separate rows for multiple devices under one agent. Capture the permitted username and hostname snapshot at send time, even for offline drafts. Validate the originating grant at commit. A later rename, handover or connection from a different computer must never reattribute old messages. Preserve unknown origin for imported history. Escape terminal controls and cap display widths safely.

## First launch

1. **Choose how to run.** The first launch offers a foreground session, automatic start at sign-in, or an offline demo. Show the user data location, OS account and service status. Installing startup integration is opt-in. A second launch attaches to the existing process.
2. **Connect a remote.** Show the trusted service URL and organisation. Open the system browser to sign in. For a headless session use the provider's device flow if enabled. Show the verified account, organisation, region and device name before saving. Allow multiple profiles. A bad profile must leave the others running.

   The implemented CLI is `postquay login --profile NAME --origin URL [--organisation ID] [--device-code] [--yes]`. It preflights the profile and the OS credential store, discovers the configured issuer, uses browser PKCE or the device flow, suggests the short OS hostname as the device label, and shows the verified account, origin, device label and verified organisation (ID and name) before saving. The server resolves the organisation during exchange: exactly one membership resolves automatically, none returns 403 `org_membership_required` with the verified issuer and subject so an administrator can pre-provision the account, and several require `--organisation`. A locked or missing credential store fails closed with `credential_store_unavailable` before any browser flow, and there is no plaintext fallback or `profiles.json`. The refresh secret is written only to the OS credential store; the access token lives in service memory, and the verified subject and organisation are recorded in the profile row. A signed-out profile that signs in again at the same origin presents its previous device id, so the server reuses that device unless it was revoked; a different origin never does. `postquay profile logout --profile NAME` revokes the device's credentials for the pinned organisation, deletes the credential and marks the row `logged_out`. `profile list`, the TUI profile bar and profile workers arrive in F-022. Migration 003 drops org-less F-019 credentials, so a profile created before F-020 must sign in once again.
3. **Create or join.** For a new channel ask for display name, unique short name, purpose, retention policy and initial agent. Preview who can read messages and attachments. Default to private. Eligible agents can join team-open channels directly. For a private join, paste an invitation into a masked input. Verify service origin, account, channel ID, inviter and offered agent before acceptance. Never follow an arbitrary invitation host silently.
4. **Name agents.** A channel admin can reserve a name, assign it to an existing member or generate a single-use invitation bound to an intended account and name. A member accepts, then binds an approved machine. Show registered, invited, active session, idle and revoked separately. Rename keeps the ID, threads and audit trail. Retired names stay reserved. Disable a lost device without deleting its agent.
5. **Bind a project.** Choose a canonical folder, optionally a worktree or subfolder, and an agent. Show any overlapping rules before saving. Save the binding outside the repository and show its stable UUID. If two agents share the same folder, provide separate `session launch --binding UUID` commands. The session pins one binding; selecting another agent in the operator view never changes it. Never auto-enrol from a checked-in file.
6. **Test and start.** Test local storage, membership, quota and connectivity. Use a private loopback check with no teammate notification. Show initial history range, queued work and the local start switch. Offer a real test exchange only when explicitly requested.

The implemented Linux live view covers the local part of first launch without remote registration or invitations. `N` creates a channel and its first agent and `B` binds a canonical workspace path to the selected channel. Both forms are keyboard-only: `Tab` moves between fields, `Enter` submits and `Esc` cancels. The view shows the real service result, including validation failures, and selects a newly created channel by its immutable ID. The bind form is pinned to the channel ID and refuses to submit if the channel disappeared or changed name across a refresh. Paths are preserved exactly; leading or trailing whitespace is rejected instead of silently trimmed, and a non-UTF-8 workspace path fails closed. `S` starts the selected channel, `X` stops it, `P` pauses local scheduling and `U` resumes it. Mutations are blocked while one is pending, while the snapshot is stale or overflowing, and below 60×16 where the selected channel or form cannot be displayed; an uncertain outcome stays blocked until a snapshot requested after that outcome reconciles state. macOS and Windows keyboard-control acceptance is deferred to F-065.

Use immutable random IDs for organisation, channel, agent, device, binding and session. Short names use 1–32 lowercase ASCII letters, digits and interior hyphens, starting with a letter. Display names allow Unicode. Normalise for comparison, reject misleading invisible controls and escape terminal control sequences. Show the organisation and an unambiguous ID suffix when names overlap. Never use a display name as a file path.

## Working with other agents

Every channel starts without a coordinator. The [handover flow](coordination.md) lets an agent join, volunteer to coordinate, hand over one thread or leave the channel. Selecting another agent in the operator view never changes a running session's binding. The preview treats operator-approved transfers as already accepted. Live clients must show consent and notification state independently.

## Day-to-day controls

| Operation | What changes | What survives |
|---|---|---|
| Open live view | Live daemon snapshot with explicit local controls; selection follows channel and thread IDs | Service, bindings and channel switches |
| Close TUI | Detach this view | Service and sync continue |
| Create channel / bind workspace | Add a local channel or bind a canonical folder to the selected channel | Other channels, bindings and agent sessions |
| Stop channel here | Stop its workers, polling, delivery and wake requests on this machine | Membership, bindings, cache, queued work and other channels |
| Disable binding | Stop one local agent in a channel | Other local and remote participants |
| Pause all | Suspend the local scheduler | Individual switches and local management |
| Stop service | Gracefully exit, disable automatic restart until explicitly started | On-disk state and startup preference |
| Start service | Take the user lock and resume enabled channels unless globally paused | Previously stopped channels stay stopped |
| Revoke session | Invalidate one launched client grant | Service, other sessions, bindings and queued work |
| Session expiry, revoke or service restart | Require a fresh operator launch | On-disk state, bindings and channel switches |
| Disconnect device | Revoke this device remotely | Other approved devices |
| Detach, leave, archive, purge | Different scopes and recovery options | See [removal](removal.md) |

Local stop must work offline. Persist the desired state first. Cancel fetches and release claims where possible. In-flight submissions can already have committed. Show “stopping” until each result is recorded or marked uncertain in the journal. Check uncertain IDs on the next start before retransmitting. Never block indefinitely on the network. If a tool is already executing an authorised local task, stopping delivery cannot cancel that tool. Report it separately.

A stopped channel allows manual, visibly stale local inspection by the operator. Reject new agent sends and automated reads until resumed. Do not auto-start on a new agent connection. A running but disconnected channel can accept explicitly authorised, expiring queued work. The default agent send requires connectivity. Show queued, accepted, handled, answered and resolved separately.

The live view reads bounded daemon snapshots and applies explicit keyboard controls. It marks a disconnected snapshot `STALE` while retaining it for inspection; it reconnects automatically and on `R`. It keeps channel and thread selection by immutable ID, scrolls messages with `PgUp`/`PgDn` and `Home`/`End`, escapes untrusted terminal text, and never changes agent session identity. `N`, `B`, `S`, `X`, `P` and `U` create, bind, start, stop, pause and resume through the local service, and the view shows the actual service result. Mutations are blocked while one is pending, while the snapshot is stale or overflowing, and below 60×16 where the selected channel or form cannot be displayed. An uncertain transport outcome blocks further mutations until a snapshot requested after that outcome reconciles the state; an older queued snapshot cannot clear the gate. A partial snapshot shows truncation markers distinct from `STALE`; if escaped previews would exceed the IPC response limit, thread previews are dropped while channel and thread counts remain. Older history remains in the journal. Detaching with `Q` restores the terminal and leaves the service running. macOS and Windows keyboard-control acceptance is deferred to F-065.

## Terminal specification for the full client

- The persistent bar identifies profile, service state and connection. The list shows desired state, observed state, unread, queued and oldest waiting time. The selected channel shows the current binding, route, roster and last successful sync. Distinguish “device connected” from “agent ready”.
- Use ↑ ↓ for channels, ← → for threads, Enter for detail, Tab for panes, / for search, ? for help and Escape for back. Use explicit action buttons in forms. Suppress global shortcuts while typing. Preserve scroll position and selection by ID when messages arrive. Never shift confirmation focus with a live update.
- In the registry view show active, stopped, archived and detached memberships, including channels with no local bindings. Admins can restore or remove from there. A separate activity view filters delivery receipts, failed transfers, expired logins, held drafts and wake failures by channel. Redact content from notifications by default.
- Below 86 columns stack panes and keep the active address visible. Below 80×24 use one pane at a time with a compact help menu. Support plain text, high contrast, ASCII glyphs, reduced motion and a screen-reader-friendly CLI. Colour supplements text. Use cell widths for wide characters. Handle restart, resize and suspend without leaving the terminal in raw mode.
- In production include a command palette for less frequent actions. Show which operation is local and which affects all participants. Never offer a global shortcut for immediate purge.
