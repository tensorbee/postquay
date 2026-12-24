# F-038 working review, pass 3 (DeepSeek fix pass)

Reviewed: the working tree on `sprint/s06` over the sprint tip `5f76bbb` (F-037), uncommitted. This pass fixes the single Low finding in `.claude/reviews/F-038-working-pass-2.md` and changes `src/tui.rs` only, plus this review and `.claude/scratch/F-038-progress.md` (ignored). Not touched: `README.md`, `docs/*.md`, `docs/hld/16-development-backlog.md`, `docs/sprints/BACKLOG.md`, `SPRINT_PLAN.md`, `CURRENT_SPRINT.md`, `SPRINT_TRACKER.md`, `AS_BUILT.md`, `docs/sprints/as-built/`, `.claude/plans/`, any schema file, the earlier review files, `src/service.rs`, `src/snapshot.rs`, `src/ui.rs`, `src/workers.rs`, `src/cli.rs`, `tests/tui.rs` and `tests/tui_coordination.rs`. No migration (server 10, local 10; S6-R1), no route, no CLI change, no environment-gated test hook (R1).

Scope: the pass-2 finding only — `LiveState::pending_join` and `join_preview` must not outlive a failed or abandoned J join flow. Re-checked against the F-038 acceptance entry (`docs/hld/16-development-backlog.md` § S06 F-038), the plan's J clause ("paste an invitation into a masked input (never rendered or logged), preview origin/organisation/channel/offered agent/history, then confirm through the existing `channel_join` command"), S6-R11 (J is invitation join only), the plan's failure behaviour ("a late answer after the operator has left the view is discarded"), and the rest of the story diff for stale state, concurrency, failed operations, redaction and unsupported platforms.

## Issue found and fixed in this pass

1. **Low (pass 2): the invitation outlived a failed or abandoned join.** `pending_join` was set when the J form submitted the preview and cleared only by a successful `Join`; a failed preview, a preview with no usable data, Esc on the JOIN confirmation, a mutation block on confirm, a failed join or leaving the Join view all kept the secret (or its preview) in memory for the rest of the run, so a later confirmation could reuse it.

   Fix: `LiveState::clear_join` (`src/tui.rs:2744`) drops both `pending_join` and `join_preview`, and every non-success exit calls it:
   - failed preview — `apply_action` `OperatorAction::JoinPreview` `else` branch (`src/tui.rs:2127`); the existing footer notice still shows the failure;
   - preview with no usable data — `src/tui.rs:2121` alongside the `no usable data` error;
   - Esc on the JOIN input or confirmation form — `handle_coord_form_key` (`src/tui.rs:2796`), matching `CoordFormKind::Join | CoordFormKind::JoinConfirm`; Esc still closes only the form, and a second Esc leaves the view;
   - mutation block on confirm — `submit_coord_form` `CoordFormKind::JoinConfirm` (`src/tui.rs:2923`): the invitation and preview are dropped, the confirmation form is closed, and the block reason is shown in the footer (a retained form could otherwise be confirmed after the invitation was dropped);
   - failed join — `apply_action` `OperatorAction::Join` (`src/tui.rs:2131`) clears on both outcomes, so the preview is gone after a refusal;
   - leaving the Join view — `handle_view_key` Esc (`src/tui.rs:2337`) clears before returning to Channels.

   The success path is unchanged in effect: `Join` still clears both and returns to Channels (`src/tui.rs:2130`), and the confirmation still `take`s the invitation before submitting (`src/tui.rs:2930`), so the secret is not held while the join is in flight.

   Tests (six, one per exit path, in `src/tui.rs` `mod tests`; written first and observed failing):
   - `tui::tests::a_failed_join_preview_drops_the_invitation` (`src/tui.rs:4634`);
   - `tui::tests::a_join_preview_without_usable_data_drops_the_invitation` (`src/tui.rs:4649`);
   - `tui::tests::esc_on_the_join_confirmation_drops_the_invitation` (`src/tui.rs:4669`);
   - `tui::tests::a_mutation_block_on_join_confirm_drops_the_invitation` (`src/tui.rs:4691`);
   - `tui::tests::a_failed_join_drops_the_invitation_and_preview` (`src/tui.rs:4717`);
   - `tui::tests::leaving_the_join_view_drops_the_invitation` (`src/tui.rs:4751`).
   They drive the real keyboard/form path (`j`, typed invitation, Enter) and `apply_action`, assert `pending_join`/`join_preview` are `None`, and keep the view and notice assertions. No production hook was added.

