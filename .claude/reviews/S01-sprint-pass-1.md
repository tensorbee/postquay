# S01 sprint review, pass 1

Codex reviewed the cumulative changes from s00 through e291aab on sprint/s01 and the F-012 evidence clarification. The inherited S11 installer and updater additions are planning material only. Reviewed the story diffs, new modules, locked dependencies, CLI entry points, documentation, tests and completion records.

## Acceptance and recovery

- F-008 retains the offline Ratatui tests and requires explicit demo. Bare invocation and unsupported commands return versioned errors. The former implicit preview and tui entry are intentionally retired.
- F-009 creates schema 1 on blank storage. Two reopens, transactional rollback, unrelated database refusal, future versions and cross-channel parent rejection passed. Existing prototypes had no persistent data to upgrade.
- F-010 locks before SQLite and endpoint recovery. Duplicate ownership, wrong protocol, wrong response ID, unsafe paths, stop and abrupt restart passed.
- F-011 resolves canonical components in disposable Git worktrees. Identical binds reuse IDs, ties fail closed and a nested stopped binding stays stopped across restart.
- F-012 replayed publishes_questions_and_answers_with_scoped_receipts_and_replay via the verification suite. The first CLI output was discarded and the daemon killed. The sender receipt and recipient inbox agreed after restart. The other channel remained stopped. A second binding answered the question, replay recovered stable IDs, changed content failed and the two messages survived a subsequent graceful restart. Ordering follows event sequence.

## Verification and residual scope

Linux x86_64, Python 3.11 and Rust 1.100.1. The local scripts/verify.py gate passed with ten workflow tests, four Python preview tests and 63 Rust tests including 21 Unix service cases. Ledger checks, adapter drift, formatting, strict Clippy, locked build and whitespace checks passed. Host execution was needed for local Unix sockets. No live services were contacted.

No outstanding S01 findings. The journal holds synthetic plaintext. The local user is trusted and the CLI resolves one workspace per invocation. Peer controls, Windows pipes and expiring grants belong to S02. macOS and Windows execution remain unverified. Large results fail explicitly at the documented bounds. No remote delivery, migration or release was tested.

Verdict: clean
