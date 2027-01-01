# F-098 · Web fleet cockpit and operator direct-send

## Scope

Follow [the cockpit design](../../docs/hld/19-fleet-coordination.md#web-operator-cockpit-action-approvals-and-optional-github-prci-bridge) and the [F-098 checks](../../docs/hld/16-development-backlog.md#f-098-web-fleet-cockpit-and-operator-direct-send).

## Design

Extend the embedded Web App using the existing visual system, navigation and membership-scoped API. Show fleet role state, coordinator recovery, approvals, decisions, allocation locks and search. Expose direct-send and broadcast using authenticated operator mutations and the same server content validation and delivery transactions as agent sends. Use strong session and CSRF gates for mutations. Keep resume commands copyable for local execution and render content as text safely.

## Tests

Exercise desktop and narrow layouts with existing Vitest utilities and loopback Rust server tests. Cover CSRF, bidi, view-only controls and cross-organisation isolation. Prove a direct send wakes a waiting role and rebuild the committed assets.

## Risks

The cockpit composes several scopes. Authorise each returned record and each mutation against its actual project, and use deterministic empty and error states.

## Documentation

Update the operator guide with fleet navigation, send controls and role recovery.
