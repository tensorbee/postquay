# F-083, Local and cross-machine review pilot

## Scope

Run the revision-linked exit scenario locally and across devices. Include OpenCode, Pi and Oh My Pi as reviewer targets and validate both HTML guides. Depends on F-082, F-079.

## Design

Follow [Review queue and operator guidance](../../docs/hld/18-task-memory-and-reviews.md#review-queue-and-operator-guidance). Inspect pilot fixtures, host-pilot.md, sprint exit evidence and docs/guide on the integration base before implementation.

## Tests

Record harness versions, revisions, checks and verdicts. Exercise unavailable commit, changed local diff, lost acknowledgement and revoked reviewer access. Compare queue, thread, export and audit history and list unverified hosts and OSes. Use disposable fixtures and record actual platform or host coverage.

## Risks

Keep tests synthetic and distinguish attributed check claims from reviewer retests. Record live host permission and observed behavior separately.

## Documentation

Keep the acceptance catalogue and applicable operating instructions aligned with the implemented behavior. Verify the sprint's HTML guide changes before closure.
