# F-017, Real onboarding and service controls

## Scope

S02 native daemon and live terminal. Depends on F-014, F-016. Affects src/ui.rs, src/service.rs, local controls and interaction tests.

## Design

Follow docs/system.md § Identity and routing, docs/experience.md § First launch and § Day-to-day controls, and docs/agents.md § Operator workflow. Wire operator-only keyboard flows for local creation, binding, channel start and stop, global pause and resume. Display the actual service result and refresh selected IDs after each action.

Approved by Codex as sprint coordinator on 2026-12-21.

## Tests

Create and bind through keys. Exercise cancellation, narrow terminals, failure, pause and restart with one stopped channel. Confirm demo shortcuts have no live effects. Run scripts/verify.py and the native Linux checks. Per the operator decision on 2026-12-21, track macOS and Windows implementation gaps and native evidence in F-063 before packaging.

## Risks

Require explicit operator action. Never change agent session identity. Reconnect and reconcile uncertain outcomes before retry. No remote registration or invitation flows. Stop the service before reverting the build. Preserve existing state for a compatible version.

## Documentation

Update the README and closest design with commands, platform limits and recovery. Record evidence for docs/hld/16-development-backlog.md § F-017 in the S02 as-built entry.
