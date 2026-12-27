# F-068 working review, pass 1

Two independent reviews of the whole S12 change, one of the server's security and one of the client and web app, then a third that checked the fixes and a fourth that read the last changes. Fixes made after the fourth are covered by the tests below, not by another review. Base revision: `bb56218`.

## Findings fixed

- A disconnected computer could not reconnect, and `here` quietly worked only on this computer.
- A parent folder's setup blocked a child folder; naming another channel left a folder with two.
- A computer-only channel could not share a name with a server channel.
- `connect` said a computer was still connected when the server had already removed it. It now asks the server.
- After a restore, `channel start` was undone by the computer's own old restore event; a computer far behind could also miss that stop.
- `bind` did not turn a disabled folder back on.
- An archived or private channel gave an unclear error.

## Limits accepted

They are listed in [the design](../../docs/hld/17-keys-and-web-app.md#limits). The person running the server is trusted.

## Verification

On 2026-12-27 all 77 test programs passed on macOS arm64 and on Debian 12 arm64, with Clippy and rustfmt clean. Four of the Debian programs first failed because the shared test disk was 85% full, and passed when run again on a separate disk. The 17 web unit tests passed. The scripted Chrome run passed against a fresh server on Debian, before one last change to how a computer that is far behind handles a restored channel. Windows and a real remote server were not exercised.

Verdict: clean
