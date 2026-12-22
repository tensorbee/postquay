# F-024 working review, pass 2 (coordinator)

Reviewer: Claude (coordinator). Reviewed: uncommitted working tree on sprint/s04 over 68ec8cb (DeepSeek pass 1), including src/sync.rs, src/server/sync.rs, src/schema_006.sql, tests/sync.rs and tests/server_sync.rs, and the changes to src/service.rs, src/workers.rs, src/client/http.rs, src/bindings.rs and src/snapshot.rs.

## Scope

- The F-024 acceptance text and the approved plan .claude/plans/F-024-design.md.
- Rulings S4-R2, S4-R8 and S4-R9.
- The full diff, concentrating on the page and response size bounds, ingest contiguity, snapshot repair, retry behaviour and peer attribution.

## Sound

- Local schema 6 matches the plan:
  - `memberships.origin`, with its CHECK and the `remote_self` backfill;
  - `sync_cursors` keyed by (channel, device).
- Bindings and session grants refuse a `remote_peer` membership with `unknown_agent`.
- Ingest writes peers as `remote_peer`, and never rewrites the profile's own `remote_self` agents.
- The events route is exclusive, clamps to `visible_from_seq`, and returns `next_after_seq`, `head_seq`, `generation` and `has_more`.
- A reply whose root predates the caller's join is stored as an event only.
- Pages are ingested on the service thread in one transaction.
- A per-channel plan epoch stops a stale page from overwriting a repaired cursor.
- `cursor_expired` maps to exit 4, and the retained floor is injected.

## Findings

### High 1: a page over 64 KiB is rejected by the client, and the channel then stalls permanently

`client::http::MAX_RESPONSE_BYTES` is 64 KiB, and `read_body` rejects anything larger as `InvalidResponse`. The server allows up to 256 KiB of joined subject and body per page, and F-023 accepts a single 64 KiB body. A page also escapes control characters as JSON, so a body of `\u0000`-style characters grows by up to 6x.

Any page over 64 KiB therefore fails on every fetch, and the cursor never advances. This happens with one maximal message, or about ten 6 KiB messages. A channel that holds one large message stops syncing permanently.

Fix:
- Give the events and snapshot routes their own client response cap, for example 1 MiB, and keep 64 KiB for every other route.
- Make the server bound the serialized JSON size of a page, rather than the raw content bytes, to a budget below that cap (for example 512 KiB). Always include at least one event, so that a single maximal message always fits: its worst-case escaped size must stay under the client cap. Keep the 100-row bound.
- Add tests through the real `serve` and the real `client::http`:
  - a page holding one maximal 65 536-byte body made of characters that need escaping;
  - a channel of many medium messages that spans several pages.
  Each must ingest completely.

### High 2: a snapshot refused with 409 loops without backoff

`sync::plan` sends the local `channels.generation` on every snapshot page. If the server's generation has moved on, `snapshot_page` returns 409 `stale_generation`. `apply_snapshot_page` then calls `require_snapshot` and `continue_with`, the next plan sends the same stale local generation, and the cycle repeats.

The local generation is only raised by a successful ingest, so this loops forever, hammering the server with no delay. A 409 on the events route takes the same immediate path.

Fix:
- Send no generation on the first snapshot page. Pin the generation from that response, storing it beside `snapshot_head` (a cursor column is acceptable inside schema 6 because 6 is not yet released; otherwise keep it in `SyncRuntime`), and send that pinned generation on the following pages.
- On a 409, clear both pins and restart once. Bound consecutive refusals, and never call `continue_with` straight after an error. A refusal waits for the next tick, with a capped backoff.
- Update the local channel generation from the pinned snapshot generation when the snapshot completes.
- Add tests:
  - a server generation above the local value completes a snapshot;
  - a repeated 409 makes a bounded number of requests;
  - a 409 on the events route does not cause a tight loop.

### Medium 3: ingest checks only the first sequence of a page

`ingest_events` checks `first == last_seq + 1`. It then trusts the rest of the page and sets the cursor to `next_after_seq`, so a page whose interior skips a sequence, or whose `next_after_seq` is beyond its last event, advances the cursor past a missing event. That contradicts "never advance past a missing sequence".

Fix:
- Require every event to satisfy `seq == previous + 1`, and require `next_after_seq` to equal the last event's `seq`. Otherwise commit nothing and treat the page as a gap.
- Add unit tests for an interior gap and for an inflated `next_after_seq`.

### Medium 4: snapshot repair discards message attribution, and the snapshot event has the wrong generation

`ingest_snapshot` passes `attribution: None`, so every message rebuilt from a snapshot stores `unknown` for all six actor columns. Because the insert uses `INSERT OR IGNORE`, a later events page cannot correct them. A repaired channel then shows `unknown` for every sender, against S4-R2's requirement to show the latest ingested attribution.

Separately, `insert_message` writes the snapshot's `events` row with `generation` hard-coded to `1`.

Fix:
- Include the event's actor columns in each snapshot message record; the server query already joins `events`. Parse them on the client and pass them to `insert_message`.
- Use the page generation for the events row.
- Add a test that a message rebuilt from a snapshot keeps its sender's account and device IDs, and never the local account.

### Medium 5: the real-server acceptance demonstration is missing

The plan's acceptance demonstration requires a run against a real `postquay serve`:
- a second synthetic account publishes three messages through `POST /v1/channels/{id}/messages`;
- the daemon ingests them, is killed and restarted;
- `agent inbox --json` and `agent thread --json` show each message exactly once;
- `sync status` reports `lag: 0`.

The plan also requires tests/sync.rs to prove that `sync repair` rebuilds through the real daemon: interrupted after the first snapshot page, restarted, then finishing the same `snapshot_head` plus the tail replay. tests/sync.rs currently seeds a journal and checks only status, repair state and receipts.

Fix:
- Add both, following the tests/server_messages.rs proxy pattern.
- To interrupt the snapshot, extend tests/support/proxy.rs so that it can drop or hold a snapshot request after the first page, or kill the daemon while the proxy holds the second snapshot request.
- For a multi-page snapshot without changing `MAX_EVENT_PAGE`, publish more than 100 messages, or use content large enough that the byte bound from High 1 splits the pages.
- Use synthetic data only, and add no environment hooks.

### Low 6: the events page reads without one read transaction

`events_page` and `snapshot_page` read the channel, the membership and the rows as separate autocommit statements, so `head_seq`, `visible_from_seq` and the rows can come from different snapshots. Wrap each page in one read transaction.

## Verdict

Verdict: changes requested
