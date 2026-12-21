# F-017, Real onboarding and service controls

## Scope

S02 native daemon and live terminal. Depends on F-014, F-016. Affects src/ui.rs, src/service.rs, local controls and interaction tests.

## Design

Follow docs/system.md § Identity and routing, docs/experience.md § First launch and § Day-to-day controls, and docs/agents.md § Operator workflow. Wire operator-only keyboard flows for local creation, binding, channel start and stop, global pause and resume. Display the actual service result and refresh selected IDs after each action.

Approved by Codex as sprint coordinator on 2026-12-21.

## Tests

Create and bind through keys. Exercise cancellation, narrow terminals, failure, pause and restart with one stopped channel. Confirm demo shortcuts have no live effects. Run scripts/verify.py and the native Linux checks. Per the operator decision on 2026-12-21, track macOS and Windows implementation gaps and native evidence in F-065 before packaging.

## Risks

Require explicit operator action. Never change agent session identity. Reconnect and reconcile uncertain outcomes before retry. No remote registration or invitation flows. Stop the service before reverting the build. Preserve existing state for a compatible version.

## Documentation

Update the README and closest design with commands, platform limits and recovery. Record evidence for docs/hld/16-development-backlog.md § F-017 in the S02 as-built entry.

## Linux reboot demonstration

Approved by Codex on 2026-12-21 for the S02 exit check. Include an opt-in Linux test under tests/linux_reboot using a disposable, networkless QEMU guest, a synthetic initramfs and a temporary ext4 disk. Exercise the installed service entry point, manual stop and a stopped channel across a guest reboot. Verify the boot ID changes, the manual stop is honored and an explicit restart restores the expected channel states. Fail on timeout or absent evidence. Never reboot the host or touch its service configuration. Document prerequisites and distinguish testing the service entry point from a full desktop login.
