# F-024 working review, pass 3 (implementer)

Reviewer: DeepSeek (implementer). Reviewed: the uncommitted working tree on `sprint/s04` over `68ec8cb` (F-023), including the new `src/sync.rs`, `src/server/sync.rs`, `src/schema_006.sql`, `tests/server_sync.rs` and `tests/sync.rs`, and the changes to `src/client/http.rs`, `src/workers.rs`, `src/service.rs`, `src/journal.rs`, `src/bindings.rs`, `src/snapshot.rs`, `src/server/{error,http,membership,mod}.rs`, `src/server/routes/channels.rs`, `src/domain.rs`, `src/cli.rs`, `src/tui.rs`, `src/ui.rs`, the integration tests and the documentation.

## Scope

- The F-024 acceptance text, the approved plan `.claude/plans/F-024-design.md`, and rulings S4-R2 (peer provenance), S4-R8 (local schema 6, server 006 unchanged) and S4-R9 (deferred budget).
- Every finding in `.claude/reviews/F-024-working-pass-2.md`: High 1 and 2, Medium 3, 4 and 5, Low 6.
- The full diff for regressions: page and response bounds, ingest contiguity, snapshot repair and generation pinning, refusal retry behaviour, peer attribution, read transactions, scheduling and operator surfaces.

## Sound

- Local schema 6 still matches the plan: `memberships.origin` with its CHECK and `remote_self` backfill, and `sync_cursors` keyed by `(channel_id, device_id)`. The only addition inside schema 6 is the coordinator-approved `snapshot_generation` column; nothing is renumbered (S4-R8). Journal validation requires `sync_cursors` and `snapshot_generation`, and incomplete v6 is refused before migration.
- `remote_peer` memberships remain unbindable at both `bind --agent` and session creation (`unknown_agent`, exit 3); ingest writes peers as `remote_peer` and never rewrites the profile's own `remote_self` agents. Roster and snapshot rows carry the peer's own attribution or `unknown` labels, never the local account.
- The events route is exclusive, clamps to `visible_from_seq`, and returns `next_after_seq`, `head_seq`, `generation`, `visible_from_seq` and `has_more`. The snapshot route pins one `snapshot_head` and returns 409 `stale_generation` when the head or generation moved.
- Catch-up runs on a worker; the service thread alone writes the journal. A per-channel plan epoch discards a page planned before a repair. The 410 retained floor stays dormant until S08 and is documented as such.
- `sync status` and `sync repair` are journal-only operator commands; repair preserves receipts, rewinds to the member's first visible sequence and schedules a fixed-head rebuild.

## Findings and resolutions

### High 1: a page over 64 KiB was rejected by the client, stalling the channel

Resolved.

- `src/client/http.rs:20` adds `MAX_PAGE_RESPONSE_BYTES = 1 MiB`; `bearer_get_with_limit` is used by `fetch_events` (`:688`) and `fetch_snapshot` (`:702`), while every other route keeps `MAX_RESPONSE_BYTES = 64 KiB` (`read_body`, `bearer_get`).
- `src/server/sync.rs:37` bounds each events and snapshot page by `MAX_PAGE_SERIALIZED_BYTES = 512 KiB` of serialized event/message records, measured by the same `event_json`/`message_json` helpers the routes use (`:61`, `:93`, `:116`). At least one record is always included (`:191`, `:326`), so one maximal message cannot wedge a channel.
- Tests: `src/client/http.rs:772` accepts a >64 KiB catch-up page and still refuses a 70 KiB roster; `:807` refuses a page above 1 MiB. `src/server/sync.rs:620` proves ten 64 KiB bodies split; `:642` proves a maximal escaped body always fits. `tests/server_sync.rs:293` runs the real server: twelve 60 KiB messages and a directly seeded 65 536-control-character message all appear once across pages, each response under 1 MiB, and the snapshot rebuilds the same 13 messages.

### High 2: a 409 snapshot loop without backoff

Resolved.

- `src/schema_006.sql:28` stores `snapshot_generation` beside `snapshot_head`. `src/sync.rs:949` (`plan`) sends no generation on the first snapshot page and the pinned value on later pages; `:858` (`require_snapshot`) clears both pins on a 409; `:633` (`ingest_snapshot`) pins them from the response and updates the local channel generation with `MAX`.
- `src/service.rs:4416` (`refuse_for_repair`) clears the pins, retries after `refusal_backoff` (250 ms, 500 ms, 1 s), and after `MAX_CONSECUTIVE_REFUSALS = 3` marks the channel `blocked` and stops the immediate follow-up. `src/sync.rs:254` defines the capped backoff; `src/service.rs:4545` (`follow_up_sync`) honours `retry_ready` and keeps the flag while waiting, so a refusal never calls `continue_with` straight after an error.
- Tests: `src/service.rs:6308` proves a repeated snapshot 409 makes at most four requests and ends `blocked` with `stale_generation`; `:6355` proves an events 409 does not spin. `tests/sync.rs:878` proves a server generation above the local value completes a multi-page snapshot after a repair without a 409 loop.

### Medium 3: ingest checked only the first sequence

Resolved.

