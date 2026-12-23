# F-028 working review, pass 4 (Claude microscope)

Reviewed: working tree on `sprint/s05` over 086226f after DeepSeek fix pass 3 (`.claude/reviews/F-028-working-pass-3.md`).

Scope: re-checked every pass 2 finding in code, then re-ran the full checks.

1. **Medium (size and quota before any read): fixed.** `RealFs::inspect` is now stat-only: symlink and type refusal, canonical root and path, size and mtime. Per-file, per-message, count and scope bounds are refused before any byte is read. `copy` refuses a non-regular or changed source, hashes the source (read 1), copies while hashing (read 2), fsyncs and renames, then re-stats; any difference is `attachment_changed`. Staging records the copied digest with a reserved-size guard.
2. **Low (dropped removal): fixed.** `FilePool::remove` unlinks synchronously when the queue is full or closed, and `spool::release` deletes rows before files.
3. **Low (recheck before commit): fixed.** `PendingAttach` rechecks `sessions.check`, `bindings::validate_session_context` and `paused` before the commit, releasing the reservation on refusal.
4. **Nit: fixed.** `orphaned` is documented as reserved for F-029 and F-030; the schema 8 CHECK is unchanged.

DeepSeek's own pass 3 fixes are also sound: root canonicalisation for symlinked parents, re-stat after rename, the corrected Unicode note and the expired-send lifetime test.

## Checks

- `python3 scripts/verify.py`: exit 0, 736 passed, 0 failed.
- Strict Clippy, `x86_64-pc-windows-gnu` and `aarch64-apple-darwin` with the Zig wrappers: pass.

Platform limit: native macOS and Windows attachment acceptance remains F-065.

Verdict: clean
