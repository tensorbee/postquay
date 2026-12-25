# F-051 working review, pass 1 (DeepSeek, working diff)

Reviewed: the uncommitted F-051 diff on `sprint/s09` at HEAD `fc0d612` (`F-049 Versioned agent command contract`). New files `src/schema_016.sql`, `src/wake.rs`, `tests/wake.rs` and `tests/tui_wake.rs`; edits to `src/cli.rs`, `src/contract.rs`, `src/journal.rs`, `src/main.rs`, `src/service.rs`, `src/session.rs`, `src/snapshot.rs`, `src/sync.rs`, `src/tui.rs`, `src/ui.rs`, `tests/journal_schema.rs`, `tests/lifecycle_admin.rs`, `tests/service.rs`, `tests/sync.rs`, `README.md`, `docs/agents.md`, `docs/delivery.md`, `docs/experience.md`, `docs/system.md` and `docs/hld/16-development-backlog.md`. The `docs/sprints/BACKLOG.md` and `docs/sprints/CURRENT_SPRINT.md` edits in the tree are the coordinator's ownership reservation for F-051, not part of this pass. No Cargo.toml or Cargo.lock change and no product-skill text change.

Scope: every clause of `.claude/plans/F-051-design.md` and the S09 rulings S9-O1 (no real coding host or model credit), S9-R1 (local migration 16 only; server 001–015 and local 001–015 byte-identical; server 016 unused), S9-R2 (local-notification default, host wake opt-in, coalescing 60 s, ≤6 launches/hour, 300 s runtime, configurable in bounds, OS desktop notifications deferred), S9-R3 (verification only from a real session inside the runtime window), S9-R5 (fixed `std::process::Command` launcher, no shell, null stdio, binding root `cwd`, process-group kill on Unix / job-object-or-kill on Windows, never message-derived), S9-R6 (a wake stage write never blocks or rolls back delivery) and S9-R8 (no hooks, no content in records, logs or the `W` view), plus the S03-R1/S8-R11 no-hook rules.

## Trace of the acceptance clauses

**Local notification is the default.** A binding without a `wake_settings` row keeps `received`/`notified` in `wake_records` and the terminal view; nothing is launched. `tests/wake.rs::local_notification_is_the_default_and_the_fixed_launcher_never_sees_message_text` proves no child is started, the row is `received` and `notified` with no `wake_requested_at`, and the daemon stays healthy. A paused daemon records `received` only (`ingest_events_notifying` with `notify=false`); the same test and `src/sync.rs` unit tests cover it.

**Opt-in host wake and the fixed launcher.** `wake configure` requires a supported host label (`codex`, `claude-code`, `antigravity`, `opencode`, `omp`) and an absolute launcher path, validates coalescing 10–3600 s, rate limit 1–60 per hour and runtime 5–3600 s, and writes nothing before confirmation. The two-step IPC returns `confirmation_required` with `details {launcher, launcher_args, cwd}` when a non-TTY caller omits `--yes`; a TTY prompt shows the same and `--yes` confirms. `src/wake.rs` spawns the launcher with `std::process::Command`, `Stdio::null()` for stdin/stdout/stderr, no shell, the binding's canonical root as `cwd`, the daemon environment unchanged and only the operator's stored arguments. `tests/wake.rs` captures the real argv, cwd, stdin/stdout/stderr and environment of a synthetic launcher: the message subject and body never appear, no argument or environment value is derived from the message, and no shell is involved.

**Six independent stages and their sources.** `wake_records` carries `received_at`, `notified_at`, `wake_requested_at`, `session_started_at`, `claimed_at` and `handled_at`. Ingest writes `received`/`notified` inside the page transaction and reports the addressed items to the service thread, which requests at most one launch per enabled binding after the commit. A local `send`/`reply`/`resolve` writes `received`/`notified` and `handled` in a short separate transaction after the message commit. `wake_requested_at` is written when the supervisor accepts a launch. `session_started_at` is written by `authorize_session` only when a real approved session authenticates within `max_runtime_seconds` of `wake_requested_at` while the launched child is running or has just exited; `tests/wake.rs` proves a manual session outside the window never verifies and a session inside it does. `claimed_at` follows a successful claim. `handled` follows a committed local reply or a committed remote reply: for a remote `ack`/`answer`/`clarification`/`resolution`, the outbox acceptance path records it in a short transaction after `mark_accepted`, because the self-authored reply event is not delivered by the local feed; `tests/wake.rs` proves the remote acceptance row reaches `handled`.

