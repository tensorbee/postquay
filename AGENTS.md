# Postquay contributor instructions

Read [CLAUDE.md](CLAUDE.md) and [.claude/WORKFLOW.md](.claude/WORKFLOW.md) before changing code or tracked documentation. The workflow governs process for all contributors. Use the same F-IDs, plans, reviews and sprint records in every tool.

- Read [CURRENT_SPRINT](docs/sprints/CURRENT_SPRINT.md) first. Use `python3 scripts/sprint_workflow.py status` to see the ready queue.
- Claude slash commands live in `.claude/commands/`. Codex uses the generated equivalents in `.agents/skills/`. For example, invoke `$run-sprint` or `$design F-008`. A host without discovery can read the corresponding command file directly.
- Keep `skills/postquay` and `skills/postquay-coordinator` separate. They are product assets for the future live client. Development tasks must work without installing Postquay.
- Run `python3 scripts/verify.py` before final review. Use isolated worktrees for concurrent implementations. The sprint integrator owns the shared ledger. Avoid shared stashes and broad staging.
- Do not contact a live channel, deploy infrastructure, send messages, migrate data or publish a release as a side effect of a development task. Use synthetic data. Report untested platforms and services precisely.
