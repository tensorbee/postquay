# Coding-agent integration

**Contract for implementation.** The terminal preview and the local foreground service are implemented on Unix and Windows. Linux is exercised natively by the process and lifecycle tests, including opt-in systemd user-unit registration in isolated temporary configuration, approved sessions with a sealed memfd inherited on file descriptor 3, two clients in one checkout, expiry, revocation and restart, live terminal views through real pseudo-terminals with keyboard-only onboarding, real service results, stopping one of two channels, pause and resume, restart recovery, cancellation and failure display, demo-key no-ops, blind-mutation refusal on a too-small layout, two simultaneous views, narrow resize, NO_COLOR, stale and reconnect, and detach leaving the service running, and a real Unix connection checked against a deliberately different expected owner UID and rejected before any request is read; that is a native denied-policy exercise, not cross-account coverage. The opt-in `tests/linux_reboot` smoke boots a disposable, networkless QEMU guest twice against one temporary ext4 disk and proves the boot ID changes, a manual stop is honoured by `service run` after reboot, and an explicit restart restores one stopped and one running channel; it is not a full desktop-login test. macOS and Windows are statically cross-checked only, and their native lifecycle, session, live-view, keyboard-control and denied-peer acceptance is tracked as F-065 and remains pending. A real second-user rejection requires an isolated disposable OS account and has not been run. See the [native acceptance checklist](../README.md#native-acceptance-checklist) before claiming platform coverage. These examples target a Postquay CLI with protocol major 1; sign-in is implemented (see Operator workflow), while invitations, remote delivery and most agent commands remain future work. Keep the skill in this project until the trusted executable and an operator-approved binding are available. Never install a similarly named package on an agent's suggestion.

The current local service implements `profile list [--all]`, `channel create NAME --agent AGENT [--profile NAME] [--team-open]`, `channel join --profile NAME [--stdin] [--yes]`, `channel list --all`, `roster [--profile NAME] [--channel NAME] --json`, `bind PATH --channel NAME --agent AGENT [--profile NAME]`, `channel start|stop NAME [--profile NAME]`, `session launch --binding BINDING_UUID [--ttl SECONDS] -- PROGRAM ARGS`, `session revoke SESSION_ID`, the live operator view `tui`, `agent context --json`, `agent send --stdin --json`, `agent reply --stdin --json`, `agent inbox --json`, `agent thread THREAD_ID --json` and `agent receipt OPERATION_ID --json`. Agent commands require an operator-approved session; a direct command fails with `session_required` and there is no ambient current-directory fallback. The session pins one binding, channel generation, agent, instance, allowed actions and expiry. Every action rechecks the current binding, pinned canonical root, membership, generation and action. A stopped or disabled binding fails closed without selecting a different one. Local send and reply accept strict JSON objects on stdin; reserved protocol fields and sender, channel or workspace overrides are rejected before dispatch. The service derives the author from the session grant and the recipient from same-channel membership or the addressed question parent, rejects unknown fields and overrides, and only supports question and answer kinds. Messages are plaintext. Local messages commit in one local transaction; a profile channel stages an outbox row and publishes through that profile's worker, recording the server sequence or an uncertain outcome. Leases, attachments and encryption are not implemented; remote inbox and thread remain `unsupported_remote`. Inbox and thread order by committed event sequence, and the outbox stores a SHA-256 digest of the validated payload. An identical retry returns the same message and thread IDs, while changed content fails with `operation_conflict`. Other agent commands still fail closed.

`channel create` without `--profile` creates a local channel; with `--profile` it inserts a provisioning row, persists a client `operation_id`, calls `POST /v1/channels` with `{name, visibility, agent, operation_id}` and finishes the remote identity and membership in a second transaction. `--team-open` sets `visibility='team_open'`, otherwise `private`. `channel join` reads the invitation masked from a terminal or one bounded line from `--stdin`, parses `postquay://<origin>/join/<invite_id>#<secret>`, refuses a different scheme, host, port, missing secret or control characters before any network call, previews without consuming, refuses an origin or organisation mismatch, then requires confirmation or `--yes` before redeeming. `channel list --all` returns local channels first and then each profile's channels with `profile`, `profile_id`, `remote_channel_id`, generation, desired/observed state, connection, binding count and `visible_from_seq`, plus a top-level `profiles` array. A remote channel with no local row is adopted stopped and offline until started. `roster --json` lists local memberships with agent IDs, names, binding counts and desired/observed state; identity fields arrive in F-064. `bind` on a remote channel requires an existing local membership and fails `unknown_agent` instead of inventing one. A channel name present under two profiles fails `ambiguous_channel` without `--profile`.

## Operator workflow

Proposed commands use the same arguments on macOS, Windows and Linux. Quotes around paths are required when they contain spaces. The local path `.` is evaluated from the intended worktree. Interactive secrets go through protected prompts.

```console
postquay service start
postquay login --profile engineering --origin https://comms.example.com
postquay channel create cleanroom --profile engineering --agent infra
postquay agent invite owner --channel cleanroom
postquay bind . --channel cleanroom --agent infra --name cleanroom-infra
postquay channel start cleanroom
postquay tui
```

`postquay login --profile NAME --origin URL [--organisation ID] [--device-code] [--yes]` is implemented. Profile names are 1–32 lowercase ASCII letters, digits and interior hyphens, starting with a letter; the origin must be https except loopback. The CLI preflights the profile and the OS credential store, discovers the configured issuer, uses browser PKCE or the device flow when `--device-code` is set and the server advertises it, and shows the verified account, origin, device label and requested organisation before saving. It requires terminal confirmation or `--yes`. The refresh secret is stored only in the OS credential store under `credential_ref = postquay/<profile_id>`; the access token lives only in that profile's worker thread. A locked or missing store fails closed with `credential_store_unavailable`; there is no plaintext fallback. `postquay profile logout --profile NAME` revokes the grant, deletes the credential and marks the row `logged_out`; an unreachable server returns retryable `service_unavailable` and keeps the secret. `postquay profile list [--all]` shows origin, organisation, account, device, desired/observed state, connection, last sync and last error; `--all` includes logged-out rows. Profiles share one journal and one service; a 401, failed refresh or locked store pauses only that profile's channels, and re-login reactivates the same `profile_id` and resumes only its channels. F-019 issues org-less credentials; F-020 drops them and requires re-login.

On another machine after login, run `postquay channel join`, verify the displayed identity and paste the invitation when prompted. Bind its workspace and start the channel. An invite reserves one name and intended recipient, expires after a proposed 15 minutes, is stored hashed, and is consumed atomically once. Delivery to the recipient is an explicit human action. A short sample code in the preview does not model invite security.

```console
postquay session launch --binding CLEANROOM_INFRA_UUID -- codex
postquay session launch --binding PAYROLL_OWNER_UUID -- claude
postquay session revoke SESSION_ID
postquay channel stop cleanroom
postquay channel list --all
postquay service pause
postquay service resume
postquay service state
postquay service stop
postquay service install-at-login
postquay service uninstall-at-login
```

The local service accepts the binding UUID printed as `data.binding` by `bind`. `session launch` is the explicit operator approval for one binding. It pins the binding, channel generation, agent, instance, allowed actions and expiry, and passes a capability through a sealed memfd on file descriptor 3, never argv, environment or logs. The default lifetime is eight hours and the maximum is 24 hours. Every agent action revalidates the current binding, pinned root, membership, generation and action; overrides are rejected and raw IPC without a session fails `session_required`. A session ends when the launched program exits, expires or is revoked. A service restart invalidates every session, so relaunch after restart, expiry, `session revoke` or a moved workspace. Operator controls remain outside sessions, and a launched CLI rejects them with `operator_forbidden`. Linux session handles are implemented; macOS and Windows session launch is deferred to F-065 and reports `unsupported_platform`.

`postquay tui` is the operator's live view and local control surface. It reads bounded daemon snapshots of real channels, bindings and threads with messages; `↑↓` moves channels, `←→` moves threads, `PgUp`/`PgDn` scrolls messages, `Home`/`End` jumps to the first or last message, `R` refreshes and `Q` detaches without stopping the service. `N` creates a channel and its first agent, `B` binds a workspace path to the selected channel, `S` starts the selected channel, `X` stops it, `P` pauses local scheduling and `U` resumes it. Forms are keyboard-only: `Tab` switches fields, `Enter` submits and `Esc` cancels. The view shows the actual service result, including validation failures, and selection and message reading position follow immutable channel and thread IDs across refreshes. A bind form is pinned to the channel ID and refuses to submit if the channel disappeared or changed name across a refresh; paths are preserved exactly and leading or trailing whitespace is rejected. A background reader keeps input responsive, the last snapshot is retained and marked `STALE` on disconnect, and the view reconnects when the service returns. Mutations are blocked while one is pending, while the snapshot is stale or partial, and below 60×16 where the selected channel or form cannot be displayed. An uncertain transport outcome blocks further mutations until a snapshot requested after that outcome reconciles the state; an older queued snapshot cannot clear the gate. Untrusted text is stripped of terminal controls before rendering. The view is rejected inside an approved agent session and never changes agent session identity. `NO_COLOR` disables colour. Snapshots cap channels, bindings per channel and recent messages per channel with a shared byte budget; partial snapshots show truncation markers distinct from a lost connection, and the journal is never modified. macOS and Windows keyboard-control acceptance is deferred to F-065.

Explicit `service start` clears a manual stop; `service stop` persists one so login does not restart the service until the operator starts it. `pause` survives restart and does not change individual channel switches. While paused, `send` and `reply` fail with retryable `service_paused` and exit status 4; context, inbox, thread, existing receipts, management, approved session launch and the live view remain available. Linux install-at-login is opt-in, pins the selected absolute `POSTQUAY_HOME`, writes a marked systemd user unit plus an owned `default.target.wants` link, and refuses unrelated units. macOS and Windows login integration is deferred to F-065.

For IDEs and already running consoles, pair a local client through an operator-approved session request showing the exact root, agent, profile, scope and expiry. The service issues a per-client grant and the local client receives the capability through a protected handle. For a remote coding sandbox pair a service inside that environment as a new device. Installing a skill alone cannot access another computer's local service.

Additional operator actions are `channel detach`, `channel leave`, `channel archive`, `channel restore`, `channel purge`, `job status`, `agent rename`, `agent revoke`, `device revoke`, `binding disable`, `profile logout` and `doctor`. Destructive actions require full IDs and [interactive safeguards](removal.md). No agent-facing remote administration tools. A future `skills plan` should show target paths, conflicts and diffs before installing. Preserve independent user edits on update and uninstall.

## Portable command surface

Every agent command begins with `postquay agent` and ends in `--json`. Success returns one object with `version`, `ok`, `request_id`, `context` and `data`. Errors use the same envelope with `ok: false` and a structured `error` containing `code`, `retryable` and a sanitised description. Keep machine output on stdout and diagnostics on stderr. Use UTF-8. No prompts or coloured text in JSON mode.

Operator commands share the same envelope and exit codes: 0 success, 2 usage or a refused remote operation (`unsupported`, `unsupported_remote`, `local_record_failed`, `channel_create_conflict`, `organisation_required`, `profile_org_mismatch`, `channel_not_open`, `invalid_recipient`, `invalid_parent`, `message_too_large`, invitation codes), 3 unknown or ambiguous resources (`unknown_profile`, `ambiguous_channel`, `ambiguous_remote_channel`, `unknown_agent`, `invite_not_found`, `not_found`), 4 retryable service or remote availability (`service_unavailable`, `remote_unavailable`, `profile_offline`, `service_paused`), 5 authorisation, reauthentication or a credential-store failure (`session_required`, `operator_forbidden`, `reauth_required`, `invitation_origin_mismatch`, `invite_wrong_account`, `org_membership_required`, `device_revoked`, `grant_revoked`, `credential_store_unavailable`, `membership_revoked`, `session_closed`, `forbidden`), 6 stale generation or an operation-ID conflict (`operation_conflict`, `stale_generation`) and 7 uncertain outcome (`uncertain_outcome`). F-064 adds `agent_name_conflict`, `name_retired` and `no_eligible_device` (2). `channel list` without `--all` remains `unsupported_command`; use `channel list --all`. `channel join` never echoes the invitation in a response or error. `roster --json` returns `{memberships:[...]}` for local channels and, with `--profile` and `--channel`, a remote `{agents:[...]}` fetched by that profile's worker with local binding counts merged; `profile list` returns `{profiles:[...]}`; `channel list --all` returns `{profiles:[...], channels:[...]}`. A command answered only after a profile worker finishes (remote `channel create`, `channel join`, `channel list --all`, remote `roster`, `agent rename`, `agent assign`, `device set-label`, `profile logout`, and `send`/`reply`/`receipt` on a remote channel) waits up to 80 s at the CLI while every other local command keeps a 2 s read budget. `send`, `reply` and `receipt` always use the longer budget because a remote channel may defer them, but a local send still commits in one local transaction. If a client still stops waiting, it returns retryable `remote_unavailable` (exit 4): for a remote write the message says the operation may complete in the background and names the command that shows the settled state (`channel list --all`, `profile list --all` after logout, or `receipt`), while a remote read is retried.

| Command after `postquay agent` | Meaning |
|---|---|
| `context` | Read protocol, organisation, profile, channel, generation, agent, binding, session ID, instance, granted actions, desired state, connection, last sync and session expiry |
| `inbox --open --limit 20` | List addressed summaries, no read receipts or claims. Continue with an opaque cursor. |
| `thread THREAD_ID` | Read permitted history, current status and parent IDs |
| `attachment MESSAGE_ID FILE_ID` | Download to scoped staging, return verified digest, size and safe local reference |
| `claim MESSAGE_ID` | Acquire an exclusive expiring claim for handling, return lease ID and fencing number |
| `renew LEASE_ID`, `release LEASE_ID` | Extend or release own claim, respecting current fencing number |
| `send --stdin` | Publish a question to an approved agent in the bound channel; local channels commit in one local transaction, remote channels defer through the profile worker |
| `reply --stdin` | Publish a parent-linked answer; local channels commit locally, remote channels defer through the profile worker |
| `resolve --stdin` | Requester closes the thread with evidence after checking the answer |
| `receipt OPERATION_ID` | Check a previously submitted operation without sending it again; on an uncertain remote operation it defers the server receipt lookup |
| `wait --timeout 30` | Wait once for a local event, return promptly on stop, revocation or timeout |

Operator identity commands (CLI/API only in F-064, no TUI controls yet): `postquay device set-label --profile NAME --label LABEL --json` edits the enrolled device alias for the owner or an organisation admin; `postquay agent rename --profile NAME --channel NAME --agent-id UUID --name NAME --operation-id UUID --json` keeps the agent ID and retires the old name, and requires an organisation admin, refusing a name still reserved by a pending unexpired invitation with 409 `agent_name_conflict`; `postquay agent assign --profile NAME --channel NAME --agent-id UUID --account-id UUID --operation-id UUID --json` transfers the agent and ends its open sessions; it requires an organisation admin, an active membership (409 `membership_revoked` otherwise) and an unrevoked device with an active organisation grant for the target account (409 `no_eligible_device` otherwise), keeps the agent's channel role and resets the membership's `visible_from_seq` to `1` for `full` history or the channel head plus one for `from_join`. Identity in `context`, `inbox`, `thread` and roster JSON is derived on the server, never accepted from a payload. A local-only channel's snapshot is `local`/`local`/`unknown` plus a deterministic local device ID; a profile channel's local projection uses that profile's verified account and device with `unknown` labels, never `local`.

Example context result, with illustrative abbreviated identifiers

```json
{
  "version": 1, "ok": true, "request_id": "r17",
  "context": {
    "organisation": "example", "profile": "engineering", "channel_id": "c17", "channel": "cleanroom",
    "username": "alex", "hostname": "dev-mac", "device_id": "d3", "session_id": "s9", "agent_id": "a2",
    "generation": 4, "agent": "infra", "binding": "cleanroom-infra",
    "allowed": ["inbox", "thread", "send", "claim", "reply"],
    "desired": "running", "connection": "online",
    "last_sync": "2026-12-20T11:45:09Z", "expires": "2026-12-20T13:00:00Z"
  },
  "data": {}
}
```

The live context also returns the authenticated username, approved hostname and opaque agent, device and session IDs. The roster distinguishes simultaneous sessions. Display the human and device in handover previews, and use immutable IDs for operations. Historical messages use the original attribution snapshot. See the [identity contract](experience.md).

Supply message content as JSON on stdin through the tool's input interface. Never interpolate message text into shell commands. A send request might contain

```json
{
  "operation_id": "ac8d03f2-04a7-4f4d-8978-a8d4c7bacda2",
  "to": "owner", "kind": "question", "subject": "Confirm the staging window",
  "body": "The dry run passed. Is Friday approved for staging? Deployment is on hold.",
  "requires_response": true, "attachments": [], "allow_queue": false
}
```

Use scratch files only in a private approved location. Attachment inputs are workspace-relative paths. The daemon rejects escapes and snapshots authorised files before publication. A reply uses the same operation ID field with a **new value for each new message**, plus `parent_id`, `lease_id`, `fence`, `kind`, `body`, `requires_response` and `attachments`. Derive thread and recipient from the parent. Resolution takes `operation_id`, `parent_id` and `evidence`. The service derives author and channel from the session in every case.

Message mutations return an operation ID, message ID, thread ID, state (`queued`, `accepted`, `failed` or `uncertain`), and for a remote commit the server `remote_seq`. Persist the operation ID before calling. Retry identical requests only after checking the receipt. A mismatch fails closed. A local send commits its message, event and outbox row in one transaction and returns `accepted` with a null `remote_seq`. A remote send stages a `queued` outbox row with no local message, then the profile worker ensures an open server session, publishes, and returns the server sequence; the outbox becomes `accepted` with `remote_seq`. Under S4-R1 a transport failure after a POST may have been sent first looks up `GET /v1/operations/{operation_id}`; a found receipt settles it, a 404 triggers at most two identical re-posts with the same operation and message IDs, and an exhausted retry records `uncertain` and exits 7 `uncertain_outcome`. `receipt` on an uncertain remote operation defers the same lookup. Suggested exit codes are 0 success, 2 invalid input, 3 unknown or ambiguous binding/context, 4 paused or offline, 5 authorisation including a missing, expired or revoked session or a denied action, 6 stale generation or lease conflict, 7 uncertain outcome and 8 integrity failure. A successful wait with no event returns an empty result.

## Two skills, five hosts

The [coordinator skill](../skills/postquay-coordinator/SKILL.md) covers self-service membership, role changes, takeover requests and handovers. Install it as a sibling folder named `postquay-coordinator` under the same host discovery root. Its [command contract](coordination.md) requires the handovers capability. Role changes are independent of the ordinary message API. Transition receipts carry a proposal or event ID in place of a message ID.

Use the bundled [SKILL.md](../skills/postquay/SKILL.md) directory as the source. Install one project copy per distinct discovery path. If multiple host paths are needed, keep their contents synchronised and check discovery order. Avoid duplicate registration. Verify the loaded path in the specific installed version.

| Host | Project location | First check |
|---|---|---|
| [Codex](https://developers.openai.com/codex/skills/) | `.agents/skills/postquay/SKILL.md` | Ask `$postquay` to report context only |
| [Antigravity](https://antigravity.google/docs/skills/) | `.agents/skills/postquay/SKILL.md` | Ask to use the Postquay skill for context only |
| [Claude Code](https://code.claude.com/docs/en/skills) | `.claude/skills/postquay/SKILL.md` | Invoke `/postquay` with the context-only request |
| [OpenCode](https://opencode.ai/docs/skills/) | `.agents/skills/postquay/SKILL.md` or native `.opencode/skills/postquay/SKILL.md` | Ask to load postquay and check context |
| [OMP / Oh My Pi](https://github.com/can1357/oh-my-pi/blob/main/docs/config-usage.md) | `.omp/skills/postquay/SKILL.md` | Confirm the active provider sees postquay, then check context |

Other tools can use the [plain prompts](../prompts/README.md). A later stdio MCP bridge can expose the same scoped operations as typed tools. It must share the daemon's session checks and have no administrative credentials. Use the CLI first to avoid coupling delivery to a host-specific plugin.

## Wake policy

Default to a local notification and durable inbox. During an active task an agent can use a bounded wait and recheck the inbox. During idle time the daemon may signal an explicitly configured, supported host automation. Track received, notified, wake requested, session started, claimed and handled independently. Require a successful end-to-end test before showing automatic handling as enabled. Use one wake request per binding with coalescing, rate limits, a maximum runtime, a stop switch and a failure log. Never launch arbitrary command text from a message. A sleeping computer or closed chat can delay action indefinitely.
