# F-091 · Pending operational and deploy runbook checklist

## Scope

Implement [project deploy actions](../../docs/hld/19-fleet-coordination.md#context-clear-continuity-decisions-runbook-checklist-briefings-and-full-mcp) and the [F-091 checks](../../docs/hld/16-development-backlog.md#f-091-pending-operational-and-deploy-runbook-checklist).

## Design

Persist open items with an optional merge reference and retain immutable completion actor, time and verification note. A current authorised role adds or completes a row with a fenced transaction and scoped operation receipt. Complete an item exactly once. List pending items in project sequence and include the same bounded result in the initial role briefing. F-092 adds the remaining briefing sections.

Add CLI checklist add, done and list commands. Apply the F-089 policy to item text, merge metadata and completion notes before transmission and again before commit.

## Tests

Add two items in a disposable project, restart, complete one and check the other remains pending. Verify the completion audit, idempotent retry, tenant isolation and rejected fixtures.

## Risks

Completion records an explicit assertion. Store the verification note and actor in the same transaction as the state transition.

## Documentation

Show how to add, list and complete an action with local verification evidence.
