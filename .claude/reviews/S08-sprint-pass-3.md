# S08 sprint review, pass 3 (Claude, fix verification)

Scope: `git diff s07..HEAD` plus the uncommitted sprint fix pass 1
(`.claude/reviews/S08-sprint-fixes-1.md`), checked in the code.

1. **High, fixed.** `retirements_feed` now pages by the secondary cursor
   `(retention_revision, message_id)` with a hard 100-record and 512 KiB bound
   and one look-ahead row, so a revision group of any size is delivered in
   bounded, contiguous pages and the server never holds a whole group in
   memory. It reports `next_after_message_id` and `complete_through_revision`
   (last revision minus one when a page stops mid-group). The client applies
   every page idempotently, raises `retirement_applied_revision` only to
   `complete_through_revision` (`MAX`, never lowered), keeps paging until
   `has_more` is false, refuses a page that would loop or end short of the
   server's revision, and after a restart resumes from the applied revision.
   Tests: two server tests (more than 100 records; more than 1 MiB), two client
   tests (split group across pages; restart mid-group), and
   `tests/retirement_convergence.rs::a_large_trim_pages_the_feed_and_clears_every_retired_copy`
   through the real worker and a disposable server.
2. **Low, fixed.** The trim job's error class for a revoked policy grantor is
   now `operator_revoked`; `policy_revoked` is gone from code and docs (one doc
   sentence says there is no separate word).

Migrations unchanged: server 013-015 and local 13-15 only, shipped files
byte-identical. Scope: F-044 to F-048 all done with as-built evidence. The exit
demonstration `tests/exit_s08.rs` passes and is not skipped.

Evidence (my runs): `python3 scripts/verify.py` exit 0, 1332 passed 0 failed;
strict Windows `x86_64-pc-windows-gnu` and macOS `aarch64-apple-darwin` cross
Clippy exit 0.

Residual gaps: F-065 native macOS and Windows acceptance; S5-O1 live pilot and
off-host restore (operator runbook); real `age`, Caddy and shellcheck not run;
`stale_generation` drafts discard-only; a device that never probes a tombstone
keeps the old local name.

Verdict: clean
