# F-078, Optional local MCP bridge

## Scope

Route typed MCP requests from configured local hosts through the same scoped daemon operations. Provide opt-in setup, a connection check and a CLI fallback. Depends on F-072, F-074.

## Design

Follow [Host integration](../../docs/hld/18-task-memory-and-reviews.md#host-integration). Inspect local MCP transport, daemon auth and host setup guide on the integration base before implementation.

## Tests

Compare read and append via CLI and MCP. Deny an unknown or unbound session and a child without its expected session. Disable the bridge and exercise the normal CLI path. Use disposable fixtures and record actual platform or host coverage.

## Risks

Use existing scoped authority, payload bounds and operation receipts. Keep bridge evidence separate from host discovery and capture.

## Documentation

Keep the acceptance catalogue and applicable operating instructions aligned with the implemented behavior. Verify the sprint's HTML guide changes before closure.
