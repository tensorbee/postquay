# F-079, Seven-host pilot and operator guide

## Scope

Run the seven-harness pilot and add a versioned compatibility matrix and tested setup and troubleshooting to both HTML guides. Depends on F-073, F-075, F-076, F-077, F-078.

## Design

Follow [Host integration](../../docs/hld/18-task-memory-and-reviews.md#host-integration). Inspect host-pilot.md, disposable harness fixtures and docs/guide on the integration base before implementation.

## Tests

Record each harness result, one-machine parallel work, abrupt local recovery and cross-device recovery with an offline origin. Verify manual fallback and the sync states. Separate synthetic and controlled host evidence and list every untested host and OS. Use disposable fixtures and record actual platform or host coverage.

## Risks

Use the locally available harnesses only in disposable projects for authorised runs. Keep tools installed, tested and unverified as distinct evidence.

## Documentation

Keep the acceptance catalogue and applicable operating instructions aligned with the implemented behavior. Verify the sprint's HTML guide changes before closure.
