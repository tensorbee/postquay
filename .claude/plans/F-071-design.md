# F-071, Resume and parallel worktree progress

## Scope

Add explicit task selection, attributed worktree progress and resume that checks saved references against Git. Keep stale brief proposals available for resolution. Depends on F-070.

## Design

Follow [Local task memory](../../docs/hld/18-task-memory-and-reviews.md#local-task-memory). Extend the F-070 task journal through the existing service and CLI. Use the immutable binding ID as the progress stream identity. Record a full Git object ID and repository-relative references where supplied. Resolve the checkout from the approved binding. Run bounded, local Git reads outside the daemon accept loop, with explicit states for missing Git, moved HEAD, dirty worktrees and missing targets. Compare a check's recorded target before displaying it as current. Apply canonical brief edits against an expected revision and retain conflicting proposals with their author and operation receipt. Add a Tasks view under the selected project with a keyboard-accessible picker, latest saved time and selection pinned by task ID.

## Tests

Use two bound worktrees and agents to append to one task. Verify attribution, moved HEAD, a dirty checkout, missing references and stale brief edits. Exercise new task and resume with a keyboard, a compact terminal and no profile. State which check needs to run again. Use disposable fixtures and record actual platform or host coverage.

## Risks

Resolve references inside the approved worktree. A matching name or remote URL grants no access. Saved check claims become stale when their target changes.

## Documentation

Keep the acceptance catalogue and applicable operating instructions aligned with the implemented behavior. Verify the sprint's HTML guide changes before closure.
