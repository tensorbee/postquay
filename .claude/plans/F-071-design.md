# F-071, Resume and parallel worktree progress

## Scope

Add explicit task selection, attributed worktree progress and resume that checks saved references against Git. Keep stale brief proposals available for resolution. Depends on F-070.

## Design

Follow [Local task memory](../../docs/hld/18-task-memory-and-reviews.md#local-task-memory). Inspect bindings.rs, service.rs, CLI, TUI and Git context handling on the integration base before implementation.

## Tests

Use two bound worktrees and agents to append to one task. Verify attribution, moved HEAD, a dirty checkout, missing references and stale brief edits. Exercise new task and resume with a keyboard, a compact terminal and no profile. State which check needs to run again. Use disposable fixtures and record actual platform or host coverage.

## Risks

Resolve references inside the approved worktree. A matching name or remote URL grants no access. Saved check claims become stale when their target changes.

## Documentation

Keep the acceptance catalogue and applicable operating instructions aligned with the implemented behavior. Verify the sprint's HTML guide changes before closure.
