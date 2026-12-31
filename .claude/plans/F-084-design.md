# F-084 · Retire TUI and Python preview with CLI and web parity

## Scope

Follow [Retiring the TUI and easy onboarding](../../docs/hld/19-fleet-coordination.md#retiring-the-tui-and-easy-onboarding) and the [F-084 checks](../../docs/hld/16-development-backlog.md#f-084-retire-tui-and-python-preview-with-cli-and-web-parity). Keep local-only operations available offline through the CLI. Make server-owned views and controls available through the embedded Web App. Project fleet views belong to later stories.

## Design

- Inventory the screens and command dispatch in `src/tui.rs`, `src/task*_tui.rs`, `src/review_tui.rs` and `src/preferences_tui.rs`. Record a replacement for each live operation and the corresponding test before removing its entry point.
- Expose bound-folder task creation, list, inspect, resume, sharing, checkout, cleanup and preferences through the existing operator requests in `src/service.rs`. Resolve the canonical binding once with the same checks as the TUI. Reuse existing preview IDs, operation IDs, exact confirmation and retry semantics. Add review queue/show alongside existing export. Retain agent-session gates for agent actions.
- Reuse CLI channel start/stop/status, service status, self update/rollback, history and lifecycle preview/action commands. Preserve channel/generation checks and all server confirmation and approval requirements. Replace Crossterm-backed CLI prompts and terminal sizing while retaining a safe piped-input path.
- Add authenticated, channel-scoped Web App views to `src/server/web/api.rs` and `web/src/pages/` for shared tasks, review queue/evidence and remote lifecycle/retention. Use existing authorization and preview/apply handlers. Browser viewing sessions must not gain mutation privileges. Device-local service, update, cache, preference and channel-worker controls remain CLI operations because the server has no inbound path to a workstation.
- Once the coverage tests pass, remove the TUI and demo paths and terminal-only code, keeping shared domain logic. Give legacy commands concise replacement guidance as unsupported commands. Remove the Textual preview, its tests and its CI/package references. Refresh the lockfile and embedded web assets.

## Tests

Run focused CLI and loopback Web App tests that map to the inventory. Cover no binding, distinct channel membership, redacted preview, cancelled/stale confirmation and read-only browser sessions. Validate both HTML guides with `tests/guide.rs`. Prove binary help and locked Cargo dependency graph no longer advertise or require the retired interfaces. Run `python3 scripts/verify.py` with no Textual dependency. Execute on Linux and record macOS and Windows coverage separately.

## Risks

Removing TUI-only tests can mask a regression in shared daemon behavior. Keep or replace those checks where they exercise delivery, lifecycle or coordination. Preserve configuration, storage and wire formats. If a replacement cannot be verified, keep its old path until the parity check passes. Roll back by restoring the prior binary.

## Documentation

Update README, both HTML guides and verification instructions. Record the retired operation, replacement, test and any platform gap in the as-built record.
