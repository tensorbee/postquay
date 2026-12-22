# F-026, Offline journal and uncertain sends

## Scope

S04 reliable remote messaging, size M. Depends on F-023 (outbox commit, receipts, `GET /v1/operations/{id}`, the S4-R1 in-command retry and exit 7) and F-024 (ingest and cursor). Runs after F-024, in parallel with F-025; F-027 builds on the states defined here.

Delivers: explicit per-send queue consent (`allow_queue`); queued expiry; reconciliation of queued and uncertain rows against the server receipt on reconnect, on profile resume and on daemon start under S4-R4; pause barriers driven by server-observed state under S4-R3, which hold queued writes as drafts on a revoked grant or membership, a logged-out profile or a stale generation and never retry a refused row; operator commands to inspect, discard and resubmit held drafts, with the reconciling ones inside the deferred budget of S4-R9; and uncertain outcomes visible in CLI JSON, exit codes and the TUI until reconciled. Exit 7 is introduced by F-023, not here.

Affected paths: `src/journal.rs`, new `src/schema_007.sql`, `src/messages.rs`, `src/service.rs`, `src/workers.rs`, `src/profiles.rs`, `src/bindings.rs`, `src/cli.rs`, `src/domain.rs`, `src/snapshot.rs`, `src/tui.rs`, `src/ui.rs`; tests `tests/queue.rs` (new), `tests/service.rs`, `tests/journal_schema.rs`, `tests/tui.rs`, `tests/session.rs`.

Explicitly outside: WebSocket hints and polling (F-025), thread kinds and resolution (F-027), file staging and upload resumption (F-028/F-029), claims and leases (F-033), archive/restore fencing and purge (F-040/F-041), retention of held drafts (S08), server migrations (S4-R8 assigns them elsewhere), and native macOS/Windows evidence (F-065).

## Design

**Prior decisions.** docs/system.md § Publish and replay step 3 ("A transport timeout means uncertain, never assume failure"), § Agent handling ("If the outcome is uncertain, hold for review"), § Remote transport and sign-in (a 401 pauses only its profile; deferred commands and background outcomes); docs/experience.md § Day-to-day controls ("A running but disconnected channel can accept explicitly authorised, expiring queued work. The default agent send requires connectivity"; "Show queued, accepted, handled, answered and resolved separately"; "Check uncertain IDs on the next start before retransmitting") and § Terminal specification (an activity view filters failed transfers, expired logins and held drafts); docs/agents.md § Portable command surface (the send example carries `"allow_queue": false`; message mutations return queued, accepted or uncertain; exit 7 is an uncertain outcome; "Retry identical requests only after checking the receipt"); docs/removal.md § Production procedure step 8 ("Quarantine unsent material outside the sync queue for authorised disposition") and step 1 (block detach with pending work until the operator keeps it in a held queue); docs/retention.md § Decide what qualifies (never trim drafts, queued or uncertain operations). F-012 owns the outbox and its `queued|accepted|uncertain|failed` states; F-023 owns the remote commit, receipt, in-command retry and exit 7; F-024 owns the cursor.

**Local schema 7.** One transaction, `user_version = 7`, upgrade test from a real schema-6 journal, refusal of newer/unversioned/incomplete journals unchanged. S4-R8 fixes this at local 7, after F-024's 6; do not renumber.

```sql
ALTER TABLE outbox ADD COLUMN allow_queue INTEGER NOT NULL DEFAULT 0
    CHECK(allow_queue IN (0,1));
ALTER TABLE outbox ADD COLUMN queued_at TEXT;
ALTER TABLE outbox ADD COLUMN uncertain_since TEXT;
CREATE TABLE held_drafts (
    channel_id TEXT NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
    sender_agent_id TEXT NOT NULL,
    operation_id TEXT NOT NULL CHECK(length(operation_id) = 36),
    message_id TEXT NOT NULL CHECK(length(message_id) = 36),
    generation INTEGER NOT NULL CHECK(generation >= 1),
    digest TEXT NOT NULL, payload TEXT NOT NULL,
    reason TEXT NOT NULL CHECK(reason IN
        ('stale_generation','grant_revoked','membership_revoked','profile_logged_out')),
    held_at TEXT NOT NULL,
    PRIMARY KEY (channel_id, sender_agent_id, operation_id)
) STRICT;
CREATE INDEX held_drafts_by_channel ON held_drafts(channel_id, held_at);
```

