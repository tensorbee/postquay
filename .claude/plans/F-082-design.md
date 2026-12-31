# F-082, Review queue and evidence export

## Scope

Show shared review status on the web and local or shared status in the TUI and CLI. Export one chosen pass explicitly as Markdown and update the HTML instructions. Depends on F-081.

## Design

Follow [Review queue and operator guidance](../../docs/hld/18-task-memory-and-reviews.md#review-queue-and-operator-guidance). Read the current pass as one row per authorised review. The terminal and agent CLI identify the target and surface checkout unavailability. The assigned reviewer can report an unavailable shared target. The signed-in web channel reads current pass metadata through active participating membership within its history boundary. The bound operator exports a selected pass to standard output with its target, findings, requester checks and reviewer evidence.

## Tests

Verify each status, reason and exact target in keyboard-only use, compact terminal and narrow browser. Refresh and replay without duplicating rows. Compare export, thread and queue targets, and redact unavailable linked evidence. Use disposable fixtures and record actual platform or host coverage.

## Risks

Bind selection to review IDs. Export preserves repository review authority and changes no workflow records.

## Documentation

Keep the acceptance catalogue and applicable operating instructions aligned with the implemented behavior. Verify the sprint's HTML guide changes before closure.
