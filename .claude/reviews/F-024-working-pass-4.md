# F-024 working review, pass 4 (coordinator)

Reviewer: Claude (coordinator). Reviewed: uncommitted working tree on sprint/s04 over 68ec8cb after DeepSeek fix pass 3.

## Findings re-checked

| Pass 2 finding | Result |
|---|---|
| High 1 | Fixed. The events and snapshot routes accept responses up to `MAX_PAGE_RESPONSE_BYTES` (1 MiB); every other route keeps 64 KiB. The server bounds a page to 512 KiB of serialized records and always includes at least one event. tests/server_sync.rs proves that a maximal escaped message fits and that a multi-page channel ingests completely. |
| High 2 | Fixed. The first snapshot page sends no generation; the response pins both the head and the generation. A 409 clears the pins and retries after a capped backoff of 250 ms, 500 ms and then 1 s. After `MAX_CONSECUTIVE_REFUSALS` (3) the channel is marked `blocked` and only the baseline tick retries it, so there is no tight loop. |
| Medium 3 | Fixed. Every event must continue the cursor, and `next_after_seq` must equal the last sequence on the page. |
| Medium 4 | Fixed. Snapshot messages carry their event attribution, the events row uses the page generation, and a new peer is named from the immutable `agent_name`. |
| Medium 5 | Fixed. tests/sync.rs has both acceptance runs against a real `serve` and the real daemon. In the first, a second account publishes, the daemon ingests, restarts, and inbox and thread show each message once with `lag: 0`. In the second, a snapshot page is held, the daemon restarts, and the rebuild finishes at the same head. |
| Low 6 | Fixed. Each page is read in one read transaction. |

## Evidence

| Check | Result |
|---|---|
| `python3 scripts/verify.py` | exit 0; 583 test executions passed, 0 failed |
| Strict Clippy, `--target x86_64-pc-windows-gnu` (Windows) | pass |
| Strict Clippy, `--target aarch64-apple-darwin` (macOS) | pass |

## Platform limits

Native evidence is Linux only. macOS and Windows are covered by static Clippy only, as tracked in F-065.

Verdict: clean
