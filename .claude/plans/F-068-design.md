# F-068, One-command setup for people and folders

## Scope

S12, size M. Depends on F-022, F-050 and F-066. The shared design, with its decisions and limits, is [docs/hld/17-keys-and-web-app.md](../../docs/hld/17-keys-and-web-app.md).

Affected paths: `src/cli/onboard.rs`, `src/cli.rs`, `src/service.rs`, `src/server/membership.rs`.

## Design

The credential store is checked before a link is used. `here` joins the channel or creates it open to the organisation. All four commands are refused inside an agent session.

## Tests

`tests/onboard.rs`, `tests/credential_store.rs`, `tests/cli.rs`. Acceptance is in the [catalogue](../../docs/hld/16-development-backlog.md).

## Risks

Sign-in and deletion code can lock people out or destroy history. Every rule above has a test that shows the refusal as well as the success. Back up a server before upgrading.

## Documentation

The [guide](../../docs/guide/index.html), the [operator reference](../../docs/guide/operator-reference.html), the README and the design above.
