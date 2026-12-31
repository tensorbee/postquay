# F-081, Findings, verdicts and re-review

## Scope

Create immutable targets on numbered passes, preserve attributed findings and require a new verdict on the active revision. Depends on F-080.

## Design

Follow [Review target and passes](../../docs/hld/18-task-memory-and-reviews.md#review-target-and-passes). Every mutation names its operation UUID, review and expected pass. The requester opens a new pass. The assigned reviewer publishes findings, assesses verification evidence and issues a verdict. A late verdict names its historical pass. A clean verdict requires a readable target and explicit review evidence. A new target starts without a verdict.

Update the finding and pass projections in the same writer transaction as the attributed event and receipt. Record an explicit re-review notice in the review's existing conversation. On retry, preserve the initial receipt and the single notice for the pass. For shared reviews, repeat session, current generation and history checks at the server. The reviewer client verifies the Git objects in the approved checkout before a verdict, and the server checks the supplied head against the immutable pass.

## Tests

Record changes requested at A, propose a fix at B and open the next pass. Verify or reopen a carried finding. Preserve a late verdict on A. Reject a stale concurrent re-review and refuse clean when required evidence or findings remain unresolved. Use disposable fixtures and record actual platform or host coverage.

## Risks

Retain the original pass and evidence. Enforce expected active-pass revision, reviewer assignment, visibility and authority for any waiver.

## Documentation

Keep the acceptance catalogue and applicable operating instructions aligned with the implemented behavior. Verify the sprint's HTML guide changes before closure.
