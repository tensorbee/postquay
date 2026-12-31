# S16 sprint review, pass 1

Reviewed revision-linked reviews against tag `s15`. The sprint exit was a recorded finding, a fix on a new Git revision, and an explicit reviewer verdict on that replacement revision.

- F-080 (`22f4d0a`) adds authorised review requests and fixed Git targets on a local or shared channel. A repeated operation settles one review and one inbox thread. A review with absent commits is unavailable. A local working-tree review retains the declared diff identity and detects a changed included file.
- F-081 (`d261012`) adds attributed findings and numbered passes, explicit verification and verdicts. The assigned reviewer cannot record a clean verdict on an unavailable target or while a finding awaits verification. A new pass does not inherit approval. A late verdict stays on its named revision, and an outdated competing re-review returns a conflict.
- F-082 (`ffd7b2d`) adds the compact terminal and agent queues, signed-in shared web status, refresh and the bound operator's selected-pass Markdown export. The queue contains one row per review. The exporter emits the selected full base and head, scope, findings, check evidence and verdict.
^- F-083 (`303a6bc`) records the native review pilot and the independent two-home loopback rehearsal. The network fixture deliberately lost the server response after commit and recovered the same request. The receiving checkout reported an unavailable target, a working-tree change stayed stale in its local fixture, and withdrawn reviewer access prevented further reads. Queue, review pass, export and durable event history agreed on the revision that passed.

Claude Code 2.1.358 requested the first review and re-review using its native Bash tool. Codex 0.179.0 recorded changes requested at `50da32eac2dda401389fdda8a7669bde26a1729f`, then verified and recorded clean at `59828e1a95802333658e07cab3bc24435ab278c7`. OpenCode 2.5.1, Pi 1.12.0 and Oh My Pi 19.9.1 each loaded the managed skill and exercised native request, read and recording. The harnesses used isolated homes and synthetic loopback model responses. Native Grok Build and Antigravity review, native macOS and Windows, and live provider traffic remain unverified.

Both HTML guides passed offline keyboard and axe checks at 390 and 1,280 pixels. The 64 × 20 terminal walkthrough opened a selected review and refreshed by keyboard. The real signed-in shared web queue passed keyboard refresh and axe at both viewport widths with the same review moving to Blocked on a missing target.

The first integrated run found the two capability fixtures still expected the previous command list. It also found that the schema validator did not check the new review indexes. Commit `9653fc3` updates the unit and integration expectations and validates all review indexes in both journals. The supported migration levels are local schema 29 and server schema 35.

The full Linux rerun passed at `9653fc3`. Formatting, strict Clippy, build, all 1,751 Rust unit tests, all 77 Rust integration targets, workflow, generated skill checks and all 92 web tests passed. The web build matched the embedded assets. Python passed with four environment skips for ShellCheck and Caddy. Each Rust lane used disposable homes and an isolated D-Bus keyring.

Verdict: clean
