# F-080, Request a review of a fixed Git revision

## Scope

Request one review for a previewed repository, full base and head, scope and authorised reviewer, with optional task and check references. Depends on F-071, F-075.

## Design

Follow [Review target and passes](../../docs/hld/18-task-memory-and-reviews.md#review-target-and-passes). Add request and show to the approved agent CLI with separate read and write capabilities. Local mode uses the local writer and channel membership. Shared mode sends the same request through the profile worker to a capability-gated channel endpoint. The server verifies an active session, membership, channel generation and history visibility before it accepts a write.

Persist the immutable target, numbered pass, review event and operation receipt in one transaction. Run the normal inbox notice with a stable operation ID after the review commits. A retry replays the same receipt and notice operation and returns the original review and thread. Use schema 29 locally and schema 35 on the server. Use the pre-upgrade snapshot for rollback to a binary that cannot read the new schema.

Resolve committed targets through Git in the approved checkout. A local working-tree target records the origin binding, HEAD and bounded fingerprint of both tracked diffs and any explicitly included untracked paths. Recompute its identity before displaying it as available. A shared request uses full commit IDs.

## Tests

Exercise local and shared review requests and replay one operation without duplicating its inbox thread. Move the branch and prove the target is fixed. Block a verdict when a commit is unavailable. Change a local working-tree diff and verify the old target is stale. Use disposable fixtures and record actual platform or host coverage.

## Risks

Scope repository and working-tree identity to the authorised binding. Keep working-tree reviews on the origin and recover missing commits through ordinary Git.

## Documentation

Keep the acceptance catalogue and applicable operating instructions aligned with the implemented behavior. Verify the sprint's HTML guide changes before closure.
