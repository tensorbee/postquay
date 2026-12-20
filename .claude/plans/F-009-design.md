# F-009, SQLite journal and schema baseline

## Scope

S01 durable local inbox. Change src/journal.rs, src/schema.sql, Cargo.toml, Cargo.lock and the shared sprint records.

## Design

Follow docs/system.md § Durable records and docs/agents.md § Portable command surface. Open a WAL journal with foreign keys. Install schema 1 atomically on an empty database and refuse unknown versions.

Use bundled SQLite. Scope message references and operation uniqueness by channel, and operations by author. Keep migration version changes inside the schema transaction.

Approved by Codex as sprint coordinator on 2026-12-20.

## Tests

Reopen twice, force an event failure after message insertion and check rollback. Reject future versions. Run scripts/verify.py on Linux. Record macOS and Windows separately when exercised.

## Risks

Keep original files on migration failure. No upgrade from external data or retention changes. Roll back the code on the sprint branch with the service stopped. Preserve existing journals for a compatible build.

## Documentation

Update README or docs/system.md with behaviour and limits. Record the demonstration against docs/hld/16-development-backlog.md § F-009 in the as-built entry.
