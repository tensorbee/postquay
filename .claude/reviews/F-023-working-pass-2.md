# F-023 working review, pass 2 (coordinator)

Reviewer: Claude (coordinator). Reviewed: uncommitted working tree on sprint/s04 over ac545cc (DeepSeek pass 1), including the new src/server/messages.rs, src/server/routes/messages.rs, src/server/schema/006_messages.sql, src/schema_005.sql and tests/server_messages.rs, and the changes to src/workers.rs, src/service.rs, src/cli.rs and the docs.

## Scope

- The F-023 acceptance text and the approved plan .claude/plans/F-023-design.md.
- Rulings S4-R1, S4-R7, S4-R8 and S4-R9.
- The full diff, concentrating on the server commit transaction, the worker's handling of uncertain sends, the service's outbox state transitions and the documentation wording.

## Sound

- Schema 006 matches the plan:
  - plaintext columns, with CHECKs that bound length only;
  - the parent and thread foreign keys;
  - the immutability triggers;
  - receipts keyed on (channel, sender agent, operation).
- The publish transaction re-reads, at commit time, the organisation membership, the channel scoped to the organisation, the session (checking account, device and organisation), the agent assignment and the channel membership. It then commits the message, the event and the receipt together.
- The event payload carries IDs only, never the subject or body.
- Identity fields supplied by the caller are rejected by the route.
- `send`, `reply` and `receipt` are in `client_read_timeout` (S4-R9).
- Exit 7 `uncertain_outcome` is mapped and tested.
- Local sends keep their synchronous single-transaction path.
- The `channel start|stop` local answer is not delayed by the session job.

## Findings

### High 1: an outcome that may have committed is recorded as `failed`

Once the first POST may have reached the server, the row is only safe as `accepted` (with the committed IDs) or `uncertain`. Today, in `workers::reconcile_publish` the following all return `Err(failure)`:
- a non-`Unavailable` error from `fetch_operation` (for example a 401 whose refresh fails, a locked store, a 5xx or an invalid response);
- the same kinds of error from either re-post.

`service::resolve_deferred` (the `DeferredKind::Publish` arm) then marks the row `failed`. A message that committed on the first POST is then reported as failed, and F-026 will never reconcile it.

Fix:
- After the first POST has been attempted with a transport error, any outcome that is not definitive must return `WorkerFailure::Uncertain`. A definitive outcome is a 2xx, or a server refusal with an error code.
- In the first POST itself, treat a 5xx response that has no parseable server `error.code` (for example a 502 or 504 from a proxy) as a transport error and enter the S4-R1 procedure. Keep the documented 503 `queue_full`, which means not committed, as a refusal.
- Make `WorkerOutcome::Panicked` on a publish return `uncertain_outcome` (exit 7), not `reauth_required`.
- Add worker unit tests for each case: a lookup that returns a 401 with a failed refresh, a lookup that returns a 500, and a re-post that returns a 502. Each must leave the row `uncertain` and exit 7.

### High 2: a same-digest replay is refused after a recipient or parent change

`server::messages::publish` resolves the recipient name to an agent ID, applies the parent rules, and computes the digest from that resolved ID, all before it looks up the receipt.

A replay is refused instead of returning the original receipt if, after the first commit:
- the recipient was renamed (F-064 rename retires the name);
- the recipient left;
- the recipient was reassigned;
- or the parent's recipient changed.

In each case the replay gets `invalid_recipient` or `invalid_parent`, or the resolved agent differs and it gets `operation_conflict`. That breaks the S4-R1 retry and the plan's rule that a same-digest replay returns the receipt.

Fix:
- Compute the digest over the request fields exactly as submitted: `message_id`, `kind`, the recipient name as sent or empty, `reply_to` or empty, `subject`, `body`.
- Look up the receipt by (channel, sender agent, operation_id) as soon as the sender is authorised, meaning after the organisation membership, channel, session, agent and membership checks. Do this before resolving the recipient or the parent, and before the generation and state checks.
- Keep the client and server digest definitions in step if the client computes one for the remote path.
- Add in-process tests:
  - publish a question to a named recipient;
  - rename that recipient, then replay, and expect the original receipt with `replayed: true`;
  - after that rename, a changed body gives `operation_conflict`;
  - publish an answer, then replay it after the parent's thread state changes, and expect the original receipt.

