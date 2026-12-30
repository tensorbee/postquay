# F-073, Local controls, private preferences and recovery runbook

## Scope

Add local-user preferences and task controls, including previewed deletion, capture settings and recovery guidance in both HTML guides. Depends on F-071, F-072.

## Design

Follow [Capture and local controls](../../docs/hld/18-task-memory-and-reviews.md#capture-and-local-controls). Inspect local journal, TUI settings, diagnostics, backup and docs/guide on the integration base before implementation.

## Tests

Inspect, edit, pin and delete a preference. Preview, cancel and confirm task deletion. Check redaction, restore a disposable local backup and show stale, missing and removed records. Walk from a fresh local setup through recovery using the HTML instructions. Use disposable fixtures and record actual platform or host coverage.

## Risks

Exclude personal preferences from sharing and ordinary logs. Explain the limits of backups and already delivered copies.

## Documentation

Keep the acceptance catalogue and applicable operating instructions aligned with the implemented behavior. Verify the sprint's HTML guide changes before closure.
