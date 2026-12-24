# F-043 working review, pass 2 (integrator microscope)

Scope: the uncommitted F-043 diff on sprint/s07 against `.claude/plans/F-043-design.md` and rulings S7-R1, R2 (32/33/35/36/38), R11 and R12.

Checked:
- No migration added (S7-R1); no production clock hook (S7-R11). Fixture edits move `restore_deadline` and `authenticated_at` on the stopped server.
- CLI: archive, restore and purge never accept `--yes`; a missing or wrong phrase is `confirmation_required` (exit 2), and the server re-checks the phrase. Detach and reattach take typed `DETACH`/`REATTACH` or `--yes` on a non-terminal. Help text states `--export` carries send fields and the staged manifest only, never attachment bytes.
- Lifecycle mutations run through `mutation_with_recovery` with an operation ID, so an unconfirmed outcome is exit 7 and nothing is queued locally.
- Terminal (S7-R12): global `Y` opens the lifecycle view; `A`, `O`, `P` preview only inside it and are matched before the global `P` pause; `R` re-reads; `L` is the persistent detach. The phrase form never pre-fills the phrase, and only the exact phrase submits.
- Server status additions are content-free counts and residual fields; invitation and device queries use existing columns.
- Exit demonstration `tests/exit_s07.rs` runs under a disposable Secret Service (not skipped on this host; 1 passed). The laptop goes offline before archive, archive, one restore and the purge happen with the desk, a pre-purge backup restored with `--deletions` serves none of the purged content, a reused name gets a new ID, and the returning laptop's stale send is quarantined `channel_purged`, never published, and the old channel is not recreated.

Verification: `python3 scripts/verify.py` exit 0, 1199 passed, 0 failed. Windows x64 and macOS ARM64 strict cross Clippy pass. Native macOS and Windows acceptance remains F-065.

No findings.

Verdict: clean
