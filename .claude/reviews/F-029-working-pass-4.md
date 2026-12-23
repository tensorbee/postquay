# F-029 working review, pass 4 (Claude microscope)

Reviewed: working tree on `sprint/s05` over a2b0ed1 after DeepSeek fix pass 3 (`.claude/reviews/F-029-working-pass-3.md`).

Scope: re-checked every pass 2 finding in code, then re-ran the full checks.

1. **Medium (elapsed reservation): fixed.** `reserve` treats a `reserved` or `uploading` row whose `expires_at` has passed exactly like `expired`: it resets to offset 0 with `reset_stage`, and the route clears the stage under the per-upload lock. The client re-reserves an entry once on `upload_expired` unless the outbox row has expired. Covered by a server unit test with an injected clock, the real-binary replay block and service tests.
2. **Medium (unpublished blobs unbounded): fixed.** The in-flight sum now includes `complete` uploads with no `message_attachments` row for their blob, using the existing `(channel_id, blob_id)` unique index.
3. **Low (worker disconnect): fixed.** A closed reply channel now goes through `resume_after_break`, keeping the spool copy and progress.
4. **Low (lock map growth): fixed.** `UploadLockGuard` releases the mutex, then removes the map entry under the map lock when only the map's reference remains, so a waiting holder keeps it.

Carried to F-030: the worker download transport still buffers the response; F-030 must stream into the cache on the file pool.

## Checks

- `python3 scripts/verify.py`: exit 0, 783 passed, 0 failed, including the 150 MiB broken-link resume test.
- Strict Clippy, `x86_64-pc-windows-gnu` and `aarch64-apple-darwin` with the Zig wrappers: pass.

Platform limit: native macOS and Windows acceptance remains F-065.

Verdict: clean
