# Trim older messages without removing the channel

Proposed in [Sprint 8](sprints/SPRINT_PLAN.md). Keep unlimited history until an explicit action or policy applies. A local trim affects one device. A server trim retires history across the channel. Neither operation changes its identity, membership, coordinator, configuration or new messages.

| Choice | Who can initiate | What happens |
|---|---|---|
| Free space here | Local operator, even offline | Evict downloaded attachments alone or eligible cached threads on this device. Remote content stays available subject to permissions and retention. |
| Trim channel history | Online human channel administrator | Remove eligible older threads and their unreferenced attachments from the server. Reconcile every connected copy. |
| Schedule cleanup | Local operator or channel administrator within their respective scope | Separate disabled-by-default policies, audit records and cutoff settings. Never promote a local rule to server scope. |

## Decide what qualifies

Choose the exact profile and channel. Select a UTC instant or an age such as 90 days. Resolve relative ages at preview time and show the resulting UTC boundary in local time too. Use server-accepted timestamps and event order. Exclude a thread if any activity is at or after the cutoff. Default to whole threads whose derived state is `resolved` and standalone informational messages requiring no reply; key eligibility on the state derived from ordered events, never on a stored column. A recent reply keeps its entire parent chain. Never trim open, acknowledged, waiting-for-clarification, blocked, answered, held, pinned or disputed work, evidence needed by a current handover, drafts, queued or uncertain operations, held drafts (with their stored replay payload), active claims, active transfers or files still referenced by retained messages. A thread whose requester departed or was reassigned stays open for review and is not eligible until it is resolved by the original requester or explicitly reviewed. A held draft is never silently failed or discarded: only an explicit operator discard or a documented barrier decision removes it. An outbox or held-draft replay payload exists only until the row settles or is discarded: acceptance and a final failure clear it, a queued or uncertain row keeps it for the consented replay, and channel removal deletes the row together with its payload. Retain the minimal non-content receipts required for replay protection; a receipt carries the channel, sender agent, operation ID, digest, message ID and sequence, never the subject or body, and survives until purge. Exclude the only copy of local-only history from cache eviction. A membership's `visible_from_seq` is a visibility boundary, not a trim: it hides pre-join events from that member and never deletes or retires content for anyone else. Server schema 006 message bodies and subjects are plaintext, so a server trim that removes a body must also retire its access and leave the content-free receipt and event sequence intact for replay protection; there is no encryption key to destroy (S4-R7). Encryption at rest is an optional future feature that, if built, is off by default and enabled per deployment, so retention must not assume content is encrypted.

## Preview and commit

In the terminal, select History then Free space here or Trim server history. Always show the scope, immutable channel ID, cutoff, retained reasons, candidate thread and message counts, unique reclaimable bytes, estimated delay, active backup retention and disconnected devices. An empty preview is a no-op. The following commands describe the proposed operator surface.

```console
postquay history preview --channel CHANNEL_ID --scope local --older-than 90d
postquay history preview --channel CHANNEL_ID --scope server --before 2026-01-01T00:00:00Z
postquay history apply --preview PREVIEW_ID
postquay history status JOB_ID
```

Bind the preview to actor, scope, device where applicable, channel generation, policy revision, high-water sequence, eligible IDs, cutoff and expiry. A server action requires fresh authentication and explicit confirmation naming the channel and count. Keep this outside the agent API. A scheduled server job needs a separate, revocable standing policy with a minimum age and maximum batch size. Pause on unexpected volume or an expired grant. Never queue a server deletion offline.

Recheck membership, holds, references and thread revisions within the write transaction. Invalidate a stale candidate instead of widening the approved scope. A new reply wins if it commits first. A reply to an already retired parent fails with a clear reason and can be redrafted as a new topic. Keep a durable progress record for retries. Cancellation stops future batches and reports committed changes. Never promise undo.

## Synchronisation and recovery

- **Local.** Keep the contiguous cursor (`sync_cursors.last_seq`), deduplication receipts and compact eviction markers. Normal catch-up must not immediately download evicted content. Only an explicit retrieval may rehydrate it after checking membership and remote availability. The device can remove a local cache without a network connection. `postquay sync repair` rewinds the cursor to the member's first visible sequence and rebuilds from a fixed-head snapshot; it never deletes local receipts, and an accepted outbox receipt keeps its `remote_seq` across repair and restart.
- **Server.** Commit a content-free retirement record and remove access to selected bodies together. Include exact exceptions for protected threads in any compressed ranges. File reclamation follows reference checks. Publish a new retention revision. Do not reset the whole channel generation or invalidate unrelated assignments. `visible_from_seq` on a membership is a per-member read boundary (1 for `full`, the join event's sequence for `from_join`); it is applied as `seq >= visible_from_seq` on reads and is never a retention cutoff or deletion.
- **Retained floor.** The events page's retained floor is S08's and is dormant until then: no retention exists in S04, so the server uses an injected default of `1`, and `410 cursor_expired` is defined and tested but not produced by a live deployment. When S08 adds retirement, a fresh cursor initialised to `visible_from_seq - 1` is below the floor only when that member's first visible events were retired; the client treats 410 as a repair signal, not a user error.
- **Reconnect.** Apply deletion records before inbox display, snapshot hydration or replay. Never re-upload missing cached messages. An expired cursor requires an authorised snapshot that respects local eviction and replays only the tail through the ordered events page. A snapshot pins `snapshot_head` on its first page, so a message appended between pages is not missed. A stale device may still hold copies until it reconnects. A restored backup must apply the independent deletion log before serving reads.
- **Report.** Distinguish inaccessible live content, files actually reclaimed, SQLite space reusable inside the database, offline copies and dated backup expiry. Keep content out of the audit record. Previously exported files and third-party agent conversations cannot be recalled.

The legacy share adapter never performs server trimming. Migration must preserve the original share and honour retirement records on repeat imports.
