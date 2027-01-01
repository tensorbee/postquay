# S21 sprint review, pass 1

Reviewed code and evidence at `8658d32fee79310afb459fc38b9e96d67587955b` against the S21 catalogue. The sprint also carries forward the guide and backlog changes pulled from `main` before activation. The S21 changes leave legacy unfiltered reads available and require no database migration.

- F-101 and F-102 use the same authorised, bounded selection for focused resume and preview. The reviewed fixtures covered stale revisions, unresolved findings, missing evidence, visibility, read-only preview and CLI/MCP parity.
- F-103 exercised versioned Codex and Claude Code startup callbacks, duplicate delivery prevention, revoked sessions, opt-out and recovery after abrupt harness exit. The manual resume path remained available. The local daemon mediates startup, with no server-side launch.
- F-104 exercised a killed local daemon, a moved checkout and an offline publishing workstation. The measured comparison and permissions evidence are recorded in the [pilot](../../docs/sprints/as-built/S21/F-104.md).

The macOS peer test reproduced E0599 in an isolated Darwin-targeted compile. The scoped fix `33838b3` passed that compile. Full cross-checking stopped at the Linux GNU compiler's rejection of Darwin flags for the `ring` dependency. Native macOS and Windows execution and live model-backed harness sessions remain unverified.

`python3 scripts/verify.py` exited 0 on Linux. The gate passed workflow, Rust format, Clippy, build, 1,651 unit tests, integration tests, and the web test and embedded build checks. The Python suite recorded four tool-dependent skips, including unavailable shellcheck. The final ledger check passed with all four stories complete.

Verdict: clean
