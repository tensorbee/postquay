# F-072, Incremental capture and Claude Code–Codex recovery

## Scope

Add opt-in task capture for verified Claude Code and Codex lifecycle boundaries. Make manual save and resume discoverable with automation disabled. Depends on F-071, F-050.

## Design

Follow [Capture and local controls](../../docs/hld/18-task-memory-and-reviews.md#capture-and-local-controls). Inspect runtime skills, host adapters and agent command contract on the integration base before implementation.

## Tests

Record a decision and progress, kill the agent and daemon before exit hooks, and resume in the other harness. Record versions and captured versus unverified progress. Repeat with manual save and resume, pause, and a bounded capture that excludes transcripts and file contents. Use disposable fixtures and record actual platform or host coverage.

## Risks

Validate version-specific host hooks and writer durability. Report the last committed save and distinguish abrupt termination from power-loss evidence.

## Documentation

Keep the acceptance catalogue and applicable operating instructions aligned with the implemented behavior. Verify the sprint's HTML guide changes before closure.