### Medium 3: a cached session closed on the server fails every send until the next heartbeat

`ensure_session` returns a cached session for up to 30 s without contacting the server. If the server ended it meanwhile, the publish returns 409 `session_closed` and the command fails. The server ends a session on reassignment, on revocation, or when a racing `channel_stop` job ended it. The cache is also keyed by channel only, so two local agents of one profile in the same remote channel keep replacing each other's session, and the replaced session is never ended.

Fix:
- On a 409 `session_closed` from the publish, drop the cached entry, create one fresh session and re-post the identical body once, with the same `operation_id` and `message_id`.
- Key `SessionCache` by (remote channel, agent), and end a replaced session before dropping it.
- Add a unit test for a cached session that the server reports closed.

### Medium 4: the docs still require encrypted payloads, and the schema 6 summary is wrong

S4-R7 requires replacing the sentences that require encryption. docs/system.md line 75 (§ Durable records) still says "store payloads and attachments encrypted with per-channel data keys wrapped by the OS credential store".

None of these three docs carries the required wording:
- docs/system.md § Durable records;
- docs/digitalocean.md § Server data layout;
- docs/retention.md.

Fix:
- Replace the line 75 sentence, and state in each of the three docs that the server stores message content unencrypted, and that encryption at rest is an optional future feature that, if built, is off by default and enabled per deployment.
- Keep the sentence about protecting the directory, WAL and backups, and add an attachment note.
- Correct the schema 6 summary in docs/digitalocean.md (the `Server schema 6 ([src/server/schema/006_messages.sql]…)` sentence). It lists `actor_*` columns in `messages` that do not exist, and it omits `sender_agent_id` and `digest` from `message_receipts`. Describe the tables as built.

### Medium 5: the acceptance demonstration is simulated, not real

The acceptance text and the plan's Tests section require a real `postquay serve` behind an in-test TCP proxy that forwards the POST and drops the response. Pass 1 substituted injected transport errors, which only prove the worker logic.

Fix: add this proxy to tests/server_messages.rs, or to tests/support, using std `TcpListener` and `TcpStream` threads.
- It forwards every request.
- For the first `POST /v1/channels/*/messages` it reads the upstream response fully, then closes the client socket without writing it.
- Drive the real daemon or worker path against it, through a profile whose origin is the proxy. If driving the daemon is impractical, drive the real `client::http` `RemoteApi` together with `workers::publish_message`.
- Variant A: the receipt lookup finds the receipt. Variant B: the server state forces a 404 on the receipt lookup so that a re-post happens. If B cannot be arranged with a real server because the first POST always commits, drop the request before forwarding it instead; the re-post then commits and a later re-post returns `replayed: true`.
- Assert exactly one `messages` row, one `message_published` event and one receipt, and that the original `message_id` and `seq` are returned.
- Use only synthetic data, and add no environment test hooks.

### Low 6: the heartbeat cadence can let the roster flap to `stale`

The daemon tick fires every 30 s and the worker renews only when the session is at least 30 s old, so a renewal can slip to about 60 s. That is the edge of the `active` window (≤60 s). Fix: renew when the session is at least 20 s old, keeping the 30 s tick, and test the threshold constant.

### Low 7: invalid synthetic UUIDs in the worker unit tests

The worker unit tests use IDs such as `...0000000000m1`, `o1` and `s1`, which are not valid UUIDs. Use valid hex.

### Low 8: the check order differs from the plan

The plan says `channel_not_open` is checked before `stale_generation` for a new message. Swap the two checks and add a test for an archived channel at a stale generation.

### Note: the receipt route is scoped by account

`receipt` is scoped by organisation and account, not by agent, because the token identifies an account and device. That is acceptable. State it in docs/digitalocean.md beside the receipt route, and do not change the code.

## Verdict

Verdict: changes requested