**Bounds, coalescing and rate limiting.** Defaults are 60 s, 6 per rolling hour and 300 s, each configurable within bounds. Items inside the coalescing window record `coalesced` without a launch; launches beyond the rate limit record `rate_limited` with `failure_class='rate_limited'`. `tests/wake.rs::coalescing_and_the_rate_limit_are_enforced_before_a_launch` proves both, plus the runtime bound killing the child (`timeout`).

**Supervisor.** One thread, a bounded `sync_channel(4)` with non-blocking `try_send`, a 50 ms child poll, process-group kill on Unix and `Child::kill` on Windows at the runtime bound and on shutdown. The supervisor never opens the journal: it reports `Started`/`Finished` over `mpsc` and the service thread applies them with `wake::apply_report`, so the service thread stays the single writer. A launch report writes `launched`; a clean exit stays `launched`; a timeout writes `timeout`; a spawn failure writes `failed` with `launch_failed`; an unsupported host writes `unsupported_host`.

**Cancellation and stop controls.** Stopping a channel, revoking a session, grant or membership, detaching a binding, disabling a binding and a failed tombstone probe cancel pending wakes with `channel_stopped`, `session_revoked`, `grant_revoked`, `membership_revoked`, `channel_stopped`/`binding_disabled` respectively. `tests/wake.rs::stop_revoke_and_disable_cancel_pending_wakes_and_prevent_a_launch` proves a pending wake is cancelled and never launched after a stop, a session revoke and a disable. A remote claim report records `claimed_at` only while the channel is still running; otherwise it marks the wake cancelled and writes no claim stage.

**No delivery rollback (S9-R6).** Ingest stage writes and the local post-commit stage writes ignore their own errors, and the message/page commit never depends on them. The supervisor's journal writes happen on the service thread after the delivery commit, in a short separate transaction. `src/wake.rs` unit tests prove a failed stage write leaves the message and outbox intact.

**Retention and content-free records.** The newest 500 records per binding and 30 days are retained and swept at start and hourly; `wake_records` has no foreign key to `messages`, so a local trim or placeholder does not delete a receipt. Records carry IDs, integers, timestamps, state words and a host label only. The launcher path, arguments and working directory live only in `wake_settings` and the operator's confirmation preview. `tests/wake.rs` scans `wake status` output for the message subject/body and the launcher path and finds neither.

**Operator-only surface and feature discovery.** `wake status` and `wake configure` are top-level operator commands, refused inside an approved agent session with `operator_forbidden` (exit 5), require `--json`, keep the local 2 s budget and use the IPC names `wake_status` and `wake_configure`. An invalid binding/host/bound is `invalid_request` (2), an unknown binding exits 3 and an absent service is retryable `service_unavailable` (4). `agent context` carries `features.wake: true` in both the static contract and the live context.

**Terminal.** `W` opens a bounded per-channel wake block in the snapshot (counts, bounds, verification, pending launch, newest failure classes) and renders no launcher path, argument, working directory, body, subject or token. `D` opens a `DISABLE` typed confirmation and disables the selected binding; `R` re-reads; `Esc` returns to the channel list. Enabling and configuring stay CLI-only. `tests/tui_wake.rs` proves the Linux PTY `W` view, `CONFIRM · DISABLE`/`Type DISABLE`, the typed phrase, the disabled result after `R`, the `Esc` close and `NO_COLOR`.

**Migration.** `src/schema_016.sql` adds `wake_settings` and `wake_records` with the documented columns, CHECKs and indexes; `src/journal.rs` raises `SCHEMA_VERSION` to 16, validates the version-16 tables/columns/indexes before changing settings and refuses 17. `tests/journal_schema.rs` proves a real 15→16 migration, the table/column set and a failed 16 leaving 15 intact; `tests/service.rs`, `tests/sync.rs` and `tests/lifecycle_admin.rs` assert local version 16. Server schemas 001–015 and local 001–015 are unchanged and server 016 is unused (S9-R1).

