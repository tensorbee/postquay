# F-026 working review, pass 3 (DeepSeek implementer, microscope --working)

Reviewed revision: `sprint/s04`, HEAD `824ee62`, uncommitted working-tree diff. `git diff --stat` reports 21 tracked files changed (4,640 insertions, 145 deletions), plus the untracked `src/schema_007.sql`, `tests/queue.rs` and earlier review files. Reviewed files:

- `src/schema_007.sql` (new), `src/journal.rs`, `src/messages.rs`, `src/service.rs`, `src/workers.rs`, `src/cli.rs`, `src/domain.rs`, `src/snapshot.rs`, `src/sync.rs`, `src/tui.rs`, `src/ui.rs`
- `tests/queue.rs` (new), `tests/journal_schema.rs`, `tests/service.rs`, `tests/support/proxy.rs`
- `README.md`, `docs/system.md`, `docs/agents.md`, `docs/experience.md`, `docs/removal.md`, `docs/retention.md`
- `postquay --help` text lives in `src/cli.rs`

Ledger files `docs/sprints/BACKLOG.md` and `docs/sprints/CURRENT_SPRINT.md` were modified before this work and were not touched by this pass. No `.claude/plans` file, as-built record or sprint ledger was edited.

## Scope

Fix pass 3 of `.claude/reviews/F-026-working-pass-2.md`: the four findings in that review, plus a full self-review of the F-026 diff against the plan, the S04 rulings S4-R1/S4-R3/S4-R4/S4-R8/S4-R9 and the acceptance clause "Stop during a send. A stale generation or revoked grant cannot replay a queued write. Unknown outcomes remain visible."

## Issues found and fixed

### High 1 (pass 2): background replay skipped the S4-R3 barriers — fixed

`background_queue_reconcile` sent every queued/uncertain row straight to the worker. A new service-thread helper `prepare_queue_entries` (`src/service.rs`) now evaluates `messages::barrier_for` per row before any submission:

- a consented row with a recorded barrier moves to `held_drafts` with that reason in one journal transaction and is never submitted (`hold_draft`); a journal failure leaves it queued for the next pass;
- a non-consented row with a barrier is still submitted, but `QueueReconcileEntry.allow_queue` is false, so the worker's 404 branch fails it `not_committed` and never replays;
- an entry now carries `channel_id`, `operation_id`, `allow_queue` and `replay: Option<PublishRequest>` instead of an always-present request. `None` is the receipt-only/replay-disallowed gate; the worker's 404 branch fails a consented receipt-only row `payload_unavailable` and never publishes. The compile-safe `Option` replaces the requested flag: a placeholder request cannot be published by accident.
- the worker's channel-wide refusal path still holds later rows (`blocked_channels`) and the profile-wide grant refusal stops the pass (`blocked_all`).

Tests (`src/service.rs`, in-process with an injected `RemoteApi`): `a_logged_out_profile_holds_a_consented_row_before_any_publish`, `a_revoked_grant_holds_a_consented_row_before_any_publish`, `a_revoked_membership_holds_a_consented_row_before_any_publish`, `a_stale_generation_holds_a_consented_row_before_any_publish`. Each drives `background_queue_reconcile` and `resolve_deferred` with a real profile worker and a counting remote: the consented row is in `held_drafts` with the expected reason and out of the outbox, `publishes == 0`, `sessions == 0`, receipt lookups are allowed (`fetches == 1` for the paired non-consented row), and that row ends `failed`/`not_committed` with its payload cleared.

The plan's missing worker-refusal test was also added: `a_server_refusal_during_replay_holds_every_row_without_a_retry` proves a 401 `device_revoked` holds as `grant_revoked` (after exactly one refresh and one identical retry), a 404 `not_found` holds as `membership_revoked`, and a 409 `stale_generation` holds as `stale_generation`; the following row is held without another publish.

### Medium 2 (pass 2): replay could send default content — fixed

`queue_requests` fell back to `json!({})`, then to kind `question` with empty subject/body. It is replaced by `queue_request` plus `messages::replay_fields` (`src/messages.rs`):

- the stored payload must parse as an object, carry a kind this client stages (`question` with a valid recipient and no `reply_to`, or `answer` with a UUID `reply_to` and no `recipient`), a string subject and a string body;
- the recomputed SHA-256 digest must equal the stored `outbox.digest`, so a tampered payload cannot be published under the original `message_id`;
- a row without replay fields is receipt-only; on a 404 the worker returns `QueueOutcome::Failed { code: "payload_unavailable" }` and the service marks it `failed` with that result. No defaults are ever sent.

Tests: `messages::tests::replay_fields_requires_an_exact_stored_payload` (valid, NULL, unparseable, wrong kind, digest mismatch) and `service::tests::a_consented_row_without_a_stored_payload_is_failed_not_replayed` (zero publishes, zero sessions, one receipt lookup, `failed`/`payload_unavailable`, payload NULL). `workers::tests::a_receipt_only_row_never_publishes_default_content` covers the worker gate, and `a_receipt_only_row_still_settles_from_a_found_receipt` proves a receipt-only row still accepts a found receipt.

