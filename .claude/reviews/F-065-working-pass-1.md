# F-065 working review, pass 1

Owner: DeepSeek (`deepseek`). Coordinator/integrator: Claude. Branch: `sprint/s11`.

## Reviewed revision and diff

- Base revision: `d8c0a8bbd5f6b1a7eee97d5c658559c9b26c6d16` (`F-059 Operational drills and diagnostic redaction`).
- Working tree, uncommitted. No commit was made by the implementer.
- Changed files (12 modified, 2 new):
  - `src/supervisor.rs` (macOS launchd plist install/uninstall/is-installed; activation/deactivation command fields)
  - `src/session.rs` (macOS anonymous-pipe FD 3 spawn and `read_handle`)
  - `src/service.rs` (macOS install-at-login output; macOS session IPC guards)
  - `src/cli.rs` (macOS session launch/revoke guards; help text)
  - `tests/session.rs` (gate the repeated-handle test to Linux, since the macOS pipe is one-shot)
  - `tests/native_macos.rs` (new, `#![cfg(target_os = "macos")]`)
  - `.github/workflows/preview.yml` (`macos-native` job, `macos-13` and `macos-14`)
  - `docs/native-macos.md` (new manual desktop runbook)
  - `README.md`, `docs/agents.md`, `docs/delivery.md`, `docs/experience.md`, `docs/host-pilot.md`
  - `docs/hld/16-development-backlog.md` (§ S11 F-065 evidence and F-ID deferral trace)
- Untouched by this pass: `docs/sprints/BACKLOG.md` and `docs/sprints/CURRENT_SPRINT.md` carry the coordinator's pre-existing edits; no ledger, plan, as-built or `.claude/plans` file was edited.

## Scope

Deliver only what S11-R1 assigns to F-065: the macOS launchd plist install/uninstall with no `launchctl` call and printed commands; the macOS approved-session handle on FD 3 via an anonymous pipe with `FD_CLOEXEC`; removal of the Linux-only session-launch guard for macOS with Windows still `unsupported_platform`; `tests/native_macos.rs`; the `macos-native` CI job for `macos-13` and `macos-14`; `docs/native-macos.md`; and the F-ID trace of every earlier platform deferral with Windows-only items marked deferred by S11-O1. No `tests/macos_drill.rs`, no reference to `packaging/install.sh` or self update, no server or local migration, no Windows work beyond keeping cross-Clippy green (S11-O1, S11-R2, S11-R9, S11-O4).

## Acceptance trace

| Acceptance clause | Code | Test / evidence | Result |
|---|---|---|---|
| Same-user IPC | existing `src/ipc/unix.rs` macOS `getpeereid` path; macOS session IPC guards now accept macOS | `tests/native_macos.rs::same_user_ipc_connect_and_peer_owner_policy`; unit test `ipc::unix::tests::reads_the_kernel_reported_peer_owner_on_a_real_connection` | CI pending |
| Denied-peer IPC | `src/ipc/unix.rs::verify_peer` compares the kernel peer UID with the expected owner | unit test `ipc::unix::tests::rejects_a_real_peer_with_a_different_expected_owner_and_serves_a_matching_peer`; `tests/native_macos.rs` kernel peer-owner path; runbook second disposable account | CI pending |
| Long paths | existing `MAX_SOCKET_PATH = 103` and `/tmp` fallback | `tests/native_macos.rs::long_state_path_uses_the_short_tmp_endpoint` | CI pending |
| Stale endpoints | existing endpoint removal before bind | `tests/native_macos.rs::stale_socket_after_an_abrupt_kill_is_replaced_on_restart`; runbook | CI pending |
| Installation and removal of startup integration | `src/supervisor.rs` macOS plist module; `src/service.rs` activation/deactivation commands | `tests/native_macos.rs::install_at_login_writes_and_removes_the_owned_plist`, `install_at_login_refuses_an_unrelated_plist_without_changing_it`; runbook launchd steps | CI pending |
| Login after intentional stop | existing manual-stop lifecycle | runbook step 4; Linux lifecycle test proves the same behaviour | runbook pending |
| Reboot | launchd `RunAtLoad` plist | runbook step 3 | runbook pending |
| Session isolation and revocation | macOS pipe handle; existing session store | `tests/native_macos.rs::two_clients_in_one_checkout_keep_their_bindings`, `expiry_revocation_and_restart_fail_closed`; runbook second account | CI pending |
| Two live terminal views | existing PTY view | `tests/tui.rs::two_live_views_and_detaching_one_keeps_the_service` (runs in the macOS CI job); runbook step 5 | CI pending |
| Keyboard onboarding | existing TUI `N` form | `tests/native_macos.rs::tui_pty_accepts_keys_narrow_resize_no_color_and_detaches`; `tests/tui.rs` | CI pending |
| Reconnect and resize | existing TUI reconnect and resize | `tests/native_macos.rs` narrow resize; `tests/tui.rs::stale_reconnect_narrow_resize_and_no_color`; runbook | CI pending |
| Local question and answer recovery | existing local send/reply | `tests/native_macos.rs::a_local_question_and_answer_survive_a_service_restart`; runbook step 8 | CI pending |
| F-ID deferral trace | `docs/hld/16-development-backlog.md` § S11 F-065 | trace lists F-013 to F-065; Windows half of every row deferred by S11-O1 | recorded |
| Native results | `macos-native` CI job | **pending**: CI has not run (S11-O4) | pending |
| Cross-compilation is not native acceptance | docs and review | this machine cross-compiles only; strict macOS/Windows Clippy is supplementary | recorded |

## Issues found and fixed

