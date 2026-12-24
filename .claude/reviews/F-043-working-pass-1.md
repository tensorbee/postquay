# F-043 working review, pass 1 (DeepSeek implementation review)

Reviewed: the working tree on `sprint/s07` over `db06d34` (F-042), against
`.claude/plans/F-043-design.md`, the binding S07 rulings (S7-R1, S7-R2 decisions
32, 33, 35, 36 and 38, S7-R11 and S7-R12), `docs/removal.md` § Production
procedure steps 1 to 8, `docs/agents.md` § Operator workflow and § Portable
command surface, `docs/experience.md` § Day-to-day controls and § Terminal
specification, `docs/system.md` § Durable records and § Publish and replay,
`docs/retention.md` § Preview and commit, `docs/digitalocean.md` § Proposed wire
contract, and `docs/hld/16-development-backlog.md` § F-043.

Changed files (20 tracked modified plus 3 new):
- CLI and client: `src/cli.rs`, `src/client/http.rs`, `src/service.rs`,
  `src/workers.rs`.
- Server and snapshot: `src/server/lifecycle.rs`, `src/snapshot.rs`.
- Terminal: `src/tui.rs`, `src/ui.rs`.
- Tests: `tests/cli_lifecycle.rs` (new), `tests/tui_lifecycle.rs` (new),
  `tests/exit_s07.rs` (new), `tests/lifecycle.rs`, `tests/lifecycle_admin.rs`,
  `tests/tui.rs`, `tests/tui_coordination.rs`.
- Docs: `README.md`, `docs/agents.md`, `docs/digitalocean.md`,
  `docs/experience.md`, `docs/hld/16-development-backlog.md`, `docs/removal.md`,
  `docs/retention.md`, `docs/system.md`.
- `docs/sprints/BACKLOG.md` and `docs/sprints/CURRENT_SPRINT.md` were already
  modified by the sprint claim before this story and were not edited here.
  `docs/sprints/as-built/` and `.claude/plans/` were not edited
  (integrator-owned).

Confirmed sound:
- **No migration and no new server route (S7-R1).** F-043 consumes the F-039 to
  F-042 IPC and routes. The local journal stays at schema 12 and the server stays
  at schema 12; no schema file or migration was touched. `channel status` is an
  extension of the existing lifecycle read with `unconfirmed_devices`,
  `pending_invitations`, the latest `purge_job` summary and a `residual` subset;
  no table, column or route was added.
- **CLI surface (S7-R2 decisions 32, 33 and 35).** `src/cli.rs` routes
  `channel detach`, `channel reattach`, `channel preview`, `channel archive`,
  `channel restore`, `channel purge`, `channel purge-approve`, `channel status`
  and `job status`. Detach and reattach are local 2 s commands and submit no
  worker request; preview/archive/restore/purge/purge-approve/status/job status
  use the 80 s deferred budget. Archive, restore and purge require
  `--ticket` and `--confirm` and never accept `--yes`; a missing phrase on a
  non-TTY is `confirmation_required` (exit 2), and a wrong phrase is refused
  locally before dispatch. Detach/reattach and account leave keep `--yes`.
  `channel detach` refuses pending work with `pending_work` (exit 2); its export
  carries the send fields and the staged manifest only, never attachment bytes;
  `--keep-held` preserves spool files. The help text states those export and
  spool rules.
- **Service and IPC (S7-R2 decisions 32, 36 and 38).** `src/service.rs` adds the
  `channel_purge` and `channel_purge_approve` IPC handlers and
  `DeferredKind::PurgeApprove`, refuses lifecycle commands inside an approved
  agent session with `operator_forbidden`, returns `unsupported` for a local
  channel, and refuses a purged channel locally with `channel_purged` (exit 3)
  before any remote call. Detach submits no worker request. Deferred lifecycle
  failures now preserve the server's content-free `reason`, `earliest_purge_at`
  and `phase` through `WorkerFailure::RemoteDetailed`, and a lifecycle
  transport failure maps to `remote_unavailable` (exit 4) instead of
  `service_unavailable`.
- **Workers and client.** `src/workers.rs` adds the purge/approve worker request
  and outcome, parses the content-free lifecycle details, and keeps the deferred
  budget. `src/client/http.rs` adds the purge and purge-approve calls on the
  existing admin routes. A mutation that may have committed still settles
  through the operation receipt and exits 7 `uncertain_outcome` with
  `operation_id`.
- **Live terminal (S7-R12).** `src/tui.rs` and `src/ui.rs` add the `Y` lifecycle
  screen with `A` archive, `O` restore and `P` purge previews, each requiring
  the exact server phrase and a fresh read; `R` re-reads. A read older than 30 s
  reads `STALE` and blocks mutations but not reads. The screen shows phase,
  generation, archived/restore deadlines, coordinator holder/revision, pending
  and unconfirmed devices, local pending counts, the purge job and residual
  retention. `L` is the persistent F-039 detach and hides the channel for the
  run and after restart; a local channel is refused before the detach form
  opens. Demo keys and the seven-day advance are no-ops in live mode, and there
  is no global purge shortcut.
