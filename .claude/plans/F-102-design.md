# F-102 · Explain and preview the selected briefing

## Scope

Expose the selected packet and its evidence in a read-only preview, following the [design](../../docs/hld/20-everyday-collaboration.md#focused-resume-briefings).

## Design

Use the same selector and limits for preview, resume and Markdown. Include source references and fixed selection reasons for visible records. Allow callers to carry the context revision from preview and signal a changed revision. Expose only omissions backed by visible records.

## Tests

Compare preview and resume at the same revision, advance the underlying context, and repeat against hidden and retired sources. Check read-only behaviour and CLI/MCP parity on Linux.

## Risks

Scope the access check before computing selection details. Keep preview traffic out of messages, audit receipts and memory writes. Rollback removes the preview surface only.

## Documentation

Add preview and revision comparison examples and explain the authorised omission rules.