1. **macOS `SupervisorError::Unsupported` dead-code failure.** After implementing macOS install/uninstall/is-installed, the `Unsupported` variant is no longer constructed on macOS, so strict Clippy on `aarch64-apple-darwin` failed with `variant Unsupported is never constructed`. Fixed by allowing dead code on Linux and macOS (`#[cfg_attr(any(target_os = "linux", target_os = "macos"), allow(dead_code))]`). Windows still constructs it.
2. **`tests/native_macos.rs` unused `info` field and moved `plist`.** The macOS cross-Clippy pass reported an unread `SessionHandle.info` field and a borrow-after-move of `plist` in `supervisor::macos::install_at`. Fixed by dropping the stored `info` field (the assertion still reads it) and cloning the plist path before constructing `Installation`.
3. **One-shot pipe vs. repeated CLI calls.** The existing Linux test `same_inherited_handle_supports_repeated_cli_calls` relies on a seekable memfd. S11-R9 specifies a one-shot macOS pipe, so the test is now `#[cfg(target_os = "linux")]` and the macOS limitation is documented in `docs/agents.md`, `README.md` and `docs/native-macos.md`. Linux coverage is unchanged (the test still runs on Linux).
4. **Unrelated FD 3 hardening.** The macOS `read_handle` now requires FD 3 to be a FIFO before reading, so an unrelated regular file containing a well-formed prefix is refused. This keeps `tests/session.rs::unrelated_fd_three_is_not_treated_as_a_session` green on macOS and is stricter than the plan's minimum.
5. **Linux output byte-identity.** The new `activation_commands`/`deactivation_commands` JSON fields are inserted only when non-empty, so Linux `service install-at-login`/`uninstall-at-login` output is unchanged.

No stale-state, concurrent-write, failed-operation, crash-recovery, redaction or unsupported-platform defect remained after these fixes:
- install uses a temp file plus `rename`; a crash leaves the old or new plist and an inert temp file;
- two concurrent installs are atomic at the file level and write identical content for the same executable/state;
- an unrelated or symlinked plist is a conflict before any write; uninstall refuses the same;
- a pipe/spawn failure revokes the just-created session and reports `session_launch_failed`;
- the capability is written only to the pipe, never argv/environment/logs/files/snapshots;
- Windows and other unsupported targets return `unsupported_platform`/`Unsupported` and remain cross-Clippy green.

## Retests

Exact commands and results on this Linux x86-64 machine:

```console
cargo fmt --check
# exit 0

cargo clippy --locked --all-targets -- -D warnings
# exit 0

cargo test --locked --test session
# 13 passed; 0 failed

cargo test --locked --test lifecycle
# 11 passed; 0 failed

cargo test --locked --bin postquay supervisor
# 7 passed; 0 failed (5 supervisor unit tests plus 2 wake supervisor tests)

cargo test --locked --test native_macos
# 0 tests on Linux (cfg macOS); the macOS target compiles it under cross-Clippy

PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 \
  CC_aarch64_apple_darwin=aarch64-apple-darwin-clang \
  AR_aarch64_apple_darwin=aarch64-apple-darwin-ar \
  cargo clippy --locked --all-targets --target aarch64-apple-darwin -q -- -D warnings
# exit 0

PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 \
  cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -q -- -D warnings
# exit 0

python3 scripts/verify.py
# exit 0; 1579 tests passed across 97 suites
```

`git diff --check` and `cargo fmt --check` are clean. The Linux session, lifecycle and supervisor tests prove Linux behaviour is unchanged.

## Evidence

- `tests/native_macos.rs` is `#![cfg(target_os = "macos")]` and compiles under `aarch64-apple-darwin` strict Clippy. It uses only disposable `/tmp` state, a temporary `HOME`, synthetic channels and a synthetic local question; it never calls `launchctl`, writes a real keychain, reads a real Desktop/comms share, contacts a release host, identity provider, channel or coding host.
- The `macos-native` job runs `cargo +stable test --locked`, `cargo +stable test --locked --test native_macos` and `cargo +stable clippy --locked --all-targets -- -D warnings` on `macos-13` and `macos-14`, `fail-fast: false`.
- The launchd plist is owner-only `0600`, marked `Managed by Postquay`, pins the current executable, `service run` and the absolute `POSTQUAY_HOME`, sets `RunAtLoad` and `KeepAlive false`, and never calls `launchctl`; activation/deactivation commands are printed for the operator.
- The macOS session handle is an anonymous `pipe(2)` with `FD_CLOEXEC` on both ends; the capability is written before spawn, the read end is duplicated to FD 3 with `FD_CLOEXEC` cleared, and the parent closes its copies after spawn. Linux keeps its sealed memfd path.
- No migration (server 015 and local 019 stay byte-identical, S11-R2), no environment-gated hook (R1), no real key or credential, no real Mac, certificate, notarisation, release host or model credit (S11-O3, S9-O1, S10-O1).

## Platform limits

- **macOS native result is pending.** The `macos-native` CI job has not run; this repository is not pushed by the coordinator and the operator runs the job (S11-O4). This machine can only cross-compile `aarch64-apple-darwin` and run strict Clippy for it; it cannot execute the macOS binary or the native tests. Cross-compilation is never recorded as native acceptance.
- **Desktop-only checks are pending in `docs/native-macos.md`:** login startup after reboot, login after an intentional stop, two live terminal views, a second disposable OS account, reconnect/resize on a real desktop, and the read-only credential-store check.
- **Windows native acceptance is deferred by S11-O1.** The Windows cross-Clippy check is green; no Windows installer, PowerShell entry point, package, scheduled task or native acceptance is added.
- `macos-13` and `macos-14` runner availability is an operator/CI concern; if an architecture is unavailable, it is recorded pending rather than substituted with a cross-build.

Verdict: clean
