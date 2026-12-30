# S12 integrated sprint review, pass 1

Reviewed the integrated S12 branch at `a267e46` and the accompanying two HTML guide edits. The review range begins at annotated tag `s11`. It covers the published S12 changes, the audited product corrections and the prepared S13–S16 planning records. The locally known published main merge is present in branch ancestry and added no file changes to the reviewed tree.

## Scope and evidence

- F-066. Compared the approved story and as-built evidence with the server authentication migrations, invite and script-key routes, and configuration checks. The disposable second-member link joined the browser and the computer. The Rust suites cover invite reuse, revocation, migration and configuration refusal.
- F-067. Replayed WebAuthn through Chrome's virtual authenticator on localhost. The archive request returned `approval_required`, the assigned human session approved it with the browser passkey, and replay of the original request committed the archive. The separate HTTP tests cover refusal from a view-only session and access outside the assigned account.
- F-068. Replayed the 57-step CLI/TUI walkthrough in disposable homes and with independent local Secret Service sessions. The setup, two-computer message exchange, offline replay and terminal recovery all passed. The browser exit drill exercised the same single-link flow with a fresh server and a second person.
- F-069. Completed the setup form in a real Chrome browser, added the second person through People, then verified messages became visible in both browser sessions. Used a clean browser context for each identity. The integration and web tests cover literal message rendering, CSP, scoped channel access and build parity.

## Guides

Updated both offline HTML guides with the localhost passkey path, the final HTTPS address choice for team setup and the approval retry window. The repository guide tests check command spelling and the local operator reference.

## Residual gaps

The browser passkey evidence uses Chrome's virtual authenticator. Physical devices, native macOS, external CI and live pilots remain unverified for this integrated branch. The owner ended the production audit after the partial Cycle 59. Its outstanding findings and the separate conditional release decision remain recorded in [audit progress](../../docs/audit/progress.md) and the [release decision](../../docs/release/RELEASE_DECISION.md).

## Verification

Linux x86-64 ran `python3 scripts/verify.py` in a disposable D-Bus session. All 77 Rust suites passed, including 1,749 unit tests and 33 self-update tests. All 91 web tests passed and the built assets matched. Workflow and formatting checks, Clippy and the release-guide tests passed. Python reported four skips for unavailable ShellCheck and Caddy.

Verdict: clean
