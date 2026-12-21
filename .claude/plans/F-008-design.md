# F-008, Separate demo and production entry points

## Scope

S01 durable local inbox. Change src/main.rs, src/cli.rs, src/domain.rs, tests/cli.rs and the shared sprint records.

## Design

Follow docs/system.md § One service on each machine and docs/agents.md § Portable command surface. Route demo explicitly. Parse commands before constructing App and return a v1 error envelope for unsupported operations.

Use demo as the sole sandbox command. Reserve tui for the daemon client. Invalid commands must omit raw input from diagnostics.

Approved by Codex as sprint coordinator on 2026-12-20.

## Tests

Compare help, unsupported and nonterminal demo exits with the existing preview tests. Run scripts/verify.py on Linux. Record macOS and Windows separately when exercised.

## Risks

Old implicit demo invocations must use demo. No daemon yet. Roll back the code on the sprint branch with the service stopped. Preserve existing journals for a compatible build.

## Documentation

Update README or docs/system.md with behaviour and limits. Record the demonstration against docs/hld/16-development-backlog.md § F-008 in the as-built entry.
