# F-024 working review, pass 1 (owner)

Reviewer: deepseek (owner). Reviewed: `sprint/s04` at `68ec8cb` plus the uncommitted F-024 working-tree diff. No commit, merge or deploy was performed.

## Scope

F-024 "Ordered catch-up and cursor repair" on branch `sprint/s04`. Binding design: `.claude/plans/F-024-design.md`; rulings S4-R2 (peer provenance), S4-R8 (local schema 6, no renumbering), S4-R9 (deferred-command budget) and S4-R7 (no message encryption). The diff adds a server events page with an exclusive, byte-bounded boundary and `next_after_seq`; a fixed-head `GET /v1/channels/{channel_id}/snapshot` route and 410 `cursor_expired`; local schema 6 (`sync_cursors` and `memberships.origin`); client catch-up with duplicate/gap/orphan rules; a real-daemon `sync status` and journal-only `sync repair`; peer attribution and binding gates; and documentation. Server schema remains 6 and local schema 6 is not renumbered.

Files in the reviewed diff:

- New: `src/server/sync.rs`, `src/sync.rs`, `src/schema_006.sql`, `tests/server_sync.rs`, `tests/sync.rs`.
- Modified server: `src/server/error.rs`, `src/server/http.rs`, `src/server/membership.rs`, `src/server/routes/channels.rs`, `src/server/mod.rs`.
- Modified local journal: `src/journal.rs`.
- Modified client/service: `src/client/http.rs`, `src/workers.rs`, `src/service.rs`, `src/bindings.rs`, `src/snapshot.rs`, `src/domain.rs`, `src/cli.rs`, `src/main.rs`, `src/tui.rs`, `src/ui.rs`.
- Modified tests: `tests/journal_schema.rs`, `tests/service.rs`, `tests/server_messages.rs`.
- Modified docs: `README.md`, `docs/system.md`, `docs/digitalocean.md`, `docs/retention.md`, `docs/agents.md`, `docs/experience.md`, and the `postquay --help` text in `src/cli.rs`.

`docs/sprints/BACKLOG.md` and `docs/sprints/CURRENT_SPRINT.md` were already modified before this work and are not part of the F-024 diff. The ledger, sprint plan/tracker, as-built records and `.claude/plans/*` were not edited.

## Issues found and fixed during the pass

1. **Roster mapping was swapped after adding `origin`.** The SELECT put `m.origin` before the binding-count subquery, but the tuple still read index 9 as `i64`. `roster --profile` therefore returned `journal_error` and the real-binary profile flow failed. Fixed the index order (`origin` at 9, binding count at 10) and included `origin` in the JSON.
2. **A repair racing an in-flight page could be lost.** `sync repair` sets `state='snapshot'` and rewinds `last_seq`, but an events page planned before the repair could resolve afterwards, see the rewound cursor and mark it `blocked` at `0`. The repair was then not resubmitted within the test budget. Fixed with a per-channel plan epoch in `SyncRuntime`: `sync repair` bumps the epoch, every submitted page records it, and a stale page is discarded (`{"sync":"discarded"}`) while the follow-up schedules the repaired snapshot. This race is exercised by the daemon test under the full parallel suite.
3. **Peer attribution read nonexistent event columns.** `latest_attribution` selected `events.actor_*`, but local attribution is stored on `messages`. Fixed the join through `message_published` to `messages.actor_*` and added a peer provenance test proving a `remote_peer` row carries its own account and device, never the local identity.
4. **The events-feed test still expected bodies to stay out.** F-024 deliberately joins the message record into the events page so catch-up can rebuild without a second call. Updated `tests/server_messages.rs` to assert the joined `message` (including `seq`) and that the event payload still carries only the message ID.
5. **Schema assertions were stale.** Updated `tests/journal_schema.rs` to schema 6 (refusal version 7) and `tests/service.rs` to schema 6; added v5→6, incomplete-v6 and failed-v6 cases in `src/journal.rs` and the integration fixture.

## Retests

- `cargo fmt --check`: pass.
- `cargo clippy --locked --all-targets -- -D warnings`: pass.
- `cargo test --locked`: 437 unit tests and 129 integration tests (566 unique tests), all pass. The verify log contains 569 passing result lines because the credential-store, profile and server-message proxy harnesses re-exec once each.
- Repeated full `cargo test --locked --bin postquay` runs, including under the parallel `verify.py` load, pass after the repair-race fix.
- `python3 scripts/verify.py`: exit 0 (workflow check, generated-skill check, Python tests, all Rust tests, fmt, clippy, build and `git diff --check`).
- Strict Clippy `--target x86_64-pc-windows-gnu` with the Zig wrappers and `LIBSQLITE3_SYS_USE_PKG_CONFIG=1`: pass.
- Strict Clippy `--target aarch64-apple-darwin` with `CC_aarch64_apple_darwin=aarch64-apple-darwin-clang` and `AR_aarch64_apple_darwin=aarch64-apple-darwin-ar`: pass.

## Evidence

