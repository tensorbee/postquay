# F-013, OS-specific IPC and storage

## Scope

S02 native daemon and live terminal. Depends on F-010. Affects src/service.rs, src/ipc, Cargo.toml and tests/service.rs.

## Design

Follow docs/system.md § One service on each machine, docs/experience.md § First launch and § Day-to-day controls, and docs/agents.md § Operator workflow. Preserve the version 1 CLI, schema 1 and single lock. Extract bounded transport from service dispatch. Authenticate both endpoints via UID on Linux and macOS and user SID on Windows. Use a local-only named pipe with explicit ACLs and a private state root. Use a short private endpoint for long Unix roots.

Approved by Codex as sprint coordinator on 2026-12-21.

## Tests

Start two instances in disposable state. Exercise allowed and denied peers, long and Unicode paths, stale endpoints, conflicting files, crash recovery and S01 exchange on each OS. Run scripts/verify.py and the native Linux checks. Per the operator decision on 2026-12-21, track macOS and Windows implementation gaps and native evidence in F-063 before packaging.

## Risks

Refuse unverifiable peers before reading sensitive data. Never remove arbitrary files. No automatic startup in this story. Stop the service before reverting the build. Preserve existing state for a compatible version.

## Documentation

Update the README and closest design with commands, platform limits and recovery. Record evidence for docs/hld/16-development-backlog.md § F-013 in the S02 as-built entry.
