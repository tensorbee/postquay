# F-069 working review, pass 1

Two independent reviews of the whole S12 change, one of the server's security and one of the client and web app, then a third that checked the fixes and a fourth that read the last changes. Fixes made after the fourth are covered by the tests below, not by another review. Base revision: `bb56218`.

## Findings fixed

- The live stream stopped for good after a server error, and an ended session left a dead page.
- `postquay web` replaced a passkey session with a view-only one.
- Deleted text stayed on the page; messages could repeat or appear out of order.

## Limits accepted

They are listed in [the design](../../docs/hld/17-keys-and-web-app.md#limits). The person running the server is trusted.

## Verification

On 2026-12-27 all 77 test programs passed on macOS arm64 and on Debian 12 arm64, with Clippy and rustfmt clean. Four of the Debian programs first failed because the shared test disk was 85% full, and passed when run again on a separate disk. The 17 web unit tests passed. The scripted Chrome run passed against a fresh server on Debian, before one last change to how a computer that is far behind handles a restored channel. Windows and a real remote server were not exercised.

Verdict: clean
