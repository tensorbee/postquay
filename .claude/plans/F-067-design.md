# F-067, Passkeys and approval of deletions

## Scope

S12, size L. Depends on F-042, F-046 and F-066. The shared design, with its decisions and limits, is [docs/hld/17-keys-and-web-app.md](../../docs/hld/17-keys-and-web-app.md).

Affected paths: `src/server/approvals.rs`, `src/server/web/passkey.rs`, `src/server/web/sessions.rs`, the lifecycle and retention routes.

## Design

An approval is bound to the account, organisation, action and exact request. It is consumed in the same transaction as the action. View-only browser sessions cannot approve or add a passkey.

## Tests

unit tests in `approvals.rs` and `sessions.rs`, `tests/server_lifecycle.rs`, `tests/server_purge.rs`, `tests/retention_policy.rs`. Acceptance is in the [catalogue](../../docs/hld/16-development-backlog.md).

## Risks

Sign-in and deletion code can lock people out or destroy history. Every rule above has a test that shows the refusal as well as the success. Back up a server before upgrading.

## Documentation

The [guide](../../docs/guide/index.html), the [operator reference](../../docs/guide/operator-reference.html), the README and the design above.
