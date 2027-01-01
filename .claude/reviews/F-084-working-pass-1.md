# F-084 working review, pass 1

Reviewed the working diff on ef213b0 for recovery of task/review actions, operator confirmation, local terminal input, retirement of the old entry points and build parity.

- The Python portability check reads indexed paths. The first run treated the two removed preview files as tracked and failed before Rust verification. Stage those two deletions explicitly and rerun the unchanged portability check.
- The installer test compares its logo to the client's source asset. Restore the shared logo and keep the terminal-width check using the native console, independently of the retired UI.
- Clippy found the offline simulation's coordinator module and the old history-age formatter unused after removal. Remove these unused paths and rerun the gate.
- The invitation prompt must only announce readiness after echo is off. Move prompt output inside the console mode guard and verify cancellation restores the terminal.

Before removal, the Linux task suite passed all 8 tests and the Web App suite passed all 26 tests, including review participant scope and shared task visibility. Verification of the settled retirement was incomplete in this pass.

Verdict: changes requested
