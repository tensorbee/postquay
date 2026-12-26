# S10 sprint review, pass 3 (Claude)

Branch: sprint/s10 at 0c93b56, diff s09..HEAD. Re-review after the DeepSeek fix pass (.claude/reviews/S10-sprint-fixes-1.md) of the six findings in .claude/reviews/S10-sprint-pass-2.md.

## Scope

| Story | State | Commit |
|---|---|---|
| F-053 Read-only legacy inventory | done | a10e882 |
| F-054 Legacy share adapter | done | 081774f |
| F-055 Idempotent history import | done | b9eafc5 |
| F-056 Cutover and rollback rehearsal | done | 4079c50 |
| Sprint review fixes | committed | 0c93b56 |

## Findings re-checked

1. S10-R8: `compare` in src/legacy/cutover.rs now matches a share message through import provenance, a `legacy_ingest` row with the same verified share digest, or a published `legacy_publish` message whose writer digest is recomputed from the journal (`adapter::published_manifest_digest`); a mismatch stays unmatched. A runbook-order test with live ingest in both directions reaches `parity_ok` and activates. Fixed.
2. S10-R9: activation is refused with `legacy_conflict {reason:"unresolved_replies"}` unless `--accept-unresolved N` equals the recorded count; accepted replies are quarantined as `missing_parent`. Tested both ways. Fixed.
3. S10-R10: tests/exit_s10.rs takes its baseline before the first inventory and any attach, never starts the adapter on the source share, and compares after the rollback export. Fixed.
4. Tests now cover the `pending_publication` refusal of local `history apply` and the `cutover_frozen` refusal of `channel start`. Fixed.
5. S10-R7a exception documented in docs/legacy-protocol.md. Resolved.
6. Non-UTF-8 share names are reported as `invalid_name` problems without name bytes. Fixed.

## Compatibility

Server migrations 001-015 unchanged, no 016; local 17-19 only, none edited by the fixes. Envelope version 1 unchanged; `features.legacy` is `{"enabled":false}` on non-legacy channels.

## Exit demonstration

`cargo test --locked -q --test exit_s10`: 1 passed in 0.59 s, Linux only, never skipped. It imports a synthetic channel twice with no duplicates, then freezes, imports the delta, checks parity and rolls back, and the source share snapshot is identical to the pre-inventory baseline.

## Verify

`python3 scripts/verify.py` rc 0, 1,547 tests passed, 0 failed. Windows x64 and macOS ARM64 strict Clippy rc 0.

## Residual gaps

F-065 native macOS (S11); Windows native out of scope (S11-O1); S10-O1 the real legacy layout is an unverified assumption, the read-only inventory against the real share is an operator step; S5-O1 live pilot and off-host restore; S9-O1 live host runs; desktop OS notifications; real age, Caddy and shellcheck not installed here; bind-mount aliasing of an export target is not detected.

Verdict: clean
