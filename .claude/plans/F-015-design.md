# F-015, Bind CLI sessions to approved projects

## Scope

S02 native daemon and live terminal. Depends on F-011, F-013. Affects src/bindings.rs, src/service.rs, src/cli.rs and session tests.

## Design

Follow docs/system.md § Identity and routing, docs/experience.md § First launch and § Day-to-day controls, and docs/agents.md § Operator workflow. Use operator-approved session launch with a protected local handle. Pin binding, channel generation, agent, instance, expiry and allowed actions. Revalidate current membership before effects. Deny ambient workspace fallback for agent calls.

Approved by Codex as sprint coordinator on 2026-12-21.

## Tests

Run two tools in the same checkout with different grants. Try overrides and TUI selection changes, then expire, revoke and restart. Re-run the local exchange under launched sessions. Run scripts/verify.py and the native Linux checks. Per the operator decision on 2026-12-21, track macOS and Windows implementation gaps and native evidence in F-063 before packaging.

## Risks

Fail closed after lost handles or restart. Require fresh approval. No remote sign-in or long-lived secrets in arguments or logs. Stop the service before reverting the build. Preserve existing state for a compatible version.

## Documentation

Update the README and closest design with commands, platform limits and recovery. Record evidence for docs/hld/16-development-backlog.md § F-015 in the S02 as-built entry.
