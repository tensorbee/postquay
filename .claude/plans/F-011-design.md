# F-011, Local channels and workspace bindings

## Scope

S01 durable local inbox. Change src/bindings.rs, src/cli.rs, tests/service.rs and the shared sprint records.

## Design

Follow docs/system.md § Identity and routing and docs/agents.md § Portable command surface. Store local channel switches and memberships. Resolve canonical working directories by deepest component prefix and reject ties before any agent action.

Use explicit local registration and physical directories. Stopping a more specific binding must never fall back to a shallower one.

Approved by Codex as sprint coordinator on 2026-12-20.

## Tests

Exercise sibling worktrees, nesting, ambiguous and unknown paths. Restart with one channel stopped. Run scripts/verify.py on Linux. Record macOS and Windows separately when exercised.

## Risks

Reject inaccessible roots. No launcher capabilities until F-015. Roll back the code on the sprint branch with the service stopped. Preserve existing journals for a compatible build.

## Documentation

Update README or docs/system.md with behaviour and limits. Record the demonstration against docs/hld/16-development-backlog.md § F-011 in the as-built entry.
