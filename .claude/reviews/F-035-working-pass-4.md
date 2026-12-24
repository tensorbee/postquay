# F-035 working review, pass 4 (Claude final)

Reviewed: the working tree on `sprint/s06` over `9fa927e` after DeepSeek fix pass 3, against `.claude/reviews/F-035-working-pass-2.md`.

1. **Stale accept (Medium) — fixed.** Accept previews and `apply` for accept compare every item's current revision with `proposal_items.expected_revision` and refuse with 409 `stale_preview {reason: "revision_changed"}`, writing no approval. `proposal_outgoing` now reads the holders recorded in `proposal_items` at creation, so a later holder is never the approver. Unit tests cover a changed work revision and a changed role revision.
2. **Handover reference scope (Low) — fixed.** The reference must be a committed `status` that is standalone or sits in one of the proposal's work threads; otherwise the preview warns `handover_missing`. Tested.

Retests by Claude: `python3 scripts/verify.py` exit 0, 1001 passed, 0 failed; Windows `x86_64-pc-windows-gnu` and macOS `aarch64-apple-darwin` strict cross Clippy clean. Native macOS and Windows acceptance remains F-065.

Verdict: clean
