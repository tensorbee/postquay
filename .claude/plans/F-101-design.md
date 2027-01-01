# F-101 · Task- and revision-aware briefing selection

## Scope

Implement the [focused briefing selection](../../docs/hld/20-everyday-collaboration.md#focused-resume-briefings) on local task resume and the approved fleet role briefing.

## Design

Keep the existing unfiltered experience available. Use the task ID and optional review ID to select authorised records from the existing journal, visible shared task feed and review participant view. Select required evidence ahead of progress, and limit bytes and rows with explicit continuation information. Keep worktree observations distinct from review and check claims. Use a stable digest of the selected context as its revision. No schema migration or model service is needed.

## Tests

Exercise deterministic ordering, required overflow, stale and unavailable evidence, private review targets, old decisions and the existing untouched transport paths. Run Linux integration fixtures and report native platform coverage.

## Risks

Filter before ranking, including omission information. Bind every remote read to channel membership, visibility and the role fence. Use structured metadata for applicability and keep unverified text labelled as a report. Rollback removes the optional projection and leaves source records intact.

## Documentation

Record focus options, evidence state, bounds and revision fields in the CLI and task documentation.
