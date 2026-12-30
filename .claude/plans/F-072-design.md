# F-072, Incremental capture and Claude Code–Codex recovery

## Scope

Add opt-in task capture for verified Claude Code and Codex lifecycle boundaries. Make manual save and resume discoverable with automation disabled. Depends on F-071, F-050.

## Design

Follow [Capture and local controls](../../docs/hld/18-task-memory-and-reviews.md#capture-and-local-controls). Keep manual create, save and resume in the common CLI. An operator opts in by selecting a task at session launch and adding a project-local Stop hook. A session can stage one bounded, volatile progress summary for that selected task. At a normal Stop, the hook uses the inherited session and sends a content-free signal. The daemon saves the staged summary through the ordinary progress event and durable receipt path. The hook discards the host's event fields after identifying Stop. It cannot read a transcript or retain a model reply automatically. Provide capture status, an operator pause that clears the staged summary, and a manual fallback. [Claude Code Stop](https://code.claude.com/docs/en/hooks#stop) · [Codex Stop](https://learn.chatgpt.com/docs/hooks#stop).

## Tests

Record a decision and progress, kill the agent and daemon before exit hooks, and resume in the other harness. Record versions and captured versus unverified progress. Repeat with manual save and resume, pause, and a bounded capture that excludes transcripts and file contents. Use disposable fixtures and record actual platform or host coverage.

## Risks

Validate version-specific host hooks and writer durability. Report the last committed save and distinguish abrupt termination from power-loss evidence.

## Documentation

Keep the acceptance catalogue and applicable operating instructions aligned with the implemented behavior. Verify the sprint's HTML guide changes before closure.
