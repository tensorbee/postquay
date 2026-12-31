# F-078, Optional local MCP bridge

## Scope

Route typed MCP requests from configured local hosts through the same scoped daemon operations. Provide opt-in setup, a connection check and a CLI fallback. Depends on F-072, F-074.

## Design

Use a local standard-input and standard-output MCP subprocess. Negotiate a supported protocol version and expose only task memory tools. The process obtains its scoped Postquay session by the same transport as the CLI. Each tool routes to the existing daemon operation with that session. Tool arguments carry only task IDs, pagination and bounded update fields. Unknown session, scope and operations fail before any task data is read. Use the host’s project-local configuration and record a connection check and a manual CLI path. [MCP stdio](https://modelcontextprotocol.io/specification/2025-11-25/basic/transports) and [OpenCode local MCP](https://opencode.ai/docs/mcp-servers/).

## Tests

Compare read and append via CLI and MCP. Deny an unknown or unbound session and a child without its expected session. Disable the bridge and exercise the normal CLI path. Use disposable fixtures and record actual platform or host coverage.

## Risks

Use existing scoped authority, payload bounds and operation receipts. Keep bridge evidence separate from host discovery and capture.

## Documentation

Keep the acceptance catalogue and applicable operating instructions aligned with the implemented behavior. Verify the sprint's HTML guide changes before closure.
