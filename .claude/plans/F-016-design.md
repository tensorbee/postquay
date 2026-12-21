# F-016, Live channel list and thread browser

## Scope

S02 native daemon and live terminal. Depends on F-012, F-015. Affects src/cli.rs, src/ui.rs, service snapshot API and terminal tests.

## Design

Follow docs/system.md § One service on each machine, docs/experience.md § First launch and § Day-to-day controls, and docs/agents.md § Operator workflow. Add a production tui client separate from demo. Read real daemon snapshots without blocking input. Keep channel and thread selection by immutable ID. Display stale state on disconnect and allow reconnect. Escape untrusted terminal controls.

Approved by Codex as sprint coordinator on 2026-12-21.

## Tests

Run two views against synthetic state. Close one and query the daemon. Disconnect, reconnect and resize through narrow layouts with NO_COLOR. Exercise keyboard exit and restoration. Run scripts/verify.py and the native Linux checks. Per the operator decision on 2026-12-21, track macOS and Windows implementation gaps and native evidence in F-063 before packaging.

## Risks

Disable mutations on stale data. Closing a terminal must not stop the daemon. No demo fallback or onboarding mutations yet. Stop the service before reverting the build. Preserve existing state for a compatible version.

## Documentation

Update the README and closest design with commands, platform limits and recovery. Record evidence for docs/hld/16-development-backlog.md § F-016 in the S02 as-built entry.