### Medium 3 (pass 2): the stored payload outlived delivery — fixed

- `messages::mark_accepted` sets `payload = NULL`.
- `messages::mark_state` clears the payload for `failed` and keeps it for `uncertain`/`queued`.
- `messages::expire_queued` clears the payload (an expired row is never replayed).
- `messages::accept_held` no longer copies the held payload into the restored accepted row.
- `discard` deletes the held draft or queued row, so its payload goes with it; `hold_draft` moves the payload into `held_drafts` and out of the outbox in one transaction; `resubmit_commit` keeps it on the fresh queued row.
- A repeated `stage_remote` on an accepted row no longer reads the stored payload; it returns the command's own validated payload after digest equality, which is enough.
- `docs/retention.md` and `docs/removal.md` now state that outbox and held-draft payloads exist only until the row settles or is discarded, and that channel removal deletes the row and its payload. `docs/system.md` § Publish and replay and `docs/agents.md` § Portable command surface record the clearing and `payload_unavailable`.

Tests: `messages::tests::accepted_and_failed_rows_do_not_keep_a_replay_payload` (accepted, failed, uncertain kept, `accept_held` cleared), the extended `expiry_fails_only_past_due_consented_rows` (payload NULL), and the barrier tests above (non-consented failed row payload NULL).

### Low 4 (pass 2): a failed hold was swallowed — fixed

Both `DeferredKind::Resubmit` branches now propagate a `messages::hold_draft` or `messages::queue_entry` error as the journal error instead of `let _ = ...`. The same swallow in the `DeferredKind::Publish` consented-refusal branch was found in this pass and fixed the same way. `queue_resubmit_command` and `apply_queue_outcomes` already propagated with `?`.

### Self-review findings (this pass)

- Confirmed the service-side grant/logout barriers are defence in depth: a profile paused as `reauth_required`/`locked`/`offline` is skipped by the pass, and the operative revocation path is the server refusal, now tested at worker level. A membership refusal keeps the profile `connected` and records `channels.observed_state = membership_revoked` in the hold transaction, so later rows in that channel are held before any publish — the case the pass-2 finding described.
- Confirmed a held draft is never marked `failed`: `Held` always goes through `hold_draft`, and a hold failure returns the journal error with the row still in the outbox.
- Confirmed no stale-state or concurrent-write hole: the service thread is the only journal writer; the worker receives validated entries and writes nothing; the background pass re-reads each row by operation ID when applying outcomes.
- Confirmed privacy: `queue_values` selects identifiers, states, timestamps, reasons, results and ages only; held payloads, bodies and subjects never appear in listings, diagnostics or logs.

## Retests

- `cargo fmt --check`: pass.
- `cargo clippy --locked --all-targets -- -D warnings`: pass.
- `cargo test --locked --bin postquay`: 511 passed, 0 failed.
- `cargo test --locked --test journal_schema`: 2 passed (schema 1→7 upgrade, refusal of newer/unversioned/incomplete journals).
- `cargo test --locked --test service`: 27 passed.
- `cargo test --locked --test queue`: 1 passed (Linux disposable Secret Service + real server + loopback proxy; kill during send, kill before send, generation barrier, resubmit/discard, expiry, pre-write consent refusal).
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -- -D warnings`: pass.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -- -D warnings`: pass.
- `python3 scripts/verify.py`: exit 0; 25 harness runs, 655 passing result lines (including test-harness re-execs), 0 failures.

## Platform limits

Journal, barrier, consent, reconciliation and worker tests are portable and run on Linux natively here. The real-binary queue acceptance is `#![cfg(unix)]` and runs inside a disposable `dbus-run-session` + temporary `gnome-keyring-daemon`; it prints `SKIPPED: no disposable Secret Service` when those tools are absent. macOS and Windows were checked by strict cross-target Clippy only; native macOS/Windows queue and credential-store acceptance remains deferred to F-065. No environment-gated test hooks were added to the production binary (ruling R1); the clock, transport and expiry are injected.

## Evidence

- `git diff --stat` → 21 tracked files, 4,640 insertions, 145 deletions; new `src/schema_007.sql` (35 lines) and `tests/queue.rs` (809 lines).
- Focused: `cargo test --locked --bin postquay before_any_publish` → 4 passed; `cargo test --locked --bin postquay refusal_during_replay` → 1 passed; `cargo test --locked --bin postquay receipt_only` → 2 passed; `cargo test --locked --bin postquay replay_fields` → 1 passed; `cargo test --locked --bin postquay stored_payload` → 2 passed; `cargo test --locked --bin postquay accepted_and_failed` → 1 passed; `cargo test --locked --bin postquay expiry_fails` → 1 passed.
- Local schema stays 7 (`src/schema_007.sql`, `src/journal.rs`); server schema stays 6. `outbox.payload` remains an addition to the plan's SQL because the crash-before-POST replay and resubmit-from-stored-payload clauses require durable content; the review's clearing rule now bounds its lifetime.

Verdict: clean
