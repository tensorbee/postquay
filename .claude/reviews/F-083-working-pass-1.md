# F-083 working review, pass 1

Reviewed the revision review pilot against F-082 commit `ffd7b2d`. Claude Code 2.1.358 and Codex 0.179.0 used their native tools against a synthetic loopback model to request, inspect, record findings, request re-review and verify the fix. Changes requested remained tied to `50da32eac2dda401389fdda8a7669bde26a1729f`. Only `59828e1a95802333658e07cab3bc24435ab278c7` became clean. OpenCode 2.5.1, Pi 1.12.0 and Oh My Pi 19.9.1 each discovered the managed skill and used their native shell tools to request, read and record a fixed revision review. A separate bound project was refused.

The two-home loopback test dropped the request reply after server commit. Repeating the same operation returned the existing review and inbox thread. The unavailable commit produced a blocked review with no verdict. The local regression invalidated the working-tree snapshot after its declared contents changed. After revision B was verified, the queue, pass detail, Markdown export and stored verdict events identified the same head. The reviewer left the channel and the original binding could no longer read the review.

The signed-in browser integration test verified participant access, omission of review metadata from a non-participant's channel response, and refusal after a browser account was withdrawn. Chromium passed keyboard refresh and axe checks in the live loopback review queue at 390 and 1,280 pixels. The final offline HTML guides passed keyboard and axe checks at the same widths. The compact terminal walkthrough opened and refreshed the selected pass by keyboard.

Native review evidence covers Linux x86-64 with synthetic model responses. Grok Build and Antigravity native review, native macOS and Windows review, and live model-provider traffic remain unverified.

Verdict: clean
