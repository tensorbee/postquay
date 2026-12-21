# F-014, Service install and lifecycle

## Scope

S02 native daemon and live terminal. Depends on F-013. Affects src/service.rs, src/cli.rs, platform supervisor modules and lifecycle tests.

## Design

Follow docs/system.md § One service on each machine, docs/experience.md § First launch and § Day-to-day controls, and docs/agents.md § Operator workflow. Retain foreground operation. Add opt-in systemd user, launchd LaunchAgent and per-user scheduled task integration. Persist explicit manual stop and pause separately from channel switches under the service lock. Preserve preferences across restart.

Approved by Codex as sprint coordinator on 2026-12-21.

## Tests

On each disposable host install, start, pause, resume, stop, log in again, explicitly restart and uninstall. Exercise failed registration and repeated uninstall. Run scripts/verify.py and the native Linux checks. Per the operator decision on 2026-12-21, track macOS and Windows implementation gaps and native evidence in F-065 before packaging.

## Risks

Never enable startup as a side effect of tests on a real user account. Remove only owned registrations on rollback. Retain the journal and manual stop state. Stop the service before reverting the build. Preserve existing state for a compatible version.

## Documentation

Update the README and closest design with commands, platform limits and recovery. Record evidence for docs/hld/16-development-backlog.md § F-014 in the S02 as-built entry.
