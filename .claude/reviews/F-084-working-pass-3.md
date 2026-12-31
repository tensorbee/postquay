# F-084 working review, pass 3

Reviewed the settled F-084 diff on 0a4c5da against the S17 acceptance checks. Traced Web App authorization, entry points, browser confirmation, cross-device sharing, supported CLI commands and both guides.

The browser test exposed that the shared Button defaults to a non-submitting button. Explicit submit types now allow archive, restore, purge and trim to proceed only with the right preview and phrase. The test retries the archive after approval and compares both submitted operation IDs and tickets. Review evidence is keyed by pass and the server checks the viewer's participant and history floor for every request. Shared tasks reuse the bounded server feed, and existing channel visibility excludes a late member from earlier records. Lifecycle and history endpoints reuse the server's authenticated handlers and keep the established confirmation and approval rules.

The Linux full gate passed with system Python without Textual, 1,644 Rust unit tests, integration suites including the 25-channel operational drill, and 95 Web App tests. A focused retest of the final binary and parity assertions passed `guide` (6), `onboard` (8), `task_memory` (8) and `web` (26). It exercised a share from the normal CLI, a stale-share refusal, early and late browser visibility, archived task removal, exact-pass review reads, read-only sessions, wrong phrases, and an approved archive through the browser HTTP API. The focused retest corrected its own output reader so expected nonzero refusals are checked as envelopes.

Native macOS and Windows execution, a native browser run and public hosting were outside this verification. The inherited Python gate skipped one QEMU reboot smoke, one Caddy check and two ShellCheck checks.

Verdict: clean