A held draft leaves the outbox in the same transaction, so the sync queue never replays it and receipts stay unambiguous (resolved decision 1). `payload` is the validated JSON of the send (kind, recipient, parent, subject, body, `requires_response`), never a secret. The four reason values cover exactly the S4-R3 refusals.

**Consent.** `agent send` and `agent reply` accept `allow_queue` (default `false`), as in docs/agents.md § Portable command surface. Every send first gets F-023's S4-R1 same-command retry, so a row becomes `uncertain` only after the receipt lookup and the two identical attempts are exhausted. With `allow_queue=false` and a profile already known `offline`, `reauth_required` or `locked`, the command fails before any write with retryable `remote_unavailable` (exit 4) whose description names `allow_queue`; with a connected profile it commits and sends exactly as F-023, and a lost response leaves the row `uncertain` for receipt reconciliation only — a 404 there becomes `failed` with result `not_committed`, never an automatic replay (S4-R4), so nothing is silently queued. With `allow_queue: true` the daemon commits the outbox row as `queued` with `allow_queue=1`, `queued_at` and `expires_at = now + QUEUE_EXPIRY` (24 h; resolved decision 3) before any network call, and reports `state: "queued"` with exit 0; a 404 during reconciliation then replays the same operation ID after the barriers. There is no silent queueing: the flag is per send, and no binding-level default is added (resolved decision 2).

**Uncertain.** When the worker reports a transport timeout or a dropped response after a POST, the row becomes `uncertain` with `uncertain_since`; it is never `failed`. A message mutation that ends uncertain returns exit 7 `uncertain_outcome` — introduced by F-023 under S4-R1 and reused here — and JSON `{state:"uncertain", operation_id, message_id, remote_seq:null, uncertain_since}`. `agent receipt OPERATION_ID` is a read and exits 0 with the same `state`, so a caller distinguishes a successful read from a mutation whose outcome is unknown (resolved decision 4, now satisfied by S4-R1).

