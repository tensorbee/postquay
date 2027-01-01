# F-085 working review, pass 1

Reviewed the F-085 working changes on 2bdc1b4. The binary startup test passed against a loopback listener and a disposable SQLite directory. It checked configuration creation, owner-only permissions, readiness, issue of the first operator link, and restart after setup. Compose config validation confirmed the host loopback endpoint and one persistent data volume. The Docker daemon was inaccessible, so the container image remains untested.

The project onboarding tests exercised the normal CLI on a loopback server and in disposable local workspaces. Claude Code and Codex recognized synthetic MCP entries in their respective project files. Codex recognized the entry after the disposable workspace was explicitly trusted. The project configuration stayed intact on repeat setup.

The installed Antigravity CLI wrote its MCP fixture to the disposable account's per-user configuration. Its list command ignored each workspace-local candidate, so a file-only install would report success without configuring that CLI. The current onboarding path fails before writing Antigravity settings. The operator decision is open between an ACP session adapter and a locally verifiable native workspace MCP configuration. Antigravity acceptance remains open.

Verdict: changes requested
