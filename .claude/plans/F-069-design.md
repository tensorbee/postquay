# F-069, Server web app

## Scope

S12, size L. Depends on F-025, F-066 and F-067. The shared design, with its decisions and limits, is [docs/hld/17-keys-and-web-app.md](../../docs/hld/17-keys-and-web-app.md).

Affected paths: `web/`, `src/server/web/`, `.github/workflows/preview.yml`.

## Design

React, Radix and Tailwind, built by Vite and embedded in the program. It uses the same membership checks as the API. Message text is never treated as HTML.

## Tests

`tests/web.rs`, the Vitest suite in `web/`, a real-browser run of setup, joining, messaging, approval and removal. Acceptance is in the [catalogue](../../docs/hld/16-development-backlog.md).

## Risks

Sign-in and deletion code can lock people out or destroy history. Every rule above has a test that shows the refusal as well as the success. Back up a server before upgrading.

## Documentation

The [guide](../../docs/guide/index.html), the [operator reference](../../docs/guide/operator-reference.html), the README and the design above.
