# F-065 working review, pass 3

Owner: DeepSeek (`deepseek`). Coordinator/integrator: Claude. Branch: `sprint/s11`.

## Reviewed revision and diff

- Base revision: `d8c0a8bbd5f6b1a7eee97d5c658559c9b26c6d16` (`F-059 Operational drills and diagnostic redaction`).
- Working tree, uncommitted. No commit was made by the implementer.
- Reviewed the full uncommitted F-065 diff (pass 1 plus this pass 3 delta), including the new files, after the pass 2 finding in `.claude/reviews/F-065-working-pass-2.md`.
- Changed files (12 modified, 2 new):
  - `src/supervisor.rs` (macOS launchd plist install/uninstall/is-installed; activation/deactivation command fields)
  - `src/session.rs` (macOS unlinked, read-only shared-memory FD 3 spawn and `read_handle`; Linux memfd unchanged)
  - `src/service.rs` (macOS install-at-login output; macOS session IPC guards)
  - `src/cli.rs` (macOS session launch/revoke guards; help text)
  - `tests/session.rs` (repeated-handle test now runs on Unix, including macOS)
  - `tests/native_macos.rs` (new, `#![cfg(target_os = "macos")]`, 11 tests)
  - `.github/workflows/preview.yml` (`macos-native` job, `macos-13` and `macos-14`)
  - `docs/native-macos.md` (new manual desktop runbook, including the repeated-command session check)
  - `README.md`, `docs/agents.md`, `docs/delivery.md`, `docs/experience.md`, `docs/host-pilot.md`
  - `docs/hld/16-development-backlog.md` (§ S11 F-065 evidence and F-ID deferral trace)
- Untouched by this pass: `docs/sprints/BACKLOG.md` and `docs/sprints/CURRENT_SPRINT.md` carry the coordinator's pre-existing edits; no ledger, plan, as-built or `.claude/plans` file was edited.

## Scope

Deliver only what S11-R1 assigns to F-065: the macOS launchd plist install/uninstall with no `launchctl` call and printed commands; the macOS approved-session handle on FD 3 via `FD_CLOEXEC`; removal of the Linux-only session-launch guard for macOS with Windows still `unsupported_platform`; `tests/native_macos.rs`; the `macos-native` CI job for `macos-13` and `macos-14`; `docs/native-macos.md`; and the F-ID trace of every earlier platform deferral with Windows-only items marked deferred by S11-O1. No `tests/macos_drill.rs`, no reference to `packaging/install.sh` or self update, no server or local migration, no Windows work beyond keeping cross-Clippy green (S11-O1, S11-R2, S11-O4).

## Pass 2 finding fixed

**High: the macOS session handle could be read only once.** The pass 1 macOS path handed over an anonymous pipe and `read_handle` consumed it with `read`, so the first `postquay agent …` command drained the capability and every later command in the same session failed `session_required`.

Fix, following the pass 2 ruling:

- `src/session.rs` now creates a POSIX shared-memory object with a random 96-bit `O_CREAT|O_EXCL` name (`/pq` + 24 hex characters, short enough for the macOS name limit) and mode 0600, `ftruncate`s it to a fixed 4096 bytes, reopens it `O_RDONLY`, `shm_unlink`s the name immediately, and writes `postquay-session-v1:<capability>\n` at offset 0 through `mmap` only after the unlink. The read-write descriptor is closed before the spawn; only the read-only descriptor reaches FD 3 with `FD_CLOEXEC` cleared in `pre_exec`.
- `read_handle` checks the descriptor with `fstat` (regular object, exactly the fixed handle size) and `F_GETFL` (read-only), maps it read-only from offset 0 and unmaps it, so every agent command re-reads the same capability. An unrelated regular file of another size and a writable descriptor are refused.
- Every error path unlinks the name and closes the descriptors; if `shm_open` is unavailable the launch fails closed. The capability is written only after the name is gone, so even an abrupt crash between creation and unlink cannot leave a named object carrying it.
- The capability still never appears in argv, environment, logs, files or snapshots. The remaining difference from Linux's sealed memfd is stated in `docs/native-macos.md` and `docs/agents.md`: the macOS object is not sealed, but it is unnamed, read-only and memory-only.
- Tests: `src/session.rs` gains three `cfg(target_os = "macos")` unit tests (the same reader returns the same capability on repeated calls; an unrelated 85-byte regular file is rejected; a writable 4096-byte regular file is rejected). `tests/native_macos.rs` gains `one_approved_session_supports_repeated_agent_commands`, which runs two `agent context` calls and a send in one approved session and asserts all three succeed and the capability never appears in stdout or stderr. `tests/session.rs::same_inherited_handle_supports_repeated_cli_calls` is no longer Linux-gated, so the portable suite proves repeated CLI calls on macOS too. `docs/native-macos.md` gains a matching runbook step.

