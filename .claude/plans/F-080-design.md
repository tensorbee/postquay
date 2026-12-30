# F-080, Request a review of a fixed Git revision

## Scope

Request one review for a previewed repository, full base and head, scope and authorised reviewer, with optional task and check references. Depends on F-071, F-075.

## Design

Follow [Review target and passes](../../docs/hld/18-task-memory-and-reviews.md#review-target-and-passes). Inspect agent CLI, daemon, inbox, Git target capture and shared event feed on the integration base before implementation.

## Tests

Exercise local and shared review requests and replay one operation without duplicating its inbox thread. Move the branch and prove the target is fixed. Block a verdict when a commit is unavailable. Change a local working-tree diff and verify the old target is stale. Use disposable fixtures and record actual platform or host coverage.

## Risks

Scope repository and working-tree identity to the authorised binding. Keep working-tree reviews on the origin and recover missing commits through ordinary Git.

## Documentation

Keep the acceptance catalogue and applicable operating instructions aligned with the implemented behavior. Verify the sprint's HTML guide changes before closure.
