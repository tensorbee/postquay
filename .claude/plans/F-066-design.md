# F-066, Invite links and keys replace OpenID

## Scope

S12, size L. Depends on F-019, F-020 and F-021. The shared design, with its decisions and limits, is [docs/hld/17-keys-and-web-app.md](../../docs/hld/17-keys-and-web-app.md).

Affected paths: `src/server/people.rs`, `src/server/auth.rs`, `src/server/schema/016_keys.sql`, `src/cli/server_admin.rs`, `src/server/config.rs`, `deploy/`.

## Design

Codes and keys are stored as SHA-256 hashes. Using an invite is one writer transaction, so only one of two people can use it. Migration 016 ends credentials issued through OpenID and keeps accounts, memberships and authorship.

## Tests

`tests/auth.rs`, `tests/server.rs`, unit tests in `people.rs`, `tests/test_deploy.py`. Acceptance is in the [catalogue](../../docs/hld/16-development-backlog.md).

## Risks

Sign-in and deletion code can lock people out or destroy history. Every rule above has a test that shows the refusal as well as the success. Back up a server before upgrading.

## Documentation

The [guide](../../docs/guide/index.html), the [operator reference](../../docs/guide/operator-reference.html), the README and the design above.
