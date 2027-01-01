# S23 sprint review, pass 1

Reviewed the settled sprint commit c6f83d46a7e529e2f40c61daaf68e3543adc50cc against the annotated S22 close tag. The diff covers F-111 through F-116.

- F-111 and F-116 establish baseline and settled evidence with the same scripted browser and process tasks. All seven completed in the retest. The guides use the shipped control names and workstation or server locations.
- F-112 keeps the selected project and scope visible. Chrome and the web fixtures reached the exact project review, moved focus to its heading and restored selection on return.
- F-113 prioritises workspace, server and harness setup checks, with a manual inbox path. Disposable setups exercised expired invitation, missing harness and stopped server recovery. CLI syntax, JSON structure and exit semantics remain compatible.
- F-114 preserves separate browser drafts and exact retry identity, presents the review head and verdict together, and makes stale preview and expired approval recovery explicit. The server still checks authority and commits durable state. The four-home pilot exercised offline status, a coordinator promotion, brokered worker communication and a durable instruction receipt with zero subscriptions.
- F-115 exercised keyboard focus, contrast, reflow, native 200 percent Chrome zoom and Orca announcement events on Linux. The CLI help and recovery path fit a 48-column no-colour PTY. The [accessibility](../../docs/sprints/as-built/S23/F-115.md) and [retest](../../docs/sprints/as-built/S23/F-116.md) records contain the observed scope and measurements.

The application uses the existing APIs and database schemas. Workstation sessions launch harnesses and initiate connections. The server keeps its existing coordinator and authorization boundaries. A hard page reload recovers stored conversation records and opens an empty composer.

All evidence is scripted or expert observation with synthetic data and loopback services. Native macOS, Windows and model-backed harness execution were untested. The run used Orca with speech and braille muted. No first-time participant was available.

`python3 scripts/verify.py` exited 0 on Linux. It passed 1,651 Rust unit tests and the integration suites, including 28 onboarding and 28 Rust web tests. All 100 web tests passed and the embedded assets matched the web build. The Python suite reported four skips, including unavailable shellcheck. Formatting, Clippy, the sprint ledger and the working tree checks passed.

Verdict: clean