## Acceptance trace after the fix

- **J: masked invitation, preview, confirm through `channel_join`.** The form still masks the invitation (`CoordField { masked: true }`), the preview shows origin, organisation, channel, offered agent, inviter, history and expiry, the typed `JOIN` is required, and the success path still submits the existing `channel_join` command and returns to Channels. The Linux PTY acceptance (`tests/tui_coordination.rs`) still joins a second channel from an invitation that never appears in the captured output; its success path is unaffected because the preview arrives while the Join view is open and `pending_join` is taken at confirmation.
- **Privacy.** The secret is now held only from the J form submission to the preview answer or the confirmation, and is dropped on every other exit. It is still never rendered, logged or carried in the snapshot; the new tests assert only presence/absence of the state, never the value.
- **Late answers and concurrency.** `ActionWorker` is a `sync_channel(1)` with one runner, so outcomes are applied in submission order. A preview answer that arrives after the operator left the view can still open a confirmation dialog, but `pending_join` is already `None`, so the JOIN confirmation reports "The invitation preview expired; preview again." and no join is submitted — the invitation cannot be reused. The stray dialog is cosmetic, pre-existing and outside the pass-2 finding, so it was left unchanged to keep this pass to its single finding.
- **Rest of the story unchanged.** C/H/T/V/L behaviour, the in-memory coordination cache and staleness gate, the operator/agent split and `operator_forbidden`, the snapshot block and its budget, the read-only acknowledgement rule and the demo separation are untouched by this pass and still match the pass-2 review; the full suite (including the two-device Linux PTY acceptance) passes.
- **Unsupported platforms.** The change is platform-independent Rust state handling; no PTY or platform-specific code changed. Native macOS and Windows keyboard acceptance remains F-065 and is not claimed.

## Retests and evidence

Focused (before the fix, proving the tests failed):
- `cargo test --locked --bins join` — 11 passed, 6 failed (exactly the six new tests).

Focused (after the fix):
- `cargo test --locked --bins join` — 17 passed, 0 failed.

Full gates:
- `cargo fmt --check` — clean.
- `cargo clippy --locked --all-targets -- -D warnings` — clean.
- `cargo test --locked --bins` — 810 passed, 0 failed.
- `cargo test --locked` — all suites pass; `tests/tui.rs` 10 passed, `tests/tui_coordination.rs` 1 passed (Linux PTY).
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -q -- -D warnings` — exit 0.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -q -- -D warnings` — exit 0.
- `python3 scripts/verify.py` — exit 0 (ledger/skill checks, Python tests, fmt, native Clippy, build, all Rust tests, `git diff --check`); 47 suite results, 1064 passed, 0 failed (main binary 810, `tests/tui.rs` 10, `tests/tui_coordination.rs` 1 Linux PTY; the total includes nested Linux-gated acceptance subprocess runs).

One environmental flake, reported precisely: a second `python3 scripts/verify.py` run failed `tests/sync.rs::acceptance::repair_rebuilds_a_multipage_snapshot_across_a_restart` with `bind_failed` on its loopback port; the test reserves a port with `TcpListener::bind("127.0.0.1:0")` and releases it before the server binds, so a concurrent process can take it. The isolated rerun (`cargo test --locked --test sync repair_rebuilds_a_multipage_snapshot_across_a_restart`) passed, and the next full `python3 scripts/verify.py` exited 0. No code path changed by this pass is involved.

## Platform limits

PTY evidence is Linux-only and is not a platform claim; Windows x64 and macOS ARM64 are strict cross Clippy only (both exit 0). Native keyboard-control acceptance on macOS and Windows remains F-065. No unsupported platform was exercised.

Verdict: clean