- `src/sync.rs:499` requires every event to be `previous + 1` and requires `next_after_seq` to equal the last event's sequence; otherwise nothing is committed, the cursor stays put and the state becomes `blocked` with `sequence_gap`.
- Tests: `src/sync.rs:1329` (interior gap) and `:1368` (inflated `next_after_seq`) prove no advance. `src/service.rs:5995` proves the daemon refetches twice and then repairs from a snapshot without duplicating the inbox.

### Medium 4: snapshot repair dropped attribution and used the wrong generation

Resolved.

- `src/server/sync.rs:229` joins each snapshot message to its event and returns the event's seven actor columns; `message_json` (`:61`) exposes them as `attribution`. The route uses `message_json(message, Some(message.seq))` (`src/server/routes/channels.rs`), matching the bound calculation.
- `src/sync.rs:633` passes `message.attribution` and `page.generation` into `insert_message`; `:712` writes the six actor columns and the page generation for the snapshot event. The swapped actor parameter order is corrected.
- Tests: `src/server/sync.rs:705` asserts the snapshot message carries the event's account, device, username, hostname and session and never the local account. `src/sync.rs:1403` asserts the local message keeps the peer's account, device, username, hostname and session, the event uses generation 7, and the local channel learns generation 7.

### Medium 5: the real-server acceptance demonstration was missing

Resolved.

- `tests/sync.rs:274` adds a Linux-only acceptance module that re-execs under a disposable `dbus-run-session` and `gnome-keyring-daemon`, prints `SKIPPED: no disposable Secret Service` when they are absent, and never touches the developer keyring.
- `:715` runs against the real `postquay serve` binary: a second synthetic account publishes three messages through `POST /v1/channels/{id}/messages` (one maximal 65 536-byte body), the real daemon ingests them, is killed and restarted, and `agent inbox --json` and `agent thread --json` show each message exactly once with `sync status` at `lag: 0`.
- `:878` publishes twelve 60 KiB messages, repairs through the real daemon and real client, holds the second snapshot page in `tests/support/proxy.rs:85`, kills the daemon after the first page commits, publishes one message above the pinned head, restarts, and asserts the resumed request echoes the same `snapshot_head`, pinned `generation` and `after_seq`, the tail replay stores the extra message, and exactly one inbox row exists per message. `tests/support/proxy.rs:90` logs request lines and `:97` clears them.

### Low 6: the events page read without one read transaction

Resolved.

- `src/server/sync.rs:142` and `:249` wrap the channel, membership and row reads of `events_page` and `snapshot_page` in one `Connection::unchecked_transaction`, so `head_seq`, `visible_from_seq`, `generation` and the rows describe one consistent snapshot. The transaction commits after the page is built.

### Low (found in pass 3): a snapshot rebuild named a new peer from the current channel name, not the immutable attribution name

Resolved.

- `src/sync.rs:712` (`insert_message`) now calls `ensure_actor` with `attribution.agent_name` when attribution is present, falling back to the message's current `sender` only when it is absent. This keeps S4-R2's rule that a peer's local name comes from the immutable event snapshot and a later rename never rewrites history, including a first ingest that happens to be a snapshot rebuild.
- Test: `src/sync.rs:1403` now presents the message's current sender as `builder-renamed` while the attribution name stays `builder`, and asserts the peer membership is stored as `builder`.

### Low (found in pass 3): the page-bound wording overstated what is measured

Resolved.

- `src/server/sync.rs` module and constant comments and `docs/system.md` said the server bounded "the exact response"; it bounds the serialized event/message records, with the response envelope adding only a few hundred bytes. The wording now says so, and the 512 KiB budget plus the envelope remain well below the client's 1 MiB catch-up cap. `docs/digitalocean.md` and `README.md` already described the serialized record bound correctly.

## Retests and evidence

- `cargo test --locked --bin postquay sync::`: 20 passed.
- `cargo test --locked --bin postquay daemon::`: 16 passed.
- `cargo test --locked --test server_sync`: 2 passed.
- `cargo test --locked --test sync`: 3 passed (including both disposable Secret Service acceptance flows).
- `cargo test --locked`: 446 unit tests and 132 integration tests, 578 unique tests, all passing. The run reports 22 `test result: ok` lines and 583 passing lines because the credential-store, profile/server-message and sync acceptance harnesses re-exec once each.
- `cargo fmt --check`: pass.
- `cargo clippy --locked --all-targets -- -D warnings`: pass.
- Windows strict Clippy (`x86_64-pc-windows-gnu`, Zig wrapper, `LIBSQLITE3_SYS_USE_PKG_CONFIG=1`): pass.
- macOS strict Clippy (`aarch64-apple-darwin`, Zig wrapper, `CC_aarch64_apple_darwin`/`AR_aarch64_apple_darwin`): pass.
- `python3 scripts/verify.py`: exit 0 (workflow check, generated-skill check, Python unit tests, all Rust tests, fmt, clippy, build, `git diff --check`).

## Residual risks

- The retained floor is dormant until S08; `410 cursor_expired` is unit-tested with an injected floor and documented as not producible by a live deployment yet.
- macOS and Windows native acceptance remains F-065; only static strict Clippy was run for those targets.
- No live channel, real credential, identity provider or production database was contacted; all data is synthetic.

## Verdict

Verdict: clean