**Reconciliation (S4-R4).** On daemon start after readiness, on profile reconnection, on a successful re-login and before replaying any queued row, the service submits `WorkerRequest::FetchOperation` for each `uncertain` or `queued` row (F-023's `GET /v1/operations/{id}`), then applies the ruling exactly:

- receipt found → `accepted`, recording `remote_seq`;
- 404 with `allow_queue = 1` → replay with the same `operation_id` and `message_id`, after the pause barriers;
- 404 with `allow_queue = 0` → `failed` with result `not_committed`, never replayed;
- a documented rejection → `failed` with its reason.

Reconciliation never runs before the readiness line and never blocks startup (F-022). It is bounded per profile and idempotent across restarts, so a second pass finds the same receipt or the same 404 and changes nothing.

**Pause barriers (S4-R3).** The journal cannot know about a revoked grant or membership on its own, so barriers evaluate the last server-observed state recorded in the journal: the profile status after `device_revoked` or a logout, and the channel membership state recorded from a server refusal. The generation barrier uses the channel generation last observed from a server response (a hint, page or refusal), never a locally guessed value. Before replay, in one journal transaction: a profile whose recorded status is `logged_out` → `profile_logged_out`; a channel membership recorded as revoked → `membership_revoked`; a device grant recorded as revoked → `grant_revoked`; a generation mismatch → `stale_generation`. A server refusal during replay moves the row to `held_drafts` with the matching reason in one journal transaction and nothing is retried: 401 `device_revoked` → `grant_revoked`; 404 `not_found` or `membership_revoked` on the channel → `membership_revoked`; 409 `stale_generation` → `stale_generation`. A failed barrier or a refusal appends no event and moves the row to `held_drafts`; a held draft is never marked `failed` silently. A `reauth_required` or `locked` profile is not a barrier: replay simply waits until re-login resumes the worker, because the work is still valid. A barrier never widens scope and never picks another channel. A stale generation is a hold, not a failure: the operator decides whether the old message still makes sense (resolved decision 7).

**Operator surface.** `postquay queue list [--channel NAME] [--profile NAME] --json` returns `{queued, uncertain, held}` with `operation_id`, `message_id`, `channel_id`, `state`, `queued_at`, `expires_at`, `uncertain_since`, `remote_seq`, `reason` and age; it never returns bodies. `postquay queue discard OPERATION_ID --json` removes a held draft (or a queued row) with full-ID confirmation and no remote call. `postquay queue resubmit OPERATION_ID --json` revalidates the last server-observed generation, membership and grant, generates a new operation ID, commits a fresh outbox row from the stored payload and reports `queued`; it refuses with the same barrier reason if the draft is still blocked (resolved decision 6). All three are operator-only, outside approved agent sessions. A queue command that contacts the server — a resubmit that reconciles first, or a reconciliation triggered from the queue surface — joins `client_read_timeout` (S4-R9); local reads keep the fast IPC timeout.

**TUI.** Each channel row gains `queued`, `uncertain` and `held` counts and the age of the oldest waiting item; an uncertain outcome keeps the existing mutation gate closed until a snapshot requested after the outcome reconciles state (docs/experience.md § Day-to-day controls). Held drafts appear in the channel detail with their reason and full IDs before any confirmation. Labels are sanitised and capped; `NO_COLOR`, 80×24 and 60×16 behaviour are unchanged.

**Expiry.** A queued row past `expires_at` becomes `failed` with result `queue_expired` and is never published late; `queue list` shows it, and a `queue resubmit` attempt on it returns exit 4 `queue_expired` with "resubmit with a new operation". Expiry is evaluated on start, on reconnect and on the queue commands, not by a background timer that could race a send.

**Errors and exit codes.** 400 `invalid_payload` for a malformed `allow_queue`; 401 `reauth_required`/`device_revoked`; 403 `forbidden`; 409 `stale_generation` (6) and `operation_conflict` (6); 410 is not used here; exit 7 `uncertain_outcome` (introduced by F-023, reused unchanged); exit 4 `queue_expired` and `remote_unavailable`; exit 5 `grant_revoked`, `membership_revoked` and `profile_logged_out` from a barrier. Add `queue_expired` (4) and `profile_logged_out` (5) to `domain::ErrorBody::exit_code` and `cli::service_exit_code`, with unit tests; do not re-add `uncertain_outcome`, which F-023 already maps.

**Failure and recovery.** A crash between the outbox commit and the POST replays the same operation ID; a crash after the POST reconciles through the receipt; a crash while moving a row to `held_drafts` is atomic. Server restart changes nothing. Migrations are forward-only; back up the journal before 7 and roll back by restoring it and running the previous binary. Held drafts survive a service restart and a channel stop; they are never silently discarded, never turned into `failed` without a reason, and detach with pending work requires an explicit decision (docs/removal.md step 1).

**Platform matrix.** Same as S03. Journal, barrier and queue tests run on all three operating systems; the daemon-kill acceptance is native Linux now, with macOS and Windows in F-065. No environment-gated hooks (ruling R1): clock, transport and expiry are injected.

## Tests

**Acceptance demonstration.** "Stop during a send. A stale generation or revoked grant cannot replay a queued write. Unknown outcomes remain visible." With a real `postquay serve` behind a proxy that commits the POST and stalls the response, `agent send --stdin` with `allow_queue: true` commits the outbox row, and the daemon is `SIGKILL`ed mid-send. After restart the row reads `uncertain` (the mutation exited 7 from F-023's in-command path; `agent receipt` and `queue list` report `state: uncertain`), reconciliation finds the receipt and marks it `accepted`, and the inbox shows exactly one message. A second run kills the daemon before the POST: reconciliation returns 404, the consented row replays with the same operation ID and commits once, while a non-consented row is marked `failed` with `not_committed` and never replays. Separately, record a device revocation and a channel generation change as server refusals, then attempt replay: each row is held with `grant_revoked` or `stale_generation` in one transaction, nothing is published, no retry follows, and `queue list` shows the drafts.

- Local schema 7: upgrade from a real schema-6 journal, reopen twice, refuse schema 8, unversioned nonempty and incomplete v7, a failed migration leaves 6 intact, and the `held_drafts` CHECK accepts exactly the four S4-R3 reasons.
- Consent and budget: default refusal with no write, `allow_queue: true` commits `queued` before the network call, and a queue command that reconciles waits under `client_read_timeout` (S4-R9) while a local `queue list` keeps the fast timeout.
- Reconciliation (S4-R4): found receipt → `accepted` with `remote_seq`; 404 with `allow_queue = 1` → one replay with the same `operation_id` and `message_id`; 404 with `allow_queue = 0` → `failed` with `not_committed` and no POST; a second pass changes nothing.
- Barriers (S4-R3): a logged-out profile, recorded revoked grant and recorded revoked membership each hold in one transaction; a 401 `device_revoked` refusal during replay holds as `grant_revoked`, a 404 `not_found`/`membership_revoked` holds as `membership_revoked`, and a 409 `stale_generation` holds as `stale_generation`; nothing is retried, and no held draft is ever `failed`.
- `tests/queue.rs`: the kill-during-send and kill-before-send paths against the real binary, reconciliation idempotence across restarts, and `queue discard`/`resubmit` with a new operation ID.
- CLI and JSON: `state: queued|accepted|uncertain|failed`, exit 0/7/4, `not_committed` visible in JSON, `queue list` never returns bodies, and a full-ID requirement for discard and resubmit.
- TUI TestBackend: queued, uncertain and held counts, oldest age, reason display, mutation gate until reconciled, and 80×24/`NO_COLOR`.
- Privacy sweep: held payloads, bodies and subjects never appear in logs, diagnostics or queue listings.
- Run focused `cargo test --locked`, Clippy/build on all three targets and `python3 scripts/verify.py`.

## Risks

Silent queueing would publish work the operator never authorised, so consent must be explicit and default-off. An uncertain row must never be retried blindly: the receipt is checked first, and a replay always reuses the same operation ID. A barrier that widens scope or drops a draft would lose work; it must hold, record the reason and change nothing else. Under S4-R3 a barrier must read server-observed state only — a locally inferred revocation can be stale, and a replay refused by the server must be held in the same transaction rather than retried or silently failed. Expiry must not race an in-flight send. The outbox state machine already allows `queued|accepted|uncertain|failed`, so the migration must not weaken it; held drafts live in their own table precisely to avoid a CHECK rebuild. Reconciliation runs only after readiness, or an unreachable server delays startup (F-022). Exit 7 is introduced by F-023 (S4-R1) and reused here; it must not be folded into 4 or redefined as a new code. Local-only sends and receipts must keep their existing behaviour. Migration order is local 7 after 6 (S4-R8); do not renumber.

**Open decisions.** None.

**Resolution record.** 1 separate `held_drafts` table — accepted in the S04 accepted-decisions table; 2 per-send consent, default `false` — accepted there; 3 24-hour expiry with no background timer — accepted there; 4 uncertain exit code 7 — accepted there, but S4-R1 settles the provenance: exit 7 is introduced in F-023 and F-026 reuses it (Resolved by S4-R1); 5 retryable `remote_unavailable` for an offline send without consent — accepted there; 6 resubmit reuses the stored payload with a fresh operation ID — accepted there; 7 hold on a stale generation, never auto-rebase — accepted there and confirmed by S4-R3 (Resolved by S4-R3).

## Documentation

Update docs/system.md § Publish and replay step 3 and § Agent handling with `allow_queue`, queue expiry, the S4-R4 receipt reconciliation, and the S4-R3 rule that pause barriers use server-observed state and that a server refusal during replay holds the draft in one transaction. Update docs/agents.md § Portable command surface with `allow_queue` semantics, the deferred budget for reconciling queue commands (S4-R9), the `queue list|discard|resubmit` commands, exit 7 (as introduced by F-023) and the barrier exit codes, and § Operator workflow with the queue commands. Update docs/experience.md § Day-to-day controls and § Terminal specification with the queued/uncertain/held display, the mutation gate and the activity view wording. Update docs/removal.md § Production procedure step 1 and step 8 with the held-draft decision at detach and the quarantine wording. Update docs/retention.md § Decide what qualifies to name held drafts, queued and uncertain rows as never trimmed, and that a held draft is never silently failed. Update `README.md` and `postquay --help`, record evidence in `docs/sprints/as-built/S04/F-026.md`, and state that macOS and Windows native evidence is deferred to F-065. Do not change ledger status here.
