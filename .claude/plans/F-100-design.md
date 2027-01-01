# F-100 · Five-repo fleet pilot and migration playbook

## Scope

Follow [the synthetic pilot design](../../docs/hld/19-fleet-coordination.md#web-operator-cockpit-action-approvals-and-optional-github-prci-bridge) and the [F-100 checks](../../docs/hld/16-development-backlog.md#f-100-five-repo-fleet-pilot-and-migration-playbook).

## Design

Create five disposable Git worktrees and isolated device homes under one loopback fleet. Drive the public CLI and Web APIs through onboarding, handover, coordinator recovery, allocation, overlap, pre-send refusal, human approval and outbound PR/CI notification. Run the legacy cutover against a disposable share. Keep harness fixtures synthetic, use the existing capability handoff and take ownership of process teardown. Update both HTML guides and the fleet playbook with verified command spellings.

## Tests

Run the complete loopback drill and its individual contract suites. Sweep synthetic secret markers across diagnostic and durable artifacts. Verify every runnable guide example, bundled assets and the full repository gate.

## Risks

The demonstration may accidentally mix scopes, bypass the real entry points or leave fixtures running. Create all resources in private disposable directories and assert ownership and cleanup.

## Documentation

Record the fixture topology, verification coverage, runtime setup and migration recovery behaviour.
