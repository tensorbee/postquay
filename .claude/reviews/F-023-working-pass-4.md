# F-023 working review, pass 4 (coordinator)

Reviewer: Claude (coordinator). Reviewed: uncommitted working tree on sprint/s04 over ac545cc after DeepSeek fix pass 3, including tests/support/proxy.rs.

## Scope

- Re-checked every finding from pass 2 against the code.
- Re-ran the full verification myself.

## Findings re-checked

| Pass 2 finding | Result |
|---|---|
| High 1 | Fixed. The receipt lookup, and any re-post that does not settle the outcome, now returns `Uncertain`. A coded 4xx is a refusal, and so is the documented 503 `queue_full`; any other 5xx counts as a transport error. A coded refusal after a 404 receipt lookup is definitive, because the 404 proves nothing committed. A worker panic records `uncertain` and exits 7. |
| High 2 | Fixed. The digest covers the fields as submitted. The receipt lookup runs after the sender is authorised and before the recipient, parent, state and generation checks. The client and server share the digest fields. |
| Medium 3 | Fixed. The session cache is keyed by channel and agent. On `session_closed` the worker renews the session once and re-posts with the same IDs. Stopping a channel ends every agent session in it. |
| Medium 4 | Fixed. Line 75 of docs/system.md and the digitalocean and retention docs now state that content is stored unencrypted. Encryption at rest is described as an optional future feature, off by default and enabled per deployment. The schema 6 summaries are corrected. |
| Medium 5 | Fixed. tests/server_messages.rs drives the real daemon, the real `serve` and the real CLI through `DroppingProxy`. Variant A drops the response and the receipt lookup settles it. Variant B drops the request, then the re-post commits and a later replay returns it. Each variant asserts one message row, one event and one receipt. |
| Lows 6–8 and the Note | Fixed. |

## Evidence

| Command | Result |
|---|---|
| `python3 scripts/verify.py` | exit 0; 545 test executions passed, 0 failed |
| Windows clippy (`--target x86_64-pc-windows-gnu`, Zig wrappers) | pass |
| macOS clippy (`--target aarch64-apple-darwin`, Zig wrappers) | pass |

## Platform limits

- Native evidence is Linux only.
- macOS and Windows are covered by static Clippy only, tracked in F-065.

Verdict: clean
