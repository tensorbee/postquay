# F-012, Deliver a question and reply locally

## Scope

S01 durable local inbox. Change src/messages.rs, src/cli.rs, tests/service.rs and the shared sprint records.

## Design

Follow docs/system.md § Publish and replay and docs/agents.md § Portable command surface. Use the binding and current membership for every request. Publish immutable questions and answers with ordered events and sender-scoped receipts in one transaction.

Use the documented agent JSON interface. Derive sender and reply target in the service. Reject overrides, scope receipts to their author and compare the full submitted payload on retry.

Approved by Codex as sprint coordinator on 2026-12-20.

## Tests

Replay after losing stdout, conflict on changed content, verify scoped inbox, exact parent and receipt after restart. Run scripts/verify.py on Linux. Record macOS and Windows separately when exercised.

## Risks

Check stopped channels and foreign parents. No remote publishing, leases, encryption or attachments in this synthetic local exercise. Roll back the code on the sprint branch with the service stopped. Preserve existing journals for a compatible build.

## Documentation

Update README or docs/system.md with behaviour and limits. Record the demonstration against docs/hld/16-development-backlog.md § F-012 in the as-built entry.
