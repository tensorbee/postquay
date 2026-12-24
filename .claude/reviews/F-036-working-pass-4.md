# F-036 working review, pass 4 (Claude final)

Reviewed: the working tree on `sprint/s06` over `fd1c9b4` after DeepSeek fix pass 3, against `.claude/reviews/F-036-working-pass-2.md`.

1. **In-progress job does not block the transfer (Medium) — fixed.** `commit_transfer` now calls `claims::promote_abandoned_effects_for_work` for each moved thread, then `claims::unreconciled_effect_for_work`, which refuses with 409 `effect_uncertain` while any effect in the thread is unresolved `uncertain` or still `intent`/`started`. The refusal rolls back the whole accept, including the side's approval and the promotion; the next claim re-promotes durably. Tests cover a live claim with a `started` effect, the same after lease expiry, and a commit after resolution.

Noted for the sprint review: DeepSeek observed an intermittent failure in the unchanged `tests/queue.rs::kill_during_and_before_a_send` (a held-draft resubmit racing the daemon's generation refresh). It did not recur in my verify run.

Retests by Claude: `python3 scripts/verify.py` exit 0, 1023 passed, 0 failed; Windows `x86_64-pc-windows-gnu` and macOS `aarch64-apple-darwin` strict cross Clippy clean. Native macOS and Windows acceptance remains F-065.

Verdict: clean
