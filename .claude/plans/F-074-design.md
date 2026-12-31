# F-074, Authorised task publication and remote event storage

## Scope

Add a human-approved share preview and remote task event storage with server-derived author, order, receipt and advertised capability. Depends on F-070, F-073, F-066.

## Design

Follow [Shared memory](../../docs/hld/18-task-memory-and-reviews.md#shared-memory). Use local journal schema 26 to pin the exact publication intent after operator confirmation. Tasks opens a destination chooser for approved remote bindings. Select the existing updates to share, review the rendered brief, selected records and audience, and type the confirmation. The preview carries the source brief revision and the destination binding and generation. The service refuses a changed preview before publishing. Private local preferences are stored separately and are outside the serialization path.

Use the profile worker and existing authenticated agent session. Add server schema 32 and an advertised `task_memory_v1` capability on the authenticated session response. The dedicated task feed keeps message event vocabulary compatible. The server writes the initial task, selected versions, derived actor and operation receipt in one transaction. Canonical channel history head at commit sets the event's visibility fence. Join allocates its history floor and event together, including when no messages were exchanged. Event reads require a current session and visible membership. A task with no visible event has the same response as an unavailable task. The agent can read a selected shared task by ID in the authorised remote binding.

## Tests

Share selected records into an authorised channel. Compare task ID and attributed versions on two devices. Deny an unrelated binding, non-member and viewer below the history boundary, including through summaries. Keep private drafts and preferences out of the queue. Exercise mixed-version messaging. Use disposable fixtures and record actual platform or host coverage.

## Risks

Assign migrations at integration. Check visibility for resume, summaries and cursor rebuilds and keep older messaging clients usable.

## Documentation

Keep the acceptance catalogue and applicable operating instructions aligned with the implemented behavior. Verify the sprint's HTML guide changes before closure.
