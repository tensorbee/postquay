# F-040 working review, pass 4 (Claude final review)

Reviewed: the working tree on `sprint/s07` after DeepSeek's fix pass 3, against pass 2's three findings, `.claude/plans/F-040-design.md` and S7-R1, S7-R3, S7-R4, S7-R8, S7-R9, S7-R11.

1. **Archived refusal held, not failed — fixed.** `workers::held_reason` maps `channel_not_open` to a channel-scoped `stale_generation` hold; `queue_reconcile` marks the channel archived after the first refusal so the rest is held without more requests; the upload `handle_failure` path holds the row and keeps its `upload_progress` and spool copy; `messages::barrier_for` treats an observed archive as a local barrier. No local migration was added. Tests cover queue replay, an uncertain row, an attachment publish and a later restore that does not replay.
2. **Lifecycle order and snapshot phase — fixed.** `ingest_events` applies the last lifecycle event in sequence order; the snapshot route carries `phase` read through `resolve_channel`'s join on `channel_lifecycle`, and the final snapshot page sets the observed state and holds older-generation work. Tests cover the archive, restore, archive page and both snapshot phases, plus the real-server snapshot.
3. **Migration 010 — fixed.** The file is byte-identical to HEAD.

Retests run by me: `python3 scripts/verify.py` exit 0 (1122 passed, 0 failed); strict cross Clippy for `x86_64-pc-windows-gnu` and `aarch64-apple-darwin` exit 0. Native macOS and Windows acceptance stays with F-065.

Verdict: clean