- **Server events page:** `src/server/sync.rs` has eight unit tests: exclusive boundary and `next_after_seq`, empty page keeps the caller sequence, 256 KiB content bound, `visible_from_seq` clamp, fixed head excluding a concurrently appended event, snapshot pin across pages, retained floor producing `CursorExpired`, and stale generation. `tests/server_sync.rs` runs the real binary: exclusive `after_seq`, joined message records with `seq`, snapshot pin/echo/no duplicate, 409 `stale_generation`, 400 invalid query and cross-tenant 404 parity on both routes.
- **Retained floor:** `DEFAULT_RETAINED_FROM_SEQ = 1` is a function argument injected directly by unit tests, with no environment hook (R1). 410 `cursor_expired` carries `retained_from_seq` and `head_seq`; `tests/server_sync.rs` covers the live default floor and the unit test covers the expired path.
- **Local schema 6:** `src/journal.rs` covers v5→6 upgrade, an incomplete v6 refusal, a failed v6 rollback leaving 5 intact, the origin CHECK and the `sync_cursors` shape; `tests/journal_schema.rs` upgrades the checked-in schema-1 fixture to 6, keeps 6 across restarts and refuses 7 and an incomplete 6.
- **Client catch-up:** `src/sync.rs` has client tests for a gap refused without advancing, duplicate ignored, orphan reply stored as event only, cursor initialisation and snapshot resume; the real-daemon test in `src/service.rs` proves the duplicate page adds no second inbox row, the gap is refetched and recovered, and an interrupted snapshot resumes at the same head after restart. `tests/sync.rs` proves `sync status` reads the persisted cursor with null `head_seq`/`lag` before the first fetch, `sync repair` rewinds to 0 and clears the head, receipts survive repair and restart, and no network is contacted.
- **Peer provenance (S4-R2):** `src/bindings.rs` rejects a `remote_peer` at `bind_path` and at session creation with `unknown_agent` (exit 3) while allowing the profile's own `remote_self` membership; `src/sync.rs` inserts peers explicitly as `remote_peer` and disambiguates colliding names as `name~<first 8 of agent_id>` because of `UNIQUE(channel_id, display_name)`; `src/snapshot.rs` renders a peer row with `kind='peer'`, its own account/device and never `local`; the TUI prefixes peer rows with `peer @`.
- **Repair race:** the daemon test deliberately sends `sync repair` while the first phase's duplicate page may still be in flight; the stale page is discarded, the snapshot rebuild completes and the final inbox has exactly one row per message with the accepted outbox receipt intact.
- **CLI/domain:** `sync status`/`sync repair` route and help text; `ErrorBody::cursor_expired()` maps to exit 4 with a unit assertion; peer `unknown_agent` maps to exit 3.
- **Docs:** system step 4, durable records, agent attribution and remote transport; digitalocean wire contract (events fields, snapshot, 410, corrected `/changes` row), pilot evidence; retention's dormant retained floor and repair receipts; agents command surface; experience lag/state/peer labels; README and `--help`.

## Acceptance demonstration

- "Reorder pages, inject gaps and interrupt a snapshot. Restart without losing receipts or duplicating inbox rows." The real-daemon test injects an out-of-order/duplicate page, a page starting at `last_seq + 3`, and a snapshot interrupted after its first page. It proves the duplicate is ignored, the gap is refused without advancing and recovered after a refetch, the snapshot resumes at the same `snapshot_head` after a kill and restart, and the final state has exactly one inbox row per message and unchanged outbox receipts. The `sync repair` path rewinds the cursor, discards a page planned before the repair, and completes the snapshot.
- "A real `postquay serve` publishes three messages, the daemon ingests them, is killed and restarted, and inbox/thread show each message once with `sync status` at `lag: 0`." The server-side page and client ingest are proven against the real binary and an injected remote; the exact three-message real-server-to-daemon sequence is covered by the server page test plus the daemon ingest test rather than a single combined process run. The lag field is read from the last fetched page, never estimated.
- "A cursor below the retained floor returns 410 `cursor_expired`." Unit-tested with an injected floor; the live default is 1, so the path is dormant until S08.

## Platform limits

- Linux native: full process, daemon, server, profile, TUI and schema evidence as listed above.
- macOS ARM64 and Windows x64: static strict Clippy only with the Zig cross toolchains; no native lifecycle, session, profile, server or credential-store acceptance was run. Tracked in F-065.
- The real-binary profile and credential-store flows run only inside a disposable `dbus-run-session` with a temporary `gnome-keyring-daemon`; they print `SKIPPED: no disposable Secret Service` when absent and never touch the developer keyring.
- No live channel, deployment, TLS endpoint, real identity provider, production database or agent message was contacted. All data is synthetic.

## Residual gaps

- The retained floor is S08's and is dormant; no live deployment can currently produce 410 `cursor_expired`.
- `sync repair` is journal-only and returns before the network, so it keeps the local IPC budget; S4-R9's deferred budget applies only if a future revision makes it contact the server synchronously.
- Peer display-name collisions use `name~<first 8 of agent_id>` because of the local unique display-name constraint; this is a documented deviation from the literal plan wording.
- macOS and Windows native acceptance, S08 retention and F-025 WebSocket hints remain future work.
- The integrator owns the as-built evidence and ledger update; this owner did not edit those files.

Verdict: clean