- **Snapshot and status.** `src/snapshot.rs` carries the detached/cache-cleared
  markers, quarantined counts and lifecycle block. `src/server/lifecycle.rs`
  marks devices seen before `archived_at` as `unconfirmed`, reports pending
  invitations and the latest purge job/residual subset, and does not invent
  backup expiry or snapshots.
- **Exit demonstration.** `tests/exit_s07.rs` runs the real desk/laptop
  demonstration against a real `postquay serve`: archive while the laptop is
  offline, restore once, re-archive, move the deadline on the stopped server's
  SQLite fixture (S7-R11), purge, and prove the returning laptop's stale queued
  replay is quarantined as `channel_purged` and never published; a pre-purge
  backup restored with an independent `--deletions` log serves none of the
  purged content, and a reused display name gets a new ID. No production clock
  hook exists.
- **Privacy and platform.** Previews, status and job reads carry IDs, counts,
  timestamps and state words only; no body, subject, path, token or invitation
  secret. Tests use synthetic accounts, an in-process OIDC issuer, disposable
  databases and disposable Secret Service homes; no real provider, keyring or
  paid host was contacted. Linux is exercised natively for CLI and PTY; macOS
  ARM64 and Windows x64 are strict cross Clippy only, with native keyboard
  acceptance deferred to F-065.

Issues found and fixed during this pass:
1. **Medium, fixed.** Live `L` on a local channel opened the detach form and then
   failed with `The channel has no profile.` after the typed phrase. The TUI now
   requires `selected_remote()` before opening the detach view and refuses a
   local channel with `Detach is available only on remote profile channels.`;
   `tests/tui.rs` asserts the refusal and that no local channel disappears.
2. **Medium, fixed.** Deferred lifecycle failures dropped the server's
   content-free details (`reason`, `earliest_purge_at`, `phase`), so
   `stale_preview` and `purge_blocked` could not show the documented fields. I
   added `WorkerFailure::RemoteDetailed`/`ErrorDetails`, parsed the details from
   the error body, propagated them through `remote_failure_body`, and updated the
   status/stream/held/archived matches. `tests/cli_lifecycle.rs` now asserts
   `details.reason == "expired"` and `earliest_purge_at`.
3. **Low, fixed.** Offline lifecycle reads were mapped to `service_unavailable`
   through the command class. A `RemoteFailureClass::Lifecycle` now reports the
   documented retryable `remote_unavailable` (exit 4); offline mutations still
   settle to `uncertain_outcome` (exit 7) with `operation_id`.
4. **Low, fixed.** The local detach result and live-list assertions in
   `tests/tui.rs` and `tests/tui_coordination.rs` assumed the old run-time hide.
   They now assert the persistent F-039 detach and the local-channel refusal.
5. **Low, fixed.** Clippy `type_complexity` in the new status query was fixed
   with a `LatestPurgeJob` struct; no lint was suppressed.
6. **Low, fixed.** `DetachView` did not carry the profile, so a selection change
   between opening the detach preview and confirming could have retargeted the
   detach to another profile's channel. It now stores and submits the pinned
   profile together with the pinned channel ID.

Retests (mine):
- `cargo test --locked --test cli` — 16 passed.
- `cargo test --locked --test service` — 28 passed.
- `cargo test --locked --test cli_lifecycle` — 1 passed.
- `cargo test --locked --test exit_s07` — 1 passed.
- `cargo test --locked --test lifecycle` — 11 passed.
- `cargo test --locked --test lifecycle_admin` — 1 passed.
- `cargo test --locked --test purge_job` — 1 passed.
- `cargo test --locked --test detach` — 8 passed.
- `cargo test --locked --test tui` — 10 passed.
- `cargo test --locked --test tui_coordination` — 1 passed.
- `cargo test --locked --test tui_lifecycle` — 1 passed.
- `cargo fmt --check` — exit 0.
- `cargo clippy --locked --all-targets -- -D warnings` — exit 0.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -q -- -D warnings` — exit 0.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -q -- -D warnings` — exit 0.
- `python3 scripts/verify.py` — exit 0; the full suite reported 1199 passing test-result lines across targets, 0 failed, and `git diff --check`/`git diff --cached --check` clean.

Residual gaps, unchanged:
- F-065 native macOS and Windows keyboard acceptance;
- the S5-O1 live pilot and off-host restore, run by the operator;
- S08 retention;
- native macOS/Windows service and PTY evidence.

Verdict: clean
