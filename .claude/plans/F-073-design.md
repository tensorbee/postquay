# F-073, Local controls, private preferences and recovery runbook

## Scope

Add local-user preferences and task controls, including previewed deletion, capture settings and recovery guidance in both HTML guides. Depends on F-071, F-072.

## Design

Follow [Capture and local controls](../../docs/hld/18-task-memory-and-reviews.md#capture-and-local-controls). Store personal preferences in a separate local-user table with stable IDs, bounded names and values, and revision checks. Offer inspect, edit, pin and remove in a keyboard-operable operator panel. Archive is reversible and blocked while a turn checkpoint is waiting. Task removal is operator-only and uses an archive revision preview, typed confirmation and an atomic journal change. Keep content-free removal evidence and operation identities to reject stale replay. Show archived and removed state in the task workflow. Verify the existing coherent local snapshot path by recovering task and preference records into an empty disposable serverless state directory. Explain the limits of copies taken before removal.

## Tests

Inspect, edit, pin and delete a preference. Preview, cancel and confirm task deletion. Check redaction, restore a disposable local backup and show stale, missing and removed records. Walk from a fresh local setup through recovery using the HTML instructions. Use disposable fixtures and record actual platform or host coverage.

## Risks

Exclude personal preferences from sharing and ordinary logs. Explain the limits of backups and already delivered copies.

## Documentation

Keep the acceptance catalogue and applicable operating instructions aligned with the implemented behavior. Verify the sprint's HTML guide changes before closure.
