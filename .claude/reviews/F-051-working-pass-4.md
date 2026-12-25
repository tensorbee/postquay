# F-051 working review, pass 4 (Claude, recheck of pass-3 fixes)

Reviewed: the F-051 working diff after DeepSeek fix pass 3, against the two findings in `.claude/reviews/F-051-working-pass-2.md`.

1. Fixed. `session::Grant` carries `issued_at_millis`, set when the session is created. `wake::record_session_started` marks a record only when `wake_requested_at` (to the millisecond, from the same `strftime('%Y-%m-%dT%H:%M:%fZ')` clock) is at or before the grant's issue time, and verifies only a `launched` record inside `max_runtime_seconds`. A session that was already running before the wake neither marks nor verifies it.
2. Fixed. `wake::record_claimed` still writes the `claimed` stage, but verifies only when the wake is `launched`, the claiming session was issued at or after `wake_requested_at`, and the claim landed within `max_runtime_seconds`. Failed, timed-out, cancelled and late claims never verify.

New tests cover both (DeepSeek reverted the SQL to confirm they fail first). Migration 016 remains the only migration; server and local 001-015 unchanged.

Separate finding outside F-051: `tests/server_uploads.rs::offset_checked_upload_publish_and_download` failed once under full-suite load with "Broken pipe" because the server answered 413 and closed before the client finished writing the 140 KiB body. The test now also accepts a broken pipe or connection reset as the refusal; it is committed separately.

Evidence: `python3 scripts/verify.py` rc 0 with 1411 passed and 0 failed; Windows and macOS strict cross Clippy rc 0.

Verdict: clean