## Issues found and fixed in this pass

1. **Remote replies never reached `handled`.** A remote `send`/`reply` is deferred; `wake_after_delivery` sees the placeholder envelope and the self-authored reply event is not delivered by the local feed, so a committed remote answer never wrote `handled`. The outbox acceptance path now records `handled` for `ack`/`answer`/`clarification`/`resolution` after `mark_accepted`, in a short transaction; `tests/wake.rs` proves the remote row reaches `handled`. This is a deviation from "ingest writes the stage" for a remote reply, recorded below.

2. **The remote acceptance test raced the change-hint socket.** A publish before the hint socket subscribed left the cursor idle and the test waited for a launch that could not arrive. The test now submits an explicit `channel start` catch-up fetch after the publish, so it never depends on socket timing; the acceptance passes repeatedly.

3. **Clippy failures in the new code.** Fixed a `type_complexity` row tuple, `to_string` in `format!` args and a useless `format!` in the wake view; the workspace is clean with `-D warnings`.

4. **A test-only unused reply ID.** Removed a dead binding in `tests/wake.rs`; no production change.

## Deviations and residual risks (recorded, not defects)

- **Local delivery stages use a separate short transaction after the message commit.** S9-R6 explicitly allows a short transaction after commit, and it avoids a signature churn in `messages.rs`. Ingest stages stay inside the page transaction. Neither path can roll back delivery.
- **Remote `handled` is recorded from the outbox acceptance, not ingest.** The local feed does not deliver a self-authored reply event; recording from the committed acceptance is the only local evidence that the reply committed. It is still content-free and in a short transaction after the commit.
- **Verification is derived from the local database, not a host acknowledgement.** `session_started` means a real approved session authenticated inside the runtime window while the child was running or had just exited; it does not prove the host read the message. This matches S9-R3 and the plan's "honest stages" wording.
- **OS desktop notifications are deferred.** The local notification is a durable `notified` record plus the terminal view, not an OS notification; recorded as an external gap (S9-R2).
- **TUI can only disable.** Enabling and configuring remain CLI-only so the terminal never accepts a launcher path or arguments; this is the plan's split.
- **Windows uses `Child::kill`.** S9-R5 permits job-object-or-kill; there is no job object. Native Windows launcher and PTY acceptance remains F-065.
- **`wake_records` has no FK to `messages`.** The plan requires a receipt to survive a local trim or placeholder; retention is by count and age.
- **One full-suite run reported a single failure that did not reproduce.** The first parallel `cargo test --locked` run reported one failure; the output was not captured, and two immediate reruns plus `python3 scripts/verify.py` passed. No F-051 test failed in any captured run. This is recorded as a residual flake risk, not a reproduced defect.
- **No migration for the server and no hooks.** S9-R1 and S9-R8 hold; no environment-gated test hook was added to the production binary.

## Retests (this pass)

- `cargo fmt --check` clean.
- `cargo clippy --locked --all-targets -- -D warnings` clean.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -q -- -D warnings` exit 0.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -q -- -D warnings` exit 0.
- `cargo test --locked --test wake`: 4 passed, 0 failed.
- `cargo test --locked --test tui_wake`: 1 passed, 0 failed.
- `cargo test --locked --test journal_schema`: 2 passed, 0 failed.
- `cargo test --locked --test service`: 32 passed, 0 failed.
- `cargo test --locked --test sync`: 4 passed, 0 failed.
- `cargo test --locked --test lifecycle_admin`: 1 passed, 0 failed.
- `cargo test --locked --bin postquay wake::`: 11 passed.
- `python3 scripts/verify.py` exit 0: ledger check, skill-drift check, script tests, `cargo fmt --check`, Clippy, build, `cargo test --locked` and both `git diff --check` gates.
- A final full `cargo test --locked` run: 1407 passed, 0 failed.

Platform limits: Linux native for the launcher, stage, supervisor, cancellation, remote acceptance and PTY surface. Windows x64 and macOS ARM64 are strict cross Clippy only; native launcher, process-group and PTY acceptance remains F-065. The remote acceptance runs inside a disposable Secret Service with synthetic issuer, server and launcher scripts only; no real coding host, model credit, credential, IdP or live channel was used (S9-O1).

Verdict: clean