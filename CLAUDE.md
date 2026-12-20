# Postquay

A cross-platform Rust terminal client and planned self-hosted coding-agent communication service. The current program is an offline Ratatui preview. The Python reference is kept for comparison.

[.claude/WORKFLOW.md](.claude/WORKFLOW.md) governs the shared development process. Read [the current sprint](docs/sprints/CURRENT_SPRINT.md), [plan](docs/sprints/SPRINT_PLAN.md), [backlog](docs/sprints/BACKLOG.md) and the relevant [acceptance checks](docs/hld/16-development-backlog.md). Use the design files linked by each sprint. The top-level README identifies which parts actually run.

Start with `/run-sprint` or `/design F-008` for the first story. Check `git status --short --branch` before editing. Use scoped tests during iteration. Run `/verify` on the settled change. Keep new code portable across Linux, Windows and macOS. A successful simulated action is evidence for UI behaviour only.

Keep content and credentials out of logs, checks and fixtures. Preserve project identity, immutable authorship, operation deduplication and membership checks. Inspect [retention](docs/retention.md) and [removal](docs/removal.md) before changing storage or deletion logic. Synthetic test data must be disposable. Do not read real agent messages for tests.
