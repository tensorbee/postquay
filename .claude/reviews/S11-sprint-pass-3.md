# S11 sprint review, pass 3 (Claude)

Branch: sprint/s11 at 4ea0d4c, diff s10..HEAD. Re-review after the DeepSeek fix pass (.claude/reviews/S11-sprint-fixes-1.md) of the findings in .claude/reviews/S11-sprint-pass-2.md.

## Scope

| Story | State |
|---|---|
| F-058 Terminal accessibility and fault handling | done, a971a40 |
| F-059 Operational drills and diagnostic redaction | done, d8c0a8b |
| F-065 Native macOS acceptance (Windows deferred, S11-O1) | done, 4180d1c and d796a43; native macOS pending CI |
| F-057 Cross-platform packaging and upgrades | done, f74408e |
| F-061 One-command installation | done, c5856ab |
| F-062 Self-update and rollback | done, 68ac7cb |
| F-060 Release candidate and HTML user guide | done, 6376c7e |
| Sprint review fixes | committed 4ea0d4c |

## Findings re-checked

1. S11-R12: `acquire_update_lock` no longer deletes a staging directory named by a non-terminal `pending.json`; stale staging is cleaned only after recovery. Resume re-verifies the staged files from disk and never re-downloads. tests/exit_s11.rs kills the updater after the `staged` and `replaced` writes and proves recovery and a later update. Fixed.
2. The applied rotation sequence is persisted and a rotation through `self update` is tested. Fixed.
3. S11-R13: the installer merges the existing trust store, never un-revokes, needs `--replace-trust` to replace it and `--allow-downgrade` for a lower `release_seq`. Fixed.
4. Uninstall stops this install's running service and removes only the managed login unit. Fixed.
5. S11 tests leave no temporary homes, mirrors or keys behind. Fixed.
6. `JOIN` added to the help overlay. Fixed.
7. `tests/macos_drill.rs` replaced by the suites the macos-native CI job runs; recorded in docs/native-macos.md and the release candidate. Accepted.
8. The F-058 signal handler saves and restores `errno`. Fixed.

## Compatibility

Server migrations 001-015 unchanged with no 016; local 1-19 unchanged with no 20. Envelope version 1 unchanged.

## Exit demonstration

On Linux, tests/exit_s11.rs passes with no skip path: install through packaging/install.sh from a file:// mirror, `--version` and `doctor`, update keeping a running channel, a stopped channel and a queued message, recovery after kills at the requested, staged and replaced phases, rollback, refusal of a tampered archive and expired metadata, installer rerun and uninstall keeping data. macOS runs the same suites in the macos-native CI job and is pending until it runs (S11-O4). Windows is out of scope (S11-O1).

## Verify

`python3 scripts/verify.py` rc 0 with 1,651 tests passed and 0 failed; `sh -n` and `dash -n` on packaging/install.sh clean; macOS ARM64 and Windows x64 strict Clippy rc 0.

## Residual gaps

S11-O3 production key ceremony, Apple signing and notarisation, install URL and DNS; S11-O4 macOS CI and the desktop runbook; Windows native (S11-O1); S10-O1 real legacy layout; S5-O1 live pilot and off-host restore; S9-O1 live coding-host runs; desktop OS notifications; shellcheck, age and Caddy not installed here. The release decision is conditional and nothing is shipped.

Verdict: clean
