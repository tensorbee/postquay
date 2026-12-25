# F-051 working review, pass 3 (DeepSeek, microscope on the working diff)

Reviewed: the uncommitted F-051 working diff on `sprint/s09` over `b464b39`. This pass changes `src/session.rs`, `src/wake.rs`, `src/service.rs`, `src/bindings.rs`, `tests/wake.rs`, `README.md`, `docs/agents.md`, `docs/system.md`, `docs/delivery.md` and `docs/hld/16-development-backlog.md`; every other F-051 path from pass 1 is unchanged, `src/schema_016.sql` is untouched and remains the only migration (S9-R1), and no server migration is added. Checked against `.claude/plans/F-051-design.md` and S9-R1, S9-R2, S9-R3, S9-R5, S9-R6, S9-R8.

## Scope

Both findings in `.claude/reviews/F-051-working-pass-2.md`:

1. A session approved before the wake must never mark `session_started_at` or set `verified_at` for a later wake.
2. A claim must verify only a `launched` wake, claimed inside `max_runtime_seconds` by a session approved at or after `wake_requested_at`; `claimed_at` itself stays a stage.

Everything else in the pass-1 implementation is intact: local 16 only, fixed `Command` launcher with no shell, null stdio, binding-root `cwd`, own process group and runtime kill, supervisor as the only spawner, stage writes that never roll back delivery, cancellation on stop/revoke/disable, content-free records/status/view, and the `W`/`D`/`R` terminal surface.

## Issues found and fixed

- **Medium (pass-2 finding 1).** `authorize_session` wrote `session_started_at` for every request of the binding, so a session that was already running before `wake_requested_at` marked and verified a later wake. Fixed by recording when a session is approved: `session::Grant` now carries `issued_at_millis` (set once in `Sessions::create`, never taken from a payload), and `wake::record_session_started(connection, binding_id, issued_at_millis)` marks a record only when `wake_requested_at <= issued_at_millis`. A session approved after the wake but outside the runtime window still marks the stage but never verifies, as S9-R3 requires. Millisecond precision is used because second-truncated epoch comparison would let a session approved in the same second as the wake count as later (observed as a real flake while writing the test). The claim path carries the same value through `DeferredKind::Claim`.
- **Medium (pass-2 finding 2).** `record_claimed` set `verified_at` for any claim on a record with a `wake_requested_at`, regardless of outcome or age. Fixed so the verification branch requires `wake_outcome = 'launched'`, `wake_requested_at <=` the claiming session's issue time, and `claimed_at - wake_requested_at <= max_runtime_seconds`. `claimed_at` is still written for any real claim report on a running channel; a claim after `failed`, `timeout`, `cancelled`, `rate_limited`, `unsupported_host`, a pre-existing session or a long-past launch writes the stage only.
- **Documentation drift found while tracing the clauses.** `README.md`, `docs/agents.md` § Wake policy, `docs/system.md` (schema and stage-hook sections), `docs/delivery.md` drill 7 and `docs/hld/16-development-backlog.md` described only "a session inside the runtime window". They now state the two-part rule: the session must be approved at or after the wake request, and verification additionally needs authentication inside `max_runtime_seconds`; claims verify only a launched wake inside that window. No ledger status changed.
- **Test hygiene.** The new pre-existing-session test starts a real long-running session child; it is wrapped in a `PollingSession` guard that writes its stop file, waits for a clean exit and kills it only as a last resort, so a failed assertion leaves no child behind.

No other defect was found. Deliberately unchanged: a launch already submitted to the supervisor before a stop/disable/revoke can still run and its report can set `launched` after the cancellation; the launch cannot be recalled and this matches the documented stop switch (residual risk below). A session that authenticates in the sub-millisecond window before the supervisor's `launched` report marks the stage without verifying because the verification query requires `launched`; that fails safe (under-reports, never over-claims).

## Tests

Failing-first evidence: with the causal-window SQL temporarily reverted to the pass-2 form (then restored), `a_session_issued_before_the_wake_never_marks_or_verifies_it` and `a_claim_only_verifies_inside_the_wakes_causal_window` failed with assertion failures. Both pass with the fix.

New unit tests in `src/wake.rs`:

- `a_session_issued_before_the_wake_never_marks_or_verifies_it` — a session approved before the request leaves `session_started` at 0, `awaiting_session: true` and `verified: false`; a session approved after it marks and verifies.
- `a_claim_only_verifies_inside_the_wakes_causal_window` — claims after `failed` and `timeout` wakes, an hour after a `launched` wake, and from a session approved before the request all write `claimed_at` but never verify; a launched wake claimed in the window by a session approved after the request verifies.
- Updated `a_session_outside_the_wake_window_never_verifies` to pass the issue time; `session::tests::capabilities_are_hashed_and_never_stored` asserts the grant's issue time.

New integration tests in `tests/wake.rs` (Linux, real binary, synthetic disposable launcher only, no real host or credits):

- `a_session_started_before_the_wake_never_marks_or_verifies_it` — a manual session approved before the wake keeps polling `agent inbox`; the record keeps `session_started_at` NULL, `awaiting_session: true` and `verified: false`, then a session approved after the wake writes the stage and verifies.
- `a_session_launched_by_the_fixed_launcher_verifies_the_wake` — the operator-configured launcher runs `postquay session launch --binding … -- postquay agent inbox`, proving the wake→session chain end to end with no message-derived argument.

Extended the disposable-Secret-Service acceptance case: with the fixed launcher removed, a wake request records `failed`/`launch_failed` synchronously, the real claim report then writes `claimed_at` while `verified_at` stays NULL; the later launched wake and its claim still verify.

## Retests and evidence

- `cargo fmt --check` — rc 0.
- `cargo clippy --locked --all-targets -- -D warnings` — rc 0.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -q -- -D warnings` — rc 0.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -q -- -D warnings` — rc 0.
- `python3 scripts/verify.py` — rc 0; 1411 passed, 0 failed.
- Focused: `cargo test --locked wake::` 13 passed; `cargo test --locked --test wake` 6 passed (including `acceptance::remote_claim_reply_and_stop_write_honest_stages` inside the disposable Secret Service, no SKIPPED); `--test tui_wake` 1; `--test journal_schema` 2; `--test sync` 4; `--test service` 32; `--test lifecycle_admin` 1; `session::` 10. After the millisecond-precision fix the pre-existing-session integration test was run five times and the launcher-session test three times; all passed.

## Platform limits

Linux is the only platform with native wake, PTY and disposable-Secret-Service evidence. Windows x64 and macOS ARM64 are strict cross Clippy only; native launcher, process-group and PTY acceptance stays deferred to F-065. Windows termination is `Child::kill` (S9-R5 permits it; job objects are F-065). OS desktop notifications remain deferred and are recorded as a residual gap (S9-R2). No live host, credential, IdP or real message was used; every daemon and child the tests start is stopped by the test.

## Residual risks

- Verification means a session for the binding was approved after the wake request and authenticated inside the runtime window; it is not proof the host read the message.
- A launch already accepted by the supervisor can still run after a stop/disable/revoke; cancellation prevents later launches and records the reason on pending records.
- A supervisor report arriving after a cancellation can mark the already-submitted launch `launched`; unchanged from pass 1.
- `wake_records` keeps no foreign key to `messages`, so records survive a local trim; retention stays 500 per binding and 30 days.

Verdict: clean
