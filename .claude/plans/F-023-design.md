# F-023, Atomic publish and durable receipts

## Scope

S04 reliable remote messaging, size M. Depends on F-012 (local send, outbox and receipts), F-020 (`AuthContext`, tenancy) and F-064 (`agent_sessions`, the shared append helper, `channel_agent_names`). First story in the serial chain F-023 → F-024 → {F-025, F-026} → F-027.

Delivers server schema 006 (`messages`, `message_receipts`); `POST /v1/channels/{channel_id}/messages` with one atomic writer transaction; `GET /v1/operations/{operation_id}` receipt reconciliation; the client remote send/reply path that commits the outbox row before any network call; the in-command uncertain-send procedure of S4-R1 (receipt lookup, then at most two identical re-posts with the same `operation_id` and `message_id`, and exit 7 `uncertain_outcome`, introduced here); plaintext content storage with no crypto code (S4-R7); the deferred-command budget for `send`, `reply` and `receipt` (S4-R9); and the S03 gap closure — the profile worker creates and heartbeats a server agent session when a remote channel starts.

Affected paths: new `src/server/schema/006_messages.sql`, new `src/server/messages.rs`, new `src/server/routes/messages.rs`, `src/server/routes/mod.rs`, `src/server/migrate.rs`, `src/server/db.rs`, `src/server/http.rs`, `src/server/events.rs`, `src/server/sessions.rs`, `src/server/error.rs`; `src/client/http.rs`, `src/workers.rs`, `src/service.rs`, `src/messages.rs`, `src/bindings.rs`, `src/journal.rs`, new `src/schema_005.sql`, `src/domain.rs`, `src/cli.rs`; tests `tests/server_messages.rs` (new), `tests/server.rs`, `tests/service.rs`, `tests/journal_schema.rs`, `tests/session.rs`, `tests/attribution.rs`.

Explicitly outside: ordered catch-up and cursors (F-024), WebSocket hints (F-025), queue consent, expiry, held drafts and post-command uncertain display (F-026), kinds beyond question/answer and thread rules (F-027), uploads and attachments (F-028/F-029), archive/restore generation fencing (F-040), retention and purge (S07/S08), encryption at rest (S4-R7: an optional future feature, off by default and not built in S04), and native macOS/Windows evidence (F-065).

## Design

**Prior decisions.** docs/system.md § Publish and replay steps 1 and 3, § Durable records, § Agent attribution, § Remote transport and sign-in; docs/digitalocean.md § Proposed wire contract (`POST /v1/channels/{id}/messages`, `GET /v1/operations/{id}`), § Deployment boundary, § Server data layout; docs/agents.md § Portable command surface (persist the operation ID before the call; identical retry returns the same IDs; `receipt`; the exit-7 row this story introduces); docs/experience.md § Day-to-day controls ("Show queued, accepted, handled, answered and resolved separately"); docs/retention.md § Decide what qualifies ("Retain the minimal non-content receipts required for replay protection"). F-018 owns the single writer, `events` and contiguity; F-020 owns `AuthContext` and uniform 404s; F-021 owns `channel_agents`/`channel_memberships`; F-064 owns `agent_sessions`, `attribution_for` and caller-identity rejection. This story extends those contracts and re-runs F-064's message-attribution case (ruling R12).

**Server schema 006.** One transaction, `user_version = 6`, upgrade test from a real version-5 database, refusal of newer/unversioned/incomplete schemas unchanged.

```sql
CREATE TABLE messages (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    message_id TEXT NOT NULL CHECK(length(message_id) = 36),
    thread_id TEXT NOT NULL CHECK(length(thread_id) = 36),
    parent_id TEXT CHECK(parent_id IS NULL OR length(parent_id) = 36),
    sender_agent_id TEXT NOT NULL REFERENCES channel_agents(agent_id),
    recipient_agent_id TEXT REFERENCES channel_agents(agent_id),
    kind TEXT NOT NULL CHECK(kind IN ('question','clarification','ack','answer','resolution','status')),
    requires_response INTEGER NOT NULL CHECK(requires_response IN (0,1)),
    subject TEXT NOT NULL CHECK(length(subject) <= 512),
    body TEXT NOT NULL CHECK(length(body) <= 65536),
    created_at TEXT NOT NULL,
    PRIMARY KEY (channel_id, message_id),
    UNIQUE (channel_id, message_id, thread_id),
    CHECK ((parent_id IS NULL AND thread_id = message_id)
        OR (parent_id IS NOT NULL AND thread_id <> message_id)),
    FOREIGN KEY (channel_id, parent_id, thread_id)
        REFERENCES messages(channel_id, message_id, thread_id),
    FOREIGN KEY (channel_id, thread_id) REFERENCES messages(channel_id, message_id)
) STRICT;
CREATE TABLE message_receipts (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    sender_agent_id TEXT NOT NULL REFERENCES channel_agents(agent_id),
    operation_id TEXT NOT NULL CHECK(length(operation_id) = 36),
    digest TEXT NOT NULL CHECK(length(digest) = 64),
    message_id TEXT NOT NULL, seq INTEGER NOT NULL CHECK(seq >= 1),
    created_at TEXT NOT NULL,
    PRIMARY KEY (channel_id, sender_agent_id, operation_id),
    UNIQUE (channel_id, message_id),
    FOREIGN KEY (channel_id, message_id) REFERENCES messages(channel_id, message_id)
) STRICT;
```

