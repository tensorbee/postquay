# F-030 working review, pass 4 (Claude microscope)

Reviewed: working tree on `sprint/s05` over 15bb817 after DeepSeek fix pass 3 (`.claude/reviews/F-030-working-pass-3.md`).

Scope: re-checked every pass 2 finding in code, then re-ran the full checks.

1. **High (reclaimed blob still publishable): fixed.** Leases are read before the plan. Without an unexpired lease, `sweep_plan` moves each reclaimed upload from `complete` to `expired` with `blob_id = NULL` inside the same writer transaction that selects the blob, before any file is removed. A publish committed earlier has a `message_attachments` row and is never selected; a later one is refused 410 `upload_expired`. The in-flight bound no longer counts reclaimed uploads. The client resets the affected entries once on a publish `upload_expired` and re-uploads from the spool copy. Covered by server unit tests (reclaim, lease, publish expiry) and a service test (publish re-reserve).
2. **Low (try_send on hydration): fixed.** Cache jobs submitted from the worker use a blocking send; a test proves hydration succeeds while the queue is saturated.
3. **Process: resolved.** The integrator has rewritten `docs/sprints/as-built/S05/F-030.md`.

## Checks

- `python3 scripts/verify.py`: exit 0, 816 passed, 0 failed.
- Strict Clippy, `x86_64-pc-windows-gnu` and `aarch64-apple-darwin` with the Zig wrappers: pass.

Platform limit: native macOS and Windows acceptance remains F-065.

Verdict: clean
