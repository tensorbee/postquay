# F-042 working review, pass 4 (Claude final review)

Reviewed: the working tree on `sprint/s07` after DeepSeek's fix pass 3, against pass 2's two findings, `.claude/plans/F-042-design.md` and S7-R1, S7-R2 decisions 17 to 23, S7-R6 to S7-R11.

1. **Restore without an independent log — fixed.** Every restore now needs `--deletions PATH` or the typed `--no-independent-deletions`; neither is `deletions_unavailable` and both together are refused. The report carries `deletions_independent`, the unverified choice is warned about, and the runbook and docs say so.
2. **Tombstone route privacy — fixed.** A live channel answers `present` only to an account with an active membership in it; anyone else gets the uniform 404, which the client already holds as `membership_revoked` without cleanup. The tombstone branch stays organisation-scoped.

Retests run by me: `python3 scripts/verify.py` exit 0 (1186 passed, 0 failed); strict cross Clippy for `x86_64-pc-windows-gnu` and `aarch64-apple-darwin` exit 0. No migration file outside local 12 changed. Native macOS and Windows acceptance stays with F-065.

Verdict: clean
