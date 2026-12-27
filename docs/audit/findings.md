# Findings

Status is one of: open, in progress, fixed pending review, independently verified, rejected with evidence, optional deferred, blocked. Severity follows the [reviewer brief](reviewer-brief.md).

| ID | Severity | Finding | Source | Status | Fix and test |
|---|---|---|---|---|---|
| PQ-001 | P2 | A stop signal just after `server ready` killed the server without its ordered shutdown, because it began listening for signals only after saying it was ready | baseline: `serve_sigterm_exits_cleanly` failed once in 77 programs | fixed pending review | `src/server/shutdown.rs`, `src/server/mod.rs`; `tests/server.rs::a_signal_right_after_the_ready_line_still_exits_cleanly` fails before, passes after |
| PQ-002 | P3 | Test helpers failed at random when a command exited before reading its input | baseline: CI on pull request 4 | fixed pending review | 21 test files; commit `Let test commands exit before reading their input` |
| PQ-003 | P2 | Two skills installs at once: the second gave up after 2 seconds and reported that a file could not be written | baseline: CI on `main`, Intel Mac | fixed pending review | `src/skills.rs` waits 30 s and says another command is running; `tests/skills.rs::an_install_waits_for_another_one_to_finish` |
