# S09 sprint review, pass 3 (Claude, recheck after fixes 1)

Reviewed: the S09 fix diff over 6650ee4 (18 files) against the seven rulings in `.claude/reviews/S09-sprint-pass-2.md`, and DeepSeek's `.claude/reviews/S09-sprint-fixes-1.md`.

1. High, fixed. `wake::apply_report` no longer touches a record whose outcome is `cancelled`. `WakeSupervisor::cancel` sends a sequenced control message; the supervisor applies cancellations before new spawns, kills matching running children with `kill_tree`, drops launches submitted before the cancellation, and sends no report for them. Every cancellation call site in `src/service.rs` (binding disable, session revoke, channel stop, archive and purge, profile revoke and logout) calls it after the journal write. `tests/wake.rs` passed 7/7 in five DeepSeek runs and three of mine.
2. Medium, fixed. The service children in `tests/tui_retention.rs` and `tests/tui_wake.rs`, and the raw server children in `tests/auth.rs` and `tests/credential_store.rs`, are held by drop guards that stop and reap them on panic.
3. Medium, fixed. `docs/agents.md`, README.md and docs/system.md describe the content-free `wake status` block.
4, 6, 7. Low, fixed with tests: `cancel_profile` cancellation with its reason; a local trim keeps the wake record as IDs and timestamps; logout cancels with `profile_logged_out`; waits across archive and purge return their documented errors.
5. Low, fixed. An inbox request without `limit` returns up to 100 items with `next_cursor` and `head_seq`; the help, docs and contract fixture match.

Migrations: server 001-015 and local 001-016 unchanged (`git diff --stat src/server/schema/ src/schema_0*.sql` is empty).

Exit demonstration: `tests/exit_s09.rs` passes the five profiles on one channel and is never skipped.

Evidence: `python3 scripts/verify.py` rc 0 with 1421 passed and 0 failed; Windows and macOS strict cross Clippy rc 0.

Residual gaps: F-065 native macOS and Windows; S5-O1 live pilot and off-host restore; S9-O1 live host runs (Antigravity and OMP blocked, not installed); desktop OS notifications; Windows kills only the launcher, not a job object; abandoned waits hold a slot for up to 300 s; the messages (channel_id, thread_id) index; real age, caddy and shellcheck not installed; stale_generation drafts discard-only.

Verdict: clean
