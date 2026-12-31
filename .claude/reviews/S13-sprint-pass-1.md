# S13 sprint review, pass 1

Reviewed the integrated local task memory and recovery changes at `81d714b` against tag `s12`. The active milestone is recovery after an abrupt restart without a Postquay account, profile or server.

- F-070 (`45d8bd7`) keeps a task brief, attributed event history and durable replay receipts in the approved local project. The regression proves rollback of an interrupted event insert, bounded paging, isolation across bindings and recovery after a forced daemon kill.
- F-071 (`694e332`) preserves separate worktree attribution and competing brief edits. Resume checks Git state and missing references against the selected checkout. The keyboard task picker supports setup and resume at 64 × 20.
- F-072 (`a8fdc56`) integrates opted-in Stop checkpoints in Claude Code and Codex through the ordinary scoped write path. Manual save and resume remain usable in a fresh session with capture off.
- F-073 (`81d714b`) adds personal preference controls, task archive and revision-bound removal, and the recovery path in both HTML guides.

The exit walkthrough used the installed Claude Code 2.1.358 and Codex CLI 0.179.0 on Linux x86-64, with disposable homes and model-provider responses isolated to loopback. Claude Code saved a brief, decision and normal-turn checkpoint. A later Claude Code turn and the daemon were killed while its latest summary was waiting. A fresh approved Codex session received the brief and saved decision and checkpoint, Git confirmed the edited file, and the required check was identified as outstanding. The interrupted turn's summary was absent. The walkthrough also exercised Codex's normal checkpoint hook, explicit save and resume, operator pause and project-local hook discovery.

Both HTML guides were refreshed and checked offline. Chrome opened the new sections through the keyboard at narrow and desktop widths and axe reported no violations in those sections. The compact terminal walkthrough covered preference editing, task removal confirmation and cancellation, resize and return to the original screen. The local snapshot test recovered task and personal preference records in an empty serverless state directory and showed the saved copy's recovery boundary.

The integrated Linux x86-64 verification gate exited zero after running all 78 Rust targets, including 1,751 unit tests, 33 updater tests and the four task-memory integration cases. The web gate passed all 91 tests with generated build parity. Workflow, skill drift, Python checks, formatting, Clippy, build and the diff checks passed. Four Python cases skipped for missing ShellCheck and Caddy. The server schema stays at 31; the local journal upgrades through schemas 23–25. The feature and sprint evidence covers simulated process termination, an offline snapshot restore and installed Linux host versions. Native macOS, physical power-loss recovery and real provider traffic remain unverified.

Verdict: clean
