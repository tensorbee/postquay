# F-081, Findings, verdicts and re-review

## Scope

Create immutable targets on numbered passes, preserve attributed findings and require a new verdict on the active revision. Depends on F-080.

## Design

Follow [Review target and passes](../../docs/hld/18-task-memory-and-reviews.md#review-target-and-passes). Inspect review event storage, projections, role checks and agent CLI on the integration base before implementation.

## Tests

Record changes requested at A, propose a fix at B and open the next pass. Verify or reopen a carried finding. Preserve a late verdict on A. Reject a stale concurrent re-review and refuse clean when required evidence or findings remain unresolved. Use disposable fixtures and record actual platform or host coverage.

## Risks

Retain the original pass and evidence. Enforce expected active-pass revision, reviewer assignment, visibility and authority for any waiver.

## Documentation

Keep the acceptance catalogue and applicable operating instructions aligned with the implemented behavior. Verify the sprint's HTML guide changes before closure.
