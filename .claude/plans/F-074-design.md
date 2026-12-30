# F-074, Authorised task publication and remote event storage

## Scope

Add a human-approved share preview and remote task event storage with server-derived author, order, receipt and advertised capability. Depends on F-070, F-073, F-066.

## Design

Follow [Shared memory](../../docs/hld/18-task-memory-and-reviews.md#shared-memory). Inspect local and server journal, auth, event feed and share preview on the integration base before implementation.

## Tests

Share selected records into an authorised channel. Compare task ID and attributed versions on two devices. Deny an unrelated binding, non-member and viewer below the history boundary, including through summaries. Keep private drafts and preferences out of the queue. Exercise mixed-version messaging. Use disposable fixtures and record actual platform or host coverage.

## Risks

Assign migrations at integration. Check visibility for resume, summaries and cursor rebuilds and keep older messaging clients usable.

## Documentation

Keep the acceptance catalogue and applicable operating instructions aligned with the implemented behavior. Verify the sprint's HTML guide changes before closure.
