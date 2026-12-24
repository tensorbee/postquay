# F-039 working review, pass 4 (Claude final review)

Reviewed: the working tree on `sprint/s07` after DeepSeek's fix pass 3, against pass 2's three findings, `.claude/plans/F-039-design.md` and S7-R1, S7-R5, S7-R7, S7-R11.

1. **In-flight results after detach — fixed.** `sync::ingest_events` and `sync::ingest_snapshot` return `Detached` with a recheck inside the applying transaction; `apply_events_page` and `apply_snapshot_page` drop the page before any status write; `settle_hydration` checks `detached_at` in one `BEGIN IMMEDIATE` transaction, resets the row to `remote` and removes the downloaded file on the file pool; download progress and hints for a detached channel are dropped. Tests cover events and snapshot pages with and without `--remove-cache`, and verified and corrupt hydration results.
2. **Server cleanup on detach — fixed.** The handler captures the remote session target and the active leases before the transaction (cache removal deletes the local lease rows), replies, then queues the same `ReleaseLease` and session-end jobs as `channel stop`; a signed-out or locked profile queues nothing and detach still answers locally. The real-server Linux test shows the claim released and an offline detach within the local budget.
3. **Export scope — fixed in docs.** `docs/removal.md` and `docs/agents.md` say export carries the manifest, not attachment bytes, and that `--keep-held` preserves spool files. The help text arrives with the F-043 CLI.

Retests run by me: `python3 scripts/verify.py` exit 0 (1096 passed, 0 failed); strict cross Clippy for `x86_64-pc-windows-gnu` and `aarch64-apple-darwin` exit 0. Native macOS and Windows acceptance stays with F-065.

Verdict: clean