The parent and thread foreign keys mirror local schema 1, so a reply can never reference another channel's parent and a thread root is always its own message. Bodies live in `messages`, never in `events.payload`, so S08 retention can retire content without rewriting an immutable event; F-024 joins the message row into the events feed. Triggers `messages_immutable_update` and `messages_immutable_delete` mirror F-018's events triggers; S07 purge and S08 retention must drop or recreate them under their own migration, exactly as they must for `events`. Receipts live for the channel lifetime (docs step 3) and die with the channel. `subject` and `body` are plaintext columns (S4-R7): the CHECKs bound plaintext length only, schema 006 adds no key file, no `channel_keys` table and no crypto code, and nothing here blocks optional encryption later.

**Local schema 5.** One transaction, `user_version = 5`, upgrade test from a real schema-4 journal, refusal of newer/unversioned/incomplete journals unchanged: `ALTER TABLE outbox ADD COLUMN remote_seq INTEGER;`. The server sequence is the only field the client learns after the commit; the receipt query joins `messages` when the event has arrived and reports the outbox state when it has not. No sidecar file, no server session persisted (sessions live in worker memory and are recreated after restart). S4-R8 fixes the numbers at server 006 and local 5; neither may be renumbered.

**Route.** `POST /v1/channels/{channel_id}/messages` is `Tenant` and appears in `ROUTES`. Body: `{message_id, operation_id, generation, session_id, kind, recipient?, reply_to?, subject?, body}`. `message_id` is the client-generated UUID of resolved decision 1 and the thread is derived server-side under resolved decision 2, so a caller `thread_id` is rejected. Bounds: body ≤ 65 536 bytes, subject ≤ 512 characters, all IDs UUIDs, `kind` in the six documented kinds (only question/answer accepted until F-027). Reject `sender`, `from`, `username`, `hostname`, `device_id`, `account_id`, `agent_id`, `agent_name`, `thread_id`, `org_id`, `role` with 400 `invalid_payload` before any lookup, matching F-064 ruling R12.

**Commit.** One `BEGIN IMMEDIATE` on the single writer, no network or file I/O inside. Re-read, in this order: the caller's active `org_memberships` row, the channel row scoped by `org_id` (uniform 404), the caller's active `channel_memberships` row and `channel_agents` assignment, the caller's open `agent_sessions` row for `(channel_id, agent_id, device_id, account_id)`, and the parent message for a reply. Then: channel `state='open'` (409 `channel_not_open`, resolved decision 5); `generation` match (409 `stale_generation`); session present and open (409 `session_closed`); recipient, when present, is an active membership and not the sender (400 `invalid_recipient`); parent is in this channel and its thread (400 `invalid_parent`). Insert the message row, append `message_published` through `events::append_in_transaction` with the `AttributionSnapshot` from `sessions::attribution_for`, and insert the receipt carrying the appended `seq`, all in the same transaction. A failed append rolls back the message and the receipt.

**Digest and replay.** The digest is SHA-256 over the NUL-separated validated fields `message_id`, `kind`, recipient agent ID, parent message ID, `subject`, `body`, mirroring `membership::operation_digest`; S4-R7 keeps this digest unchanged. Same `(channel_id, sender_agent_id, operation_id)` with the same digest returns `200 {message_id, seq, replayed: true}` and writes nothing, even after a generation change (docs step 3, resolved decision 4); a different digest returns 409 `operation_conflict` and writes nothing. The receipt lookup, not a generation comparison, is what answers the in-command retry in S4-R1, so this rule must hold on both the remote and the local path.

**Receipt route.** `GET /v1/operations/{operation_id}` is `Tenant` and returns only the submitting agent's receipt: `{operation_id, channel_id, message_id, seq, created_at}`. Another account, agent or organisation gets the uniform 404. It reads through the read-only WAL connection, is fetched by the worker through `WorkerRequest::FetchOperation`, and F-026 uses it to reconcile an uncertain send.

