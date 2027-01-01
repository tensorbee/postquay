# F-097 · Generic human-in-the-loop action approval gates

## Scope

Follow [generic approvals](../../docs/hld/19-fleet-coordination.md#web-operator-cockpit-action-approvals-and-optional-github-prci-bridge) and the [F-097 checks](../../docs/hld/16-development-backlog.md#f-097-generic-human-in-the-loop-action-approval-gates).

## Design

Reuse the existing passkey and password reauthentication machinery. Add durable scoped approval-request records with operation ID, authenticated role, action, target and plan digest. Accept approval or rejection only from the permitted operator after reauthentication. Atomically consume the challenge and append one immutable decision event. Bind the approval to the exact request and scope. Wake the requesting role via the existing outbound wait path with exit 11. The service records the decision and the role remains responsible for local action. Wire the CLI and S18 MCP contract to the same endpoint.

## Tests

Approve and reject synthetic requests through the Web App and CLI. Exercise membership, replay, scope, actor and agent self-approval checks, and wait for the decision from a disposable role.

## Risks

Approval challenges are useful only for the intended action and digest. Reuse existing scoped proof verification, expiration and single-use semantics.

## Documentation

Document approval scope, operator reauthentication and the decision event contract.

The signed event carries a versioned request digest, organisation, project, role, decision, operator and creation time. The signer is an owner-only server file. The recorded public key travels with the event so existing receipts remain verifiable after a restore. The server-admin CLI requires a named human operator and a verified password for generic decisions. Web passkey challenges bind the request and selected result before they are spent.
