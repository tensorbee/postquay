# F-041 working review, pass 4 (Claude final review)

Reviewed: the working tree on `sprint/s07` after DeepSeek's fix pass 3, against pass 2's two findings, `.claude/plans/F-041-design.md` and S7-R1, S7-R2 decisions 8 to 16, S7-R3, S7-R6, S7-R9, S7-R11.

1. **Silent retry loop — fixed.** `run_job` records a step, file-deletion or rescan error through `record_failure`, which observes the remaining files off the writer and writes `failed` with a fixed `error_class` (`step_failed`, `file_delete_failed`, `rescan_failed`; anything else is normalised) and a content-free report, keeping the failing phase in the checkpoint. The job leaves the in-run retry set and resumes once at the next request or start (decision 13). A real-server Unix test shows an unremovable file reported honestly, no retry within the run, and completion with exactly one tombstone after a restart.
2. **Resume after live rows — fixed.** `verify` resumes at the first deletion table when rows remain and at `rescanning` for file-only failures; every resumable phase now resumes in place, and the stale failure report is cleared.

Retests run by me: `python3 scripts/verify.py` exit 0 (1157 passed, 0 failed); strict cross Clippy for `x86_64-pc-windows-gnu` and `aarch64-apple-darwin` exit 0. Migrations 001 to 011 are unchanged. Native macOS and Windows acceptance stays with F-065.

Verdict: clean
