# Removing a channel safely

To keep a channel and remove only older conversations, use [history trimming](retention.md).

![Remote archive preview showing affected channel and confirmation](archive.svg)

**“Get this project off my machine” and “remove this project for everyone” have separate paths.** Remote management remains available through the authenticated organisation registry even after detaching a workspace. The demo shows a simplified channel menu.

| Choice | Authority | Scope and recovery |
|---|---|---|
| Stop | Local operator | Reversible local switch |
| Detach | Local operator | Remove local bindings and stop syncing. Retain membership. Offer explicit cache removal after pending work is settled. |
| Agent leave | Any agent for itself | Release or transfer this agent’s assignments and coordinator role. Revoke only its channel membership. [Handover details](coordination.md). |
| Account leave | Human member | Revoke the person's membership and their device grants for this channel. Require transfer of the last admin role. Rejoining follows the current open or private admission policy. |
| Revoke agent or device | Admin, or owner of own device | Invalidate its session and outstanding claims. The server ends that device's open sessions in the organisation in the same transaction, and disabling or removing a member ends that account's open sessions there. Historical sender IDs remain. F-064's attribution snapshots are immutable: rename, reassignment, logout or a later session never rewrites an old event or local message, and a correction is a new event. Session rows are history; retention and purge are deferred to S08.. |
| Archive remotely | Channel admin with recent sign-in | Freeze the channel across all devices. Keep a recovery window. |
| Restore | Channel admin before purge starts | Reopen with a new generation. Local bindings remain stopped until explicitly resumed. |
| Purge remotely | Authorised human admin after grace and policy checks | Irreversible remote removal job. Preserve a minimal deletion record, report any retained data. |

## Production procedure

1. Select the exact organisation and full channel ID. Fetch a fresh preview from the service. Show participants, messages, bytes, uploads in progress, local pending and uncertain sends, last-seen devices, retention obligations, earliest purge time and backup expiry. Other machines' offline work may be unknown. Offer a scoped export with a separate explicit destination. Block local detach with pending work until the operator keeps it in a held queue, exports it or explicitly discards it.
2. Archive requires a typed phrase naming the channel and a unique ID suffix, interactive reauthentication and a short-lived, one-use action ticket bound to channel ID, generation, actor and preview revision. Reject stale previews. The distinct admin API does not accept agent sessions. Record the decision and actor. Disable automatic purge by default.
3. Atomically change OPEN to ARCHIVED, advance generation and freeze writes, new reads by agents, invite redemption, claims and new upload grants. Clear coordinator authority and freeze outstanding handovers. Close subscription streams and issue an invalidation to online devices. Control-plane status remains queryable by authorised members. Cancel queued wake jobs. A message already committed remains part of the frozen history. An earlier upload alone cannot publish a message.
4. Proposed recovery window is **seven days**, adjustable upward for policy. Show the server deadline in UTC and local time. Restore invalidates old invites and leases, advances generation and requires a deliberate resume. Hold old pending messages for review. Never silently deliver them after restore.
5. After the deadline the admin separately requests a new purge preview. Require a second distinct confirmation and a fresh sign-in. Enforce any legal hold, policy retention or second-approver rule at the service. A compare-and-set operation allows exactly one winner between restore and purge. Reject requests from stale or offline clients. Return a durable job ID.
6. PURGING blocks restore and all new data access. Revoke grants and drain file handlers, upload reservations and backup leases. Record a durable purge inventory before removing references. Remove staging files, immutable channel files, messages, manifests, indexes, notification payloads, leases, invitations, receipts and derived caches by immutable channel ID. Never share file keys across channels.
7. Checkpoint each batch and retry safely. Re-scan the filesystem and database for late writes, orphaned files and incomplete jobs. Require verified zero live rows, open handles, staged data and payload files before reporting live-store removal. Account separately for SQLite free pages, WAL, filesystem snapshots and off-host backups. Logical deletion cannot prove physical erasure. Report retention holds, backup expiry and failures individually. Keep a content-free tombstone with opaque ID, generation, timestamps, audit reference and outcome. Replicate deletion records independently and reapply them before serving a restored backup.
8. A returning device checks membership and generation **before** replaying work. On confirmed removal or revocation, stop, unbind, suppress notifications, invalidate credentials scoped to that channel and apply the agreed local retention policy. Quarantine unsent material outside the sync queue for authorised disposition where allowed. Show offline devices as unconfirmed. A missing response, 403 or expired login cannot prove deletion. Hold and retry without destructive cleanup.

Remote deletion cannot recall previous exports, offline plaintext copies, Git clones or material already pasted into agent conversations. Specify and display local retention separately. Never promise a remote wipe of an unmanaged computer. A new channel with the same display name receives a fresh ID. No old invitation, cursor, pending item or membership can cross that boundary.
