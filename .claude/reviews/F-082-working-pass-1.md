# F-082 working review, pass 1

Reviewed the review queue and selected-pass export against F-081 commit `d261012`. The local terminal and agent command use the current review pass, and the signed-in web channel filters shared review rows by active participant and history visibility. The reviewer can report an unavailable target for the shared queue. The operator export writes Markdown to standard output from the approved binding.

The local and loopback CLI fixtures checked one row per thread, a blocked target, and a clean row for the verified head after re-review. They exported the requested historical or current pass and matched its exact head and verdict. The browser-component test refreshed a review from changes requested to clean and kept one row. The 64 × 20 terminal walkthrough opened the queue and selected pass, refreshed and exited by keyboard. Both HTML guides passed offline Chromium keyboard navigation and axe checks at 390 and 1,280 pixels.

Strict Clippy, the focused Rust review tests, all six guide tests, 92 web tests and the web build passed. Evidence uses disposable Linux projects and a loopback server.

Verdict: clean
