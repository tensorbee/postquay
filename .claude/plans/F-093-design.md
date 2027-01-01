# F-093 · Full-surface local MCP server

## Scope

Extend the [local MCP tools](../../docs/hld/19-fleet-coordination.md#context-clear-continuity-decisions-runbook-checklist-briefings-and-full-mcp) and implement the [F-093 checks](../../docs/hld/16-development-backlog.md#f-093-full-surface-local-mcp-server).

## Design

Extend the existing stdio JSON-RPC server with bounded schemas and typed parameter conversion. Each tool invokes the CLI's daemon entry point under the approved local session. Keep task memory tools. Map inbox, send, reply, ack, brief, handoff, decisions, checklist, locks and job to their completed operations. Reuse the daemon's rules for maps, authorisation and error envelopes.

Add stable sync-check and approval-request CLI and MCP contracts for F-095 and F-097. Dispatch only where the backend advertises support. Both clients return the same typed capability error until the corresponding backend is available.

## Tests

Compare tools with the CLI from an approved disposable project. Cover invalid arguments, revoked sessions, outbound secret refusals and matching capability errors. F-095 and F-097 exercise the enabled dependent tools.

## Risks

Duplicate implementation would diverge across CLI and MCP. Reuse daemon operations, use the approved launch handle for identity, and keep stdout reserved for JSON-RPC frames.

## Documentation

List tools, required capabilities, permissions and binding through context clearing and role transfer.
