# F-096 · Searchable audit trail and Markdown export

## Scope

Follow [search and export](../../docs/hld/19-fleet-coordination.md#multi-repo-coordination-registries-and-searchable-audit-trail) and the [F-096 checks](../../docs/hld/16-development-backlog.md#f-096-searchable-audit-trail-and-markdown-export).

## Design

Build a bounded server search over SQLite FTS5 using source identifiers and a current authorisation join. Index visible messages, decisions, handoffs and lease history. Update the index inside the corresponding mutation and retire or delete with existing trim and purge transactions. Preserve independent deletion fences on restore. Authorise every hit before a snippet or identifier is returned. Use current thread visibility and retained source data for standalone Markdown export.

## Tests

Query synthetic records across two organisations and private channels, then trim, purge and restore a backup. Assert search and export obey tombstones, channel visibility and provenance filtering. Exercise bounded inputs and deterministic ordering.

## Risks

A stale index can retain retired text and a source reference can disclose a private thread. Use transactional deletion and fresh access joins, and cover independent deletion replay in restore tests.

## Documentation

Document query limits, visibility, retention and Markdown export.
