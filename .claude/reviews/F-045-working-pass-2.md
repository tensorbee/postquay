# F-045 working review, pass 2 (integrator microscope)

Reviewed the uncommitted F-045 tree against `.claude/plans/F-045-design.md` and S8-R1, R2, R5, R8, R11 and R12.

- Local 13 matches S8-R1: it adds `remote_seq`, `evicted_at`, `eviction_reason`, `channels.retention_revision` and `local_trims` in one migration. There is no server migration, and no shipped migration was edited.
- `history_apply_command` consumes the one-use daemon preview. It refuses local-only, purged and revoked channels, recomputes the digest (`stale_preview` on a change), records `rows_done` before files and `completed` after, and reports counts without paths or content.
- `apply_local_rows` clears content per thread in short transactions and keeps placeholder rows. A cache file is deleted only when no retained thread references its path. Cache paths are per channel, message and file (`attachments::cache_file`), so they are never shared across channels. Attachment-only eviction resets rows to `remote`.
- Normal ingest uses `INSERT OR IGNORE`, so a placeholder is never overwritten (`src/sync.rs` test `a_placeholder_is_never_overwritten_and_keeps_its_remote_seq`; `tests/sync.rs` catch-up and repair after eviction). Only `rehydrate_thread` clears `evicted_at`.
- The server events `thread_id` filter keeps `max(retained_from_seq, visible_from_seq)` and the membership check. A thread with no visible event answers `content_unavailable`.
- Agent sessions are refused by the generic daemon gate. No clock hooks were added.

Integrator checks: `python3 scripts/verify.py` exit 0 (1264 passed, 0 failed); Windows and macOS strict cross-Clippy exit 0.

Verdict: clean
