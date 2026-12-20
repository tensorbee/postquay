# F-010, Run one foreground daemon per user

## Scope

S01 durable local inbox. Change src/service.rs, src/cli.rs, tests/service.rs and the shared sprint records.

## Design

Follow docs/system.md § One service on each machine and docs/agents.md § Portable command surface. Lock a private local directory before opening SQLite or replacing a stale Unix socket. Serve serial versioned requests with bounded reads and stop cleanly.

Use one service per private state directory with a per-user default. Acquire the process lock before cleanup. Expose no TCP listener.

Approved by Codex as sprint coordinator on 2026-12-20.

## Tests

Race a second writer, query status, kill the owner and reconnect after restart. Run scripts/verify.py on Linux. Record macOS and Windows separately when exercised.

## Risks

Fail closed without private state or supported IPC. Native Windows pipes and peer credentials belong to F-013. Roll back the code on the sprint branch with the service stopped. Preserve existing journals for a compatible build.

## Documentation

Update README or docs/system.md with behaviour and limits. Record the demonstration against docs/hld/16-development-backlog.md § F-010 in the as-built entry.
