# S04 design rulings (coordinator, Claude, 2026-12-22)

These rulings bind the S04 plans `.claude/plans/F-023-design.md` to `F-027-design.md`. They come from the coordinator review of DeepSeek's drafts. A ruling overrides a plan where they differ. The S03 rulings (R1–R12) and every S03 invariant still apply.

## Accepted open decisions

The plan recommendations below are accepted as written. Where a later ruling here refines one, the ruling wins.

| Plan | Accepted decisions |
|---|---|
| F-023 | 1 client `message_id`; 2 thread derived on the server, caller `thread_id` rejected; 3 request cap of 128 KiB with body ≤ 64 KiB and subject ≤ 512; 4 a same-digest replay returns the receipt after a generation change, on both the remote and local paths; 5 409 `channel_not_open` |
| F-024 | 1 snapshot route; 2 keep `/events?after_seq=N` and correct digitalocean.md; 3 injected floor defaulting to 1, plus `sync repair`; 4 orphan replies stored as events only; 5 reuse `messages`/`events`, subject to S4-R2; 6 fixed-head snapshot pages |
| F-025 | 1 to 7, as written (`GET /v1/events`, blocking `tungstenite` with rustls, hint `{channel_id, head_seq, generation}`, close a lagging subscriber, 30 s/120 s polling with ±20% jitter and a 300 s cap, a recheck on every hint, client pings) |
| F-026 | 1 to 7, as written, subject to S4-R3 and S4-R4 |
| F-027 | 1, 2, 3, 4, 5 (TUI is display-only), 6 and 7, subject to S4-R5 and S4-R6 |

F-023 open decision 6 (encryption at rest) is resolved by the operator under S4-R7: no encryption in S04.

## Rulings

**S4-R1. Uncertain sends inside F-023.**
- **During the command:** when a publish ends in a transport error after the request may have been sent, the worker first reads `GET /v1/operations/{id}`. If the receipt is found, the row becomes `accepted`. On 404 the worker re-posts the identical request with the same `operation_id` and `message_id`. It does this at most twice, with short jittered backoff, inside the deferred client budget.
- **When attempts run out:** the row stays `uncertain` and the command exits 7 `uncertain_outcome`. Exit 7 is introduced in F-023, not F-026, together with its row in docs/agents.md.
- **After the command:** F-026 owns all later reconciliation and replay. A same-command retry is not queueing: it happens while the operator waits for the answer.
- **F-023 acceptance:** drop the first response, then show the second attempt or the receipt lookup returns the original `message_id` and `seq`.

**S4-R2. Remote peer rows in the local journal must never look like the local account's agents (F-024).**
- **Schema:** reusing local `agents`/`memberships` for remote actors needs a marker. Local schema 6 adds `memberships.origin TEXT NOT NULL DEFAULT 'local' CHECK(origin IN ('local','remote_self','remote_peer'))`.
  - Rows created by F-022 create or join, and F-023 adoption, are `remote_self`.
  - Ingested actors are `remote_peer`.
- **Binding:** `bind --agent` and session grants accept only `local` or `remote_self` memberships. A `remote_peer` agent returns `unknown_agent`.
- **Roster:** snapshot and roster rows for `remote_peer` carry their own attribution, the account and device IDs from the latest ingested attribution snapshot, with `unknown` labels unless a snapshot label exists. They never carry the profile's own identity.
- **Tests:** an ingested peer is not bindable, and it never appears with the local account ID.

**S4-R3. Barriers use server-observed state (F-026).**
- The journal cannot know about a revoked grant or membership on its own. The pause barriers evaluate the last server-observed state recorded in the journal: the profile status after `device_revoked` or a logout, and channel membership state recorded from a server refusal.
- A server refusal during replay also moves the row to `held_drafts` with the matching reason, in one journal transaction, and nothing is retried. The refusals are 401 `device_revoked`, 404 `not_found` or `membership_revoked` on the channel, and 409 `stale_generation`.
- A held draft is never marked `failed` silently.

**S4-R4. Consistent uncertain handling (F-026 with S4-R1).**
- After the command has returned, an `uncertain` or `queued` row is reconciled by the receipt lookup:
  - found → `accepted`;
  - 404 with `allow_queue = 1` → replay with the same operation ID, after the barriers;
  - 404 with `allow_queue = 0` → `failed` with result `not_committed`, never replayed.
- The same-command retry in S4-R1 applies to every send.

**S4-R5. Who answers (F-027).**
- `ack` and `answer` come only from a thread participant other than the requester. That is the root question's recipient when it has one, otherwise any active member other than the requester.
- The requester replies to a clarification with kind `clarification`, never `answer`.
- `answered` is derived only from an `answer` by a non-requester. A requester's reply can never mark their own thread answered.
- Update the kind table, the state derivation and the shared local/remote table test.

**S4-R6. Requester identity for resolution (F-027).**
- The requester is the root question's sender agent together with the account in its immutable attribution snapshot (`actor_account_id`).
- A `resolution` requires both the caller's agent and the caller's account to match.
- After an F-064 reassignment, the thread stays open for review; the new holder cannot resolve it (docs/system.md § Optional coordination: "A departing requester leaves an unresolved question for review").
- Test this after a reassignment.

**S4-R7. No encryption of message bodies in S04 (operator decision, 2026-12-22).**

- **Decision:** message bodies and subjects are not encrypted at rest. The operator said: "we dont need to encrypt the messages if we do then it must be optional".
- **Storage:** server schema 006 stores `subject` and `body` as plaintext columns in the owner-only server data directory. That directory is already protected by the 0700 check and `server.lock`, and the database is never copied to a synchronised folder.
- **Digest:** the idempotency digest stays the SHA-256 described in F-023.
- **Docs:** F-023 updates docs/system.md § Durable records, docs/digitalocean.md § Server data layout and docs/retention.md. They state that the server stores message content unencrypted, and that encryption at rest is an optional future feature that, if built, must be off by default and enabled per deployment. The current sentences that require per-channel encrypted payloads are replaced with that wording.
- **Schema:** no key file, no `channel_keys` table and no crypto code. Nothing in schema 006 may block adding optional encryption later; for example, column checks bound plaintext length only.
- **Superseded:** an earlier draft of this ruling, which built encryption in F-023, is withdrawn.

**S4-R8. Migration numbers.** These are fixed and must not be renumbered.

| Schema | Owner | Contents |
|---|---|---|
| Server 006 | F-023 | |
| Local 5 | F-023 | `outbox.remote_seq` |
| Local 6 | F-024 | `sync_cursors` and `memberships.origin` |
| Local 7 | F-026 | |

F-025 and F-027 have no migration.

**S4-R9. Deferred-command budget.** Every remote CLI command answered by a worker joins `client_read_timeout`: `send`, `reply`, `receipt`, `resolve`, `sync repair` when it contacts the server, and the queue commands that reconcile. Local channels keep answering synchronously.