## Acceptance trace

| Acceptance clause | Code | Test / evidence | Result |
|---|---|---|---|
| Same-user IPC | existing `src/ipc/unix.rs` macOS `getpeereid` path; macOS session IPC guards accept macOS | `tests/native_macos.rs::same_user_ipc_connect_and_peer_owner_policy`; unit test `ipc::unix::tests::reads_the_kernel_reported_peer_owner_on_a_real_connection` | CI pending |
| Denied-peer IPC | `src/ipc/unix.rs::verify_peer` compares the kernel peer UID with the expected owner | unit test `ipc::unix::tests::rejects_a_real_peer_with_a_different_expected_owner_and_serves_a_matching_peer`; `tests/native_macos.rs` kernel peer-owner path; runbook second disposable account | CI pending |
| Long paths | existing `MAX_SOCKET_PATH = 103` and `/tmp` fallback | `tests/native_macos.rs::long_state_path_uses_the_short_tmp_endpoint` | CI pending |
| Stale endpoints | existing endpoint removal before bind | `tests/native_macos.rs::stale_socket_after_an_abrupt_kill_is_replaced_on_restart`; runbook | CI pending |
| Installation and removal of startup integration | `src/supervisor.rs` macOS plist module; `src/service.rs` activation/deactivation commands | `tests/native_macos.rs::install_at_login_writes_and_removes_the_owned_plist`, `install_at_login_refuses_an_unrelated_plist_without_changing_it`; runbook launchd steps | CI pending |
| Login after intentional stop | existing manual-stop lifecycle | runbook step 4; Linux lifecycle test proves the same behaviour | runbook pending |
| Reboot | launchd `RunAtLoad` plist | runbook step 3 | runbook pending |
| Session isolation and revocation | macOS shared-memory handle; existing session store | `tests/native_macos.rs::one_approved_session_supports_repeated_agent_commands`, `two_clients_in_one_checkout_keep_their_bindings`, `expiry_revocation_and_restart_fail_closed`; `tests/session.rs::same_inherited_handle_supports_repeated_cli_calls`; runbook second account | CI pending |
| Two live terminal views | existing PTY view | `tests/tui.rs::two_live_views_and_detaching_one_keeps_the_service` (runs in the macOS CI job); runbook step 5 | CI pending |
| Keyboard onboarding | existing TUI `N` form | `tests/native_macos.rs::tui_pty_accepts_keys_narrow_resize_no_color_and_detaches`; `tests/tui.rs` | CI pending |
| Reconnect and resize | existing TUI reconnect and resize | `tests/native_macos.rs` narrow resize; `tests/tui.rs::stale_reconnect_narrow_resize_and_no_color`; runbook | CI pending |
| Local question and answer recovery | existing local send/reply | `tests/native_macos.rs::a_local_question_and_answer_survive_a_service_restart`; runbook step 8 | CI pending |
| F-ID deferral trace | `docs/hld/16-development-backlog.md` § S11 F-065 | trace lists F-013 to F-065; Windows half of every row deferred by S11-O1 | recorded |
| Native results | `macos-native` CI job | **pending**: CI has not run (S11-O4) | pending |
| Cross-compilation is not native acceptance | docs and review | this machine cross-compiles only; strict macOS/Windows Clippy is supplementary | recorded |

## Other issues found and fixed during this microscope pass

1. **Crash window between write and unlink.** The pass 2 recipe writes the capability, then reopens and unlinks. A `SIGKILL` in that window would leave a named 0600 object carrying the capability. Fixed by reordering: `ftruncate`, reopen read-only, `shm_unlink`, then write through `mmap` on the read-write descriptor. The read-only descriptor sees the write through the same memory object, and no name ever carries the capability. On an unlink failure the object is zeroed before the launch fails closed.
2. **Writable descriptor acceptance.** `read_handle` initially checked only the regular-file type and size, so a writable descriptor with the right content would be treated as a handle. Added an `F_GETFL` access-mode check and a unit test; the launcher always hands a read-only descriptor.
3. **Padded object in test helpers.** `cat <&3` against the fixed-size shared-memory object emitted the capability line plus zero padding. The macOS session helpers now read exactly one line with the shell builtin, and the new native test uses the real CLI instead of `cat`.
4. **Stale one-shot documentation and gating.** `tests/session.rs` no longer gates the repeated-handle test to Linux, and `docs/agents.md`, `README.md`, `src/cli.rs`, `docs/native-macos.md` and the F-065 evidence no longer claim the macOS handle is a one-shot pipe. The runbook now includes the two-command check.

