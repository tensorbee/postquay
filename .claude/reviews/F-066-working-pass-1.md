# F-066 working review, pass 1

Two independent reviews of the whole S12 change, one of the server's security and one of the client and web app, then a third that checked the fixes and a fourth that read the last changes. Fixes made after the fourth are covered by the tests below, not by another review. Base revision: `bb56218`.

## Findings fixed

- A passkey and the configured administrator were tied to an account shared by organisations. Both are now per organisation.
- An administrator could make a key or join link for another member. Now only for themselves or a workload; a join link is refused once the person has joined.
- An invite kept its passkey half for 7 days after connecting. Now 15 minutes.
- A removed person's name silently restored them. It now asks.
- `server invite` could create a second account or ignore `--admin`. It now says what it did or refuses.
- Restoring a backup revived browser sessions, used links and approvals. They are now cleared.
- An administrator could reset the passkey of somebody without one, keep a join link that somebody no longer needed, or bring a person back as a workload, and so act as them. All three are refused or ended.
- Bringing back a removed name could pick the wrong person or create a new one. It now refuses when it is unclear.
- `provision.sh` did not restart the services when run again.

## Limits accepted

They are listed in [the design](../../docs/hld/17-keys-and-web-app.md#limits). The person running the server is trusted.

## Verification

On 2026-12-27 all 77 test programs passed on macOS arm64 and on Debian 12 arm64, with Clippy and rustfmt clean. Four of the Debian programs first failed because the shared test disk was 85% full, and passed when run again on a separate disk. The 17 web unit tests passed. The scripted Chrome run passed against a fresh server on Debian, before one last change to how a computer that is far behind handles a restored channel. Windows and a real remote server were not exercised.

Verdict: clean
