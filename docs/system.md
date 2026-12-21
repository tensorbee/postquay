# Architecture and delivery contract

## One service on each machine

```text
 Codex ─┐     Claude Code ─┐     Antigravity, OpenCode, OMP …
        └──────────┬───────┴───────────────────┘
             CLI / optional scoped MCP client      operator TUI
                          └───────────┬───────────────┘
                             private local IPC
                                      │
                 postquay service  ·  one per OS user
                  ├─ profile sessions, bindings and grants
                  ├─ SQLite journal, inbox, outbox, cursors
                  ├─ fair scheduler, transfer pool, notifications
                  └─ channel adapters
                     ├─ existing filesystem protocol
                     └─ HTTPS / WSS ── DigitalOcean Droplet ── SQLite
                              └─ streamed transfers ── local files
```

Use one signed native executable for CLI, service and production TUI. Use Rust with [Ratatui](https://docs.rs/ratatui/latest/ratatui/) and Crossterm for terminal interaction. The working prototype separates state transitions from rendering. In production the TUI should render daemon snapshots and submit typed commands over local IPC. Run blocking SQLite work on a dedicated worker. Keep the UI responsive during transfers. A terminal, CLI invocation or optional agent bridge is a client. No extra background worker per repository, channel or AI model.

The current prototype exposes `postquay demo` and, on Unix and Windows, `postquay service start|run|status|state|stop|pause|resume` plus local `channel create`, `bind`, `channel start|stop`, `agent context`, `agent send`, `agent reply`, `agent inbox`, `agent thread` and `agent receipt`. Linux also implements opt-in `service install-at-login` and `service uninstall-at-login`; macOS and Windows login integration is deferred to F-063. The foreground service verifies a private owner-only state directory, takes a file lock before opening the journal or replacing a stale endpoint, and serves bounded JSON version 1 requests with timeouts over a Unix socket or a local-only Windows named pipe. Unix endpoints require matching peer UIDs, fall back to a short private socket path when the state root is too long, and clients verify that fallback directory before connecting. Windows endpoints use an explicit current-user SID ACL, peer SID checks in both directions and a bounded client acknowledgement before the server disconnects, reject reparse points and unsafe state paths, and use a private per-user state root with an inheritable directory ACL for the journal and sidecars. It opens no TCP listener. State defaults to the per-user location and accepts an absolute `POSTQUAY_HOME` override for tests. Local bindings store canonical roots and resolve the client's absolute current directory by the deepest unique root; ties, stopped channels and disabled nested bindings fail without falling back. Local send and reply are strict JSON stdin operations that derive author and channel from the binding and recipient from same-channel membership or the addressed question parent; reserved protocol fields are rejected before dispatch. Only question and answer kinds exist; messages are synthetic, plaintext and local only, without leases, attachments, encryption or remote delivery. Message, event and outbox rows commit in one transaction, inbox and thread order by committed event sequence, and the outbox stores a SHA-256 digest of the validated payload. Identical operation IDs replay the same message and thread IDs, changed content conflicts, and inbox, thread and receipt results are scoped to participants and the sending agent. Bare invocation, the future `postquay tui` and unknown commands return a version 1 JSON error envelope with a UUID `request_id` and never open sample data. Other agent commands fail closed until the agent API exists. Linux is exercised natively by the full process tests, including a real Unix connection whose kernel-reported peer UID is checked against a deliberately different expected owner and rejected before any request is read; that is a native denied-policy exercise, not cross-account coverage. macOS ARM64 and Windows x64 code paths are statically cross-checked only with Clippy using `LIBSQLITE3_SYS_USE_PKG_CONFIG=1`, but neither OS is natively verified in this environment. Native macOS and Windows lifecycle and denied-peer acceptance is tracked as F-063 and remains pending. A real second-user rejection requires an isolated disposable OS account and has not been run; see the [native acceptance checklist](../README.md#native-acceptance-checklist).

A process lock in an OS-private runtime directory and a startup handshake prevent double scheduling. Check the peer and protocol version before connecting. Never kill a process based only on a stale PID. The service owns all database writes. A bounded shutdown records unfinished operations, closes streams and commits before releasing the lock. Handle normal termination, sleep, network changes and clock drift. Timers use monotonic time, persisted deadlines use server UTC.

| OS | Startup and local connection | Secret storage | Local data |
|---|---|---|---|
| macOS | Per-user launchd LaunchAgent, private Unix socket with peer UID check | Login Keychain | ~/Library/Application Support/Postquay |
| Linux | systemd user unit or foreground supervisor, private Unix socket with peer UID check | Secret Service when available, interactive unlock or managed workload identity otherwise | XDG_STATE_HOME/postquay, default ~/.local/state/postquay |
| Windows | Per-user Task Scheduler at logon or foreground, local-only named pipe with explicit user SID ACL and peer check | User-scoped DPAPI or Credential Manager | %LOCALAPPDATA%/Postquay |

No privileged install or inbound internet listener required. Headless boot before login needs a separately configured service identity and protected credential provider. Avoid plaintext fallback when a keychain is locked. On Windows deny remote pipe clients, set an explicit [security descriptor](https://learn.microsoft.com/en-us/windows/win32/ipc/named-pipe-security-and-access-rights) and avoid machine-wide [DPAPI](https://learn.microsoft.com/en-us/windows/win32/api/dpapi/nf-dpapi-cryptprotectdata) scope. WSL and a native Windows login are separate environments by default. Never point two daemons at the same database.

Service control accepts start, run, stop, status, state, pause, resume, install-at-login and uninstall-at-login. Explicit start clears the durable manual stop and runs in the foreground. The Linux systemd user unit runs `service run`, which honours a manual stop by exiting successfully without opening the journal or endpoint, so a clean stop suppresses a supervisor restart until explicit start. Pause and manual stop persist separately from channel switches in a private `lifecycle.json` under the state directory. A stopped channel stays stopped across restart and resume; pause survives restart. While paused, send and reply fail with retryable `service_paused` before any write, while management, context, inbox, thread and existing receipts remain available. When fully stopped, a standalone controller records pause, resume or manual stop under the same process lock without starting sync. Linux install-at-login writes a marked systemd user unit that pins the selected absolute `POSTQUAY_HOME` and an owned `default.target.wants` link, without calling the user manager or overwriting unrelated units. macOS and Windows login integration is deferred to F-063.

## Identity and routing

A profile pins a service origin, tenant and human or workload subject. Each immutable channel has a generation, policy, adapter and ordered event log. Membership grants identify who may operate each named agent on approved devices. A binding maps a canonical local root and optional worktree to one profile, channel and agent. A session pins exactly one binding, allowed operations, expiry and an instance ID.

- Resolve physical paths with OS-aware case handling, including symlinks, junctions and UNC paths. Match whole path components. Prefer a unique deepest registered root. Require explicit selection for ties, unknown worktrees and moved roots. Recheck after checkout changes. Never infer identity from a Git URL, recent TUI selection, environment supplied by a repository or an incoming message.
- A trusted launcher passes an opaque session capability through a protected local handle. Ordinary CLI commands use the session implicitly. Reject channel and sender overrides. A new process with no approved session can request binding through the operator. No silent fallback. The human TUI uses a separate control session. Destructive remote operations require fresh interactive authorisation outside agent tools.
- Channel messages are readable by all channel members by default. Addressing controls delivery, not secrecy. Agents receive only their assigned inbox and relevant threads. Split confidential work into separate channels. Display the audience before sending.
- Session scoping prevents accidental cross-posts. A fully privileged shell running as the same OS user can access that user's files. Use separate OS accounts, isolated workspaces and narrow broker access for mutually untrusted agents. Never rely on a prompt to enforce tenant boundaries.

## Remote transport and sign-in

Deploy one self-hosted Rust server on a [DigitalOcean Droplet](digitalocean.md) in London. Caddy terminates HTTPS and WSS. The server owns the SQLite event log, authentication checks, membership, claims, private file tree and lifecycle jobs. Devices never open the server database or mount its disk. Keep the service independent of the production AML network.

Use the system browser with [authorisation code and PKCE](https://www.rfc-editor.org/rfc/rfc8252.html), state, nonce, exact callback and issuer validation. On headless machines use an enabled device flow or a managed workload identity with revocable grants. Store refresh material in the OS credential store. Use short-lived access tokens scoped to the service. Validate issuer, audience, expiry, subject, tenant and current device grant. Recheck current membership on each operation. A 401 pauses that profile and prompts reauthentication. Other profiles keep running.

The workstation needs a Postquay login. Keep provider administration separate from the application. A WebSocket per profile signals changes without transferring attachment bytes. Use bounded authenticated HTTP requests for all uploads and downloads. Recheck membership and generation on new chunks and before publication. Cancel active streams on revocation and discard uncommitted data. Previously downloaded copies may survive.

## Durable records

Each workstation and the server have separate databases. Keep each SQLite database on a local disk with transactions, WAL, foreign keys and a single writer. Protect the directory and store payloads and attachments encrypted with per-channel data keys wrapped by the OS credential store. Cover temporary files, WAL, caches and backups in the threat model. Never copy the database to a synchronised folder.

The baseline journal schema in [src/schema.sql](../src/schema.sql) is version 1 and installs inside one transaction. Channel UUIDs are immutable and generations only increase. Multiple agents can belong to one channel, bindings may share a canonical root so ties are rejected explicitly, message parents and threads stay inside one channel, and outbox operation IDs are unique per channel and sender. Opening refuses nonempty unversioned databases, negative versions and incomplete version 1 journals before changing journal settings. The foreground service opens this journal.

| Record | Key and important fields |
|---|---|
| Profile, device, channel | scoped IDs, origin, tenant, adapter, generation, policy revision, desired state, observed state, last error |
| Binding, session | channel ID, agent ID, canonical root, device grant, enabled flag, expiry, permitted actions |
| Message | channel ID + message ID, thread ID, reply ID, authenticated sender, recipient, kind, creation UTC, response flag, subject, body reference, manifest digest |
| Receipt and claim | channel + recipient + message, status, lease owner, server expiry, fencing number, effect reference |
| Outbox | channel + sender + idempotency key, stable message ID, generation, digest, staged files, retry time, expiry, result |
| Cursor and thread | channel + stream + device, last contiguous committed sequence, thread participants, requester, state, latest events |
| Audit and job | operation ID, actor, opaque target, generation, policy decision, progress, timestamps, error class |

### Publish and replay

1. Validate binding, recipient, permissions, size and topic. Generate a UUID and stable operation key before any network call. Snapshot files into a private spool, hash the exact bytes and commit the outbox row locally. Reject path traversal, absolute paths, symlinks, device files and ambiguous portable names. Use generated IDs for disk names. Do not execute attachments.
2. Ask for an upload reservation tied to the exact channel, sender, generation, manifest and quota. Upload only missing bytes to staging with checked offsets. Verify SHA-256 and size, sync the completed file, rename it on the same filesystem to a unique immutable key and sync the parent directory before committing the reference. Readers see only committed references. After a crash, reconcile reservations and reclaim unreferenced files only after excluding active publications and backups. Expire abandoned uploads.
3. Commit through one short SQLite write transaction on the server. Perform no network or file transfer while holding this lock. Check open generation, grant, reservation and expected channel head. Increment the head conditionally, append the next sequence, record the immutable manifest reference and insert the idempotency mapping together. Retry head contention with jitter. A repeated key with the same digest returns its existing receipt. Different bytes produce a conflict. Keep deduplication records for the channel lifetime. A transport timeout means uncertain, never assume failure.
4. On a WebSocket hint, fetch ordered pages from the last committed cursor for that channel. Recheck generations and heads on reconnect, startup and periodic reconciliation. When streaming fails, poll active channels every 30 seconds with jitter and idle channels less often. Never advance past a missing sequence. Persist the event, its inbox entry and cursor together. On an expired cursor, rebuild from a consistent snapshot and replay its tail, preserving local receipts.
5. Verify body and manifest before presenting. For large attachments show remote size and verification status, hydrate on demand, and prohibit evidence-based resolution until required bytes verify. Isolate corrupt payloads with a recorded error and retry. Never acknowledge unreadable work. Reconcile full message IDs after restart. No timestamp-only checkpoints.

Coalesce change hints, back off on failures and enforce per-channel fairness, separate transfer and control pools, storage quotas and maximum concurrent transfers. A large bundle cannot block another channel's stop, message or claim. Cap exponential backoff and honour Retry-After. Bound page sizes and report backlog age. Keep polls single-flight and coalesce notifications. Measure requests, bytes, lag, retransmissions and login failures without logging message text.

### Agent handling

Delivery is at least once. Claim a message with a conditional server lease before doing work. One active handler per addressed message across devices. Heartbeat during work, release on clean handoff, and reject expired fencing numbers for replies and receipts. A lease cannot make an external action exactly once. Record intent and durable evidence of each effect. After a crash reconcile with the target repository or system before retry. If the outcome is uncertain, hold for review.

Retain original kinds question, clarification, ack, answer, resolution and status. First question starts its thread. Replies reference the exact parent in the same channel and thread. Messages are immutable. Correct by replying. A single substantive response can replace an acknowledgement. Never acknowledge an acknowledgement or resolution. Derive open, acknowledged, waiting for clarification, blocked, answered and resolved from ordered events. Only the requester resolves after verification. A delivery receipt, a lease and an answer each mean different things.

### Optional coordination and membership

Follow the [handover protocol](coordination.md). Store agent memberships and revisions, nullable coordinator assignment, scoped duties, work assignments, proposals, approvals, handover references and per-event notification receipts. A role revision changes independently of the channel generation. Atomically invalidate superseded grants and append assignment events under one SQLite writer. Separate work ownership from transient execution leases and immutable authorship. Only the original requester may resolve a thread. A departing requester leaves an unresolved question for review. A successor can open a linked follow-up without impersonating them.

### Adapter boundary

The interface needs capabilities, check identity, fetch changes, fetch content, publish, claim, receipt and lifecycle operations. Expose unsupported operations explicitly. Legacy mode preserves channel.json, PROTOCOL.md, sender-owned message directories, per-role state, same-share temporary directory rename and SHA-256 manifest validation. Enforce one writer per role for that mode. Disable remote purge, self-service membership, role transfers and multi-device claims on legacy shares. On missing mount or channel mismatch freeze writes. Never create a substitute local directory. One authoritative transport per channel at a time.