**Uncertain sends inside the command (S4-R1).** When a publish ends in a transport error after the request may have been sent, the worker first reads `GET /v1/operations/{operation_id}`. A found receipt marks the row `accepted` with its `seq` and the command returns the original `message_id` and `seq`. On 404 the worker re-posts the identical request with the same `operation_id` and `message_id`, at most twice, with short jittered backoff, and the whole procedure stays inside the deferred `client_read_timeout` budget (S4-R9). When the attempts run out the row stays `uncertain` and the command exits 7 `uncertain_outcome`. This is not queueing: it happens while the operator waits. After the command returns, F-026 owns all later reconciliation and replay. Exit 7 is introduced here, not in F-026, with its row in docs/agents.md § Portable command surface.

**Client.** `messages::send_remote`/`reply_remote` commit in one journal transaction: the existing validation, the outbox row with `state='queued'`, the client `message_id`, `operation_id`, digest, `generation` and `remote_seq NULL`, and nothing else — no message row yet, because it is only real once the server commits. Then the service thread submits `WorkerRequest::PublishMessage`. The worker ensures a session (`POST /v1/sessions`, cached per channel+agent, heartbeat when older than 30 s), POSTs the message with that `session_id`, and reports `{message_id, seq, replayed}`. Success marks the outbox `accepted` with `remote_seq`; a transport timeout or a dropped response marks it `uncertain`, never `failed`, and the worker then runs the S4-R1 receipt-lookup-and-retry procedure before reporting. F-026 owns everything after the command returns. `receipt_for_operation` becomes a `LEFT JOIN` so an unconfirmed remote send still reports its outbox state instead of `unknown_receipt`.

**Sessions on channel start.** `channel_start` stays a local journal update answered within the 2 s budget. When the channel has a profile, the daemon submits a background `StartSession` job (the `background_reconcile` pattern) and `channel_stop` submits `EndSession`; a tick in `daemon_loop` heartbeats each running remote channel every 30 s so the roster stays `active`. A 401, locked store or failed refresh pauses only that profile (F-022). `send`, `reply` and `receipt` join `client_read_timeout` as deferred commands (S4-R9), and the S4-R1 retries stay inside that budget; local sends still return in milliseconds because the daemon answers them synchronously.

**Errors and exit codes.** 400 `invalid_payload`/`invalid_recipient`/`invalid_parent`/`message_too_large`; 401 `invalid_token`/`device_revoked`; 403 `forbidden`; 404 `not_found`; 409 `stale_generation` (6), `operation_conflict` (6), `channel_not_open` (2), `session_closed` (5); 413 `payload_too_large` (2); 503 `queue_full` (4); exit 7 `uncertain_outcome` for an exhausted in-command retry. Add `invalid_recipient`, `invalid_parent`, `message_too_large`, `channel_not_open`, `session_closed` and `uncertain_outcome` to `domain::ErrorBody::exit_code` and `cli::service_exit_code` where missing, with unit tests.

**Failure and recovery.** No message without its event and receipt, and no head advance without the event; a failed commit returns 503 and writes nothing. Server restart keeps committed messages and receipts. Migrations are forward-only: back up `server.sqlite3` before applying 006 (docs/digitalocean.md § Backup and restore runbook); rollback is restore-from-backup plus the previous binary, never an `UPDATE`. Client crash between the outbox commit and the POST is repaired by replaying the same operation ID; crash after the POST is repaired by `GET /v1/operations/{id}`. A dropped response inside a running command follows the same order: receipt lookup, then at most two identical re-posts (S4-R1).

**Platform matrix.** Same as S03. Server is Linux-pilot and compiles and unit-tests on all three operating systems in CI. No environment-gated test hooks (ruling R1): `Clock` and `RemoteApi` are injected, and the real-binary tests use synthetic accounts, devices and an in-test OIDC issuer. Native client evidence is Linux now; macOS and Windows are static Clippy only and tracked in F-065.

## Tests

**Acceptance demonstration.** "Drop the first response, then show the second attempt or the receipt lookup returns the original `message_id` and `seq`." Run a real `postquay serve` behind an in-test TCP proxy that forwards the POST and drops the response; the worker reads `GET /v1/operations/{id}` and, when it 404s, re-posts the identical request with the same `operation_id` and `message_id`, and the server returns the original IDs with `replayed: true`. A second variant drops the first response but lets the receipt lookup succeed, and the row becomes `accepted` with the original `seq`. Assert one `messages` row, one `message_published` event, one receipt, one inbox entry. "Return the same ID for the same bytes and reject mismatched content": a byte-identical replay returns 200, and a changed body returns 409 `operation_conflict` with no second row. Re-run F-064's message case through the same append helper and assert the seven actor columns are copied at commit and survive a later rename and reassignment.

