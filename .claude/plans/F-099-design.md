# F-099 · Optional GitHub PR and CI outbound event bridge

## Scope

Follow [the optional bridge](../../docs/hld/19-fleet-coordination.md#web-operator-cockpit-action-approvals-and-optional-github-prci-bridge) and the [F-099 checks](../../docs/hld/16-development-backlog.md#f-099-optional-github-pr-and-ci-outbound-event-bridge). Use a local stub for every verification run.

## Design

Make per-project bridge configuration explicitly opt-in. Use a bounded outbound GitHub API poller with conditional ETags and persisted backoff and cursors. Deduplicate normalised events at the writer. Scope events to configured repositories and destinations, validate any text with F-089, and append only guarded delivery notices. Keep credentials out of diagnostics. For the optional inbound route, verify the signature with the established HMAC library before parsing a bounded body and reuse the same projection and deduplication logic.

## Tests

Use a synthetic loopback HTTP stub. Verify ETags, 304 handling, rate-limit backoff, restart deduplication, reviewer wake and credential redaction. Exercise valid and invalid webhook signatures using synthetic secrets.

## Risks

A repeated event, wrong tenant or forged webhook could cause false notifications. Scope the integration auth, establish bounded parsing and commit the deduplication record with the notice.

## Documentation

Explain opt-in configuration, local outbound operation, webhook verification and retry behaviour.

Configure the opt-in token and optional webhook credential through private files. Store conditional request cursors and deduplication state in the server database.
