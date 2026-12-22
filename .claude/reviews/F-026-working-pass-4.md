# F-026 working review, pass 4 (Claude microscope)

Scope: DeepSeek fix pass 3 against the pass 2 findings.

## Pass 2 findings

1. **High, background replay skipped the barriers. Fixed.**
   - `prepare_queue_entries` now calls `barrier_for` on the service thread before any worker job is built.
   - A barred consented row moves to `held_drafts` and is never submitted.
   - A barred row without consent goes out with `replay = None`, so it is reconciled by receipt only.
   - There is one service test per barrier, and each injected remote sees zero publish calls.
2. **Medium, replay with default content. Fixed.** `QueueReconcileEntry.replay` is an `Option`. A consented row with a missing or broken payload, whose receipt is missing, becomes `failed` with result `payload_unavailable`. The worker never builds defaults.
3. **Medium, payload outlived delivery. Fixed.**
   - `mark_accepted` and `expire_queued` set `payload = NULL`.
   - `accept_held` inserts the accepted outbox row without a payload.
   - Discard deletes the held or queued row.
   - The retention and removal docs now state how long the payload lives.
4. **Low, swallowed hold error. Fixed.** The resubmit and publish branches propagate the journal error.

## Residual (accepted)

`prepare_queue_entries` leaves a row in the queue when its hold write or its journal read fails. The next pass retries it, and the row is never replayed. This is intended.

## Checks I re-ran

- `python3 scripts/verify.py`: exit 0, 655 test result lines passed, 0 failed.
- Strict Clippy for Windows x86_64 and macOS aarch64, with the Zig wrappers: pass.

Verdict: clean