- In-process writer tests under `src/server/messages.rs`: membership recheck, generation mismatch, archived channel, closed session, cross-tenant 404 parity, invalid recipient and parent, digest conflict, receipt replay after a generation change, and a failed append leaving no message or receipt.
- Uncertain-send budget: a 404 receipt lookup re-posts the identical request, a found receipt marks `accepted` without a POST, two exhausted attempts leave the row `uncertain` with exit 7, and no third POST or new operation ID is ever produced.
- Migration test from a real version-5 database: `user_version = 6`, objects present, a failed migration leaves 5 intact, and reopening refuses an incomplete 6 and a newer version. Extend `tests/server.rs` readiness to `schema_version: 6`.
- `tests/server_messages.rs` against the real binary: create, publish, replay, conflict, receipt lookup by a second account (404), and a refusal for a fixture channel set to `archived` before start.
- Client: `tests/service.rs` with an injected `RemoteApi` that commits then fails; `tests/journal_schema.rs` upgrade from a real schema-4 journal to 5; `tests/session.rs` proves a remote `agent send` now defers and that a local send is unchanged; `tests/attribution.rs` proves the client session exists and appears in the roster.
- Request-body cap: update `tests/server.rs::serve_enforces_the_request_body_limit` to the 128 KiB cap of resolved decision 3 and add a maximal-message acceptance case.
- Plaintext storage: schema 006 contains no key file, `channel_keys` table or crypto module, and the migration test proves the plaintext columns accept a maximal body and subject.
- Privacy sweep: no body, subject, token or label in logs, diagnostics or the database's `events` payloads.
- Run focused `cargo test --locked`, Clippy/build on all three targets and `python3 scripts/verify.py`.

## Risks

Attribution must be derived only from committed rows, never from the payload or the fetching client; the session check must prove the session belongs to the caller's device and agent, or a device could publish as another agent. The generation check must be inside the transaction, not a pre-read. A receipt without its message or an event without its receipt would break replay and deduplication, so all three commit together. Raising the request-body cap weakens a documented limit; keep the cap bounded and test 413. Under S4-R7 the server stores plaintext bodies and subjects, so the plan must not claim encrypted storage; the docs must say so plainly, and schema 006 must not make later optional encryption harder. The in-command retry must stay bounded at two identical attempts inside the deferred budget, or a flapping server could loop a command; it must reuse `operation_id` and `message_id`, or a duplicate message appears. Migration order is fixed at server 006 and local 5 (S4-R8); do not renumber. Old clients keep failing `unsupported` for remote send until they upgrade; the protocol stays version 1 and the commands are additive. Local-only sends must keep their existing single-transaction behaviour and exit codes.

**Open decisions.** None.

**Resolution record.** 1 client `message_id` — accepted in the S04 accepted-decisions table; 2 server-derived `thread_id` with a caller `thread_id` rejected — accepted there; 3 request cap 128 KiB with body ≤ 64 KiB and subject ≤ 512 — accepted there; 4 a same-digest replay returns the receipt after a generation change on both the remote and local paths — accepted there, and S4-R1 confirms the receipt lookup must answer the in-command retry; 5 409 `channel_not_open` — accepted there; 6 encryption at rest — Resolved by S4-R7 (plaintext in S04; any future encryption is optional and off by default).

## Documentation

Update docs/system.md § Publish and replay (steps 1 and 3 as implemented), § Durable records (server schema 006, `messages` and `message_receipts`, receipts for the channel lifetime, and that the server stores message content unencrypted, with encryption at rest an optional future feature, off by default and enabled per deployment under S4-R7), § Agent attribution (the client session is created and heartbeated by the profile worker) and § Remote transport and sign-in (remote send/reply no longer `unsupported`; the deferred command list). Update docs/digitalocean.md § Proposed wire contract with the exact `POST /v1/channels/{id}/messages` body, the receipt route and error codes, § Server data layout with schema 6 and the same plaintext/optional-encryption wording, and § Deployment boundary with the request-body cap. Update docs/agents.md § Portable command surface and § Operator workflow with `message_id`, replay, the S4-R1 in-command retry, `receipt` reconciliation, the deferred budget for `send`/`reply`/`receipt` (S4-R9) and the new exit-7 `uncertain_outcome` row. Update docs/experience.md § Day-to-day controls with the remote send states. Update docs/retention.md § Decide what qualifies to state that receipts are content-free and survive until purge, and that content is stored unencrypted under S4-R7. Update `README.md` and `postquay --help`, record measured evidence in `docs/sprints/as-built/S04/F-023.md`, and state that macOS and Windows native evidence is deferred to F-065. Do not change ledger status here.
