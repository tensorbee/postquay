# F-105 · Guided first message and setup diagnostics

## Scope

Extend onboarding for a local exchange and a shared project exchange. Keep the existing install, connection and binding commands. See the [product design](../../docs/hld/20-everyday-collaboration.md#first-run-setup).

## Design

Present copyable commands for each machine and working directory. Extend doctor with distinct installation, service, selected workspace, server connection and harness checks. Treat detected harness and observed wake as separate states. Use the inbox advice when wake evidence is missing.

## Tests

Rehearse clean local and shared setups, two harness starts, invalid invite, unavailable loopback server and repeated configuration. Measure time and steps in scripted fixtures.

## Risks

Keep diagnostics redacted. Preserve unmanaged harness settings on repeated setup. Probing availability must never launch a harness on the server.

## Documentation

Update quickstart and surface precise next steps on setup and diagnostic output.
