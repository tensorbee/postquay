# F-092 · Deterministic role briefing and explicit session handoffs

## Scope

Implement [role briefings and handoff](../../docs/hld/19-fleet-coordination.md#context-clear-continuity-decisions-runbook-checklist-briefings-and-full-mcp) and the [F-092 checks](../../docs/hld/16-development-backlog.md#f-092-deterministic-role-briefing-and-explicit-session-handoffs).

## Design

Persist a versioned append-only role handoff with actor, time, role and operation receipt. Require the current role fence. Validate note text locally and in the server transaction. The latest handoff follows the role through handover.

Build a bounded project and channel briefing in one read snapshot. Include open response-required threads, unacknowledged blockers, pinned decisions, active locks, pending checklist items, latest handoff and recent work. Derive repository, branch and job metadata from the current lease. Use stable ordering and share one data shape for CLI and MCP. Render bounded Markdown locally.

## Tests

Populate each section on loopback. Restart and rotate to a distinct approved harness. Compare the JSON and Markdown content, stable ordering, bounds and membership visibility.

## Risks

Mixed reads could pair obsolete actions with current role state. Use a single read transaction and stable tie-breaks. Briefing is a read-only operation.

## Documentation

Describe sections, bounds and recovery after context clearing.
