# S05 sprint review, pass 3 (integrator final)

Reviewed `sprint/s05` at `505f470` plus the uncommitted sprint fixes recorded in `.claude/reviews/S05-sprint-fixes-1.md`, checked in the code against pass 2.

1. **High, fixed.** `bearer_download` and the chunk and completion calls use `streaming_agent()`: no overall deadline, 30 s connect and per-read/write idle timeouts, redirects still 0. A body read error maps to `ServiceUnavailable`; the worker resumes with `Range` from the durable offset. Tests cut a body mid-stream and resume, and stall a body past the idle timeout.
2. **Medium, fixed.** The global `TimeoutLayer` is replaced by per-route timeouts: chunk 120 s, completion 600 s, every other route 10 s (route-table test). The worker maps 408/502/503/504 on chunk and completion to retryable `Unavailable`. Completion is idempotent (`state == 'complete'` returns the stored result) and serialised per upload, so a client retry after a 30 s idle timeout during a long server-side hash converges rather than duplicating work.
3. **Low, fixed.** `unreferenced_staged` also keeps a spool row referenced by `upload_progress.spool_id`.
4. **Low, fixed.** The 80 s CLI budget and the 600 s daemon hydration deadline are documented; a test checks a second call reports progress.
5. **Medium, fixed for S05 and carried.** The restore report carries `channel_heads` (IDs and heads only); `deploy/README.md` and `docs/digitalocean.md` state that existing devices are ahead of a gap-restored server and must re-enrol with a fresh journal profile until F-042; F-042's acceptance now requires regression detection. No client sync change, no migration.

Checks I ran: `python3 scripts/verify.py` exit 0, 887 passed, 0 failed; cross Clippy for x86_64-pc-windows-gnu and aarch64-apple-darwin clean. Exit demonstration evidence from pass 1 stands; the touched upload, download and backup tests pass in this run.

Residual gaps (external or carried, not defects): S5-O1 live DigitalOcean pilot and off-host restore (operator-run); real `age`, `caddy`, `shellcheck` not installed here; F-065 native macOS and Windows acceptance; S07 deletion records and F-042 restore regression; S08 retention; the messages `(channel_id, thread_id)` index from S04.

Verdict: clean