No stale-state, concurrent-write, failed-operation, crash-recovery, redaction or unsupported-platform defect remained after these fixes:

- the shared-memory name is unlinked before any capability is written; the read-write descriptor is closed before the spawn and the read-only descriptor is `FD_CLOEXEC` until `pre_exec` clears it on FD 3;
- an abrupt service restart still invalidates sessions (service memory only), and the handle object dies with the launched process;
- a `shm_open`/`ftruncate`/`mmap`/`spawn` failure revokes the just-created session and reports `session_launch_failed`; the capability is zeroed and unlinked on the error paths;
- the launchd plist install remains temp-then-rename, owner-only 0600, marked, conflict-refusing and idempotent, and never calls `launchctl`; Linux output is unchanged because the new command fields are inserted only when non-empty;
- the capability never appears in argv, environment, logs, files or snapshots;
- Windows and other unsupported targets still return `unsupported_platform`/`Unsupported` and remain cross-Clippy green.

## Retests

Exact commands and results on this Linux x86-64 machine:

```console
cargo fmt --check
# exit 0

cargo clippy --locked --all-targets -- -D warnings
# exit 0

cargo test --locked --test session
# 13 passed; 0 failed

cargo test --locked --bin postquay session::
# 10 passed; 0 failed (3 new macOS-only unit tests are cfg'd out on Linux)

cargo test --locked --test native_macos
# 0 tests on Linux (cfg macOS); 11 tests compile under macOS cross-Clippy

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

`git diff --check` and `cargo fmt --check` are clean. The Linux session, lifecycle, supervisor and full-suite tests prove Linux behaviour is unchanged.

## Evidence

- `tests/native_macos.rs` is `#![cfg(target_os = "macos")]` and compiles under `aarch64-apple-darwin` strict Clippy. It uses only disposable `/tmp` state, a temporary `HOME`, synthetic channels and a synthetic local question; it never calls `launchctl`, writes a real keychain, reads a real Desktop/comms share, contacts a release host, identity provider, channel or coding host. Every service child is owned by a `Drop` guard.
- The `macos-native` job runs `cargo +stable test --locked`, `cargo +stable test --locked --test native_macos` and `cargo +stable clippy --locked --all-targets -- -D warnings` on `macos-13` and `macos-14`, `fail-fast: false`.
- The launchd plist is owner-only `0600`, marked `Managed by Postquay`, pins the current executable, `service run` and the absolute `POSTQUAY_HOME`, sets `RunAtLoad` and `KeepAlive false`, and never calls `launchctl`; activation/deactivation commands are printed for the operator.
- The macOS session handle is an unlinked, read-only POSIX shared-memory object: random `O_EXCL` 0600 name, fixed 4096-byte size, read-only descriptor on FD 3 with `FD_CLOEXEC` cleared, name unlinked before the capability is written. Any number of agent commands re-read it from offset 0. Linux keeps its sealed memfd path.
- No migration (server 015 and local 019 stay byte-identical, S11-R2), no environment-gated hook (R1), no real key or credential, no real Mac, certificate, notarisation, release host or model credit (S11-O3, S9-O1, S10-O1).

## Platform limits

- **macOS native result is pending.** The `macos-native` CI job has not run; this repository is not pushed by the coordinator and the operator runs the job (S11-O4). This machine can only cross-compile `aarch64-apple-darwin` and run strict Clippy for it; it cannot execute the macOS binary, the new macOS unit tests or the native suite. Cross-compilation is never recorded as native acceptance.
- The macOS `shm_open`/`mmap`/`fstat` path, the two-command session test and the three macOS unit tests are compiled but not executed here. Their native result is pending with the CI job.
- **Desktop-only checks are pending in `docs/native-macos.md`:** login startup after reboot, login after an intentional stop, two live terminal views, a second disposable OS account, reconnect/resize on a real desktop, and the read-only credential-store check.
- **Windows native acceptance is deferred by S11-O1.** The Windows cross-Clippy check is green; no Windows installer, PowerShell entry point, package, scheduled task or native acceptance is added.
- `macos-13` and `macos-14` runner availability is an operator/CI concern; if an architecture is unavailable, it is recorded pending rather than substituted with a cross-build.

Verdict: clean
