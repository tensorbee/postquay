# F-103 · Opt-in briefing on supported harness startup

## Scope

Deliver a selected briefing on workstation startup in the supported adapters in the [design](../../docs/hld/20-everyday-collaboration.md#focused-resume-briefings).

## Design

Keep the setting tied to an approved task and checkout. Use the existing workspace launch and MCP pathways for Codex and Claude Code. Deduplicate by host startup identity, scope and selected revision. The manual path uses the same selector. Keep the server out of harness startup.

## Tests

Use two versioned disposable harness fixtures and exercise opt-in, duplicate callbacks, changed targets, abort and restart, and the authorised fallback. Record real harness and native OS limits.

## Risks

Ambiguous callback identity must fail closed. Avoid persistent raw transcript data and preserve unrelated host configuration. Disabling the option restores manual resume.

## Documentation

Document settings, supported adapters, version evidence and manual commands.
