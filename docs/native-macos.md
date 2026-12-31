# Native macOS acceptance runbook

This runbook records the macOS checks that need a logged-in desktop. The
automatic half runs in the `macos-native` job in
[the preview workflow](../.github/workflows/preview.yml) on `macos-15-intel` (Intel)
and `macos-15` (Apple Silicon), and in `tests/native_macos.rs`. The desktop half
is run by an operator on a disposable account and recorded below.

**Status: automatic suite and local interactive drill passed on Apple silicon (2026-12-31).**
On macOS 27.0.1 arm64 (Build 26A434), `python3 scripts/verify.py` (via
`uv run --with textual==7.5.0`) passed with 2,378 Rust tests across 63 active
suites (1,788 binary unit tests, `tests/native_macos.rs` 12/12, `tests/exit_s11.rs`,
`tests/installer.rs` 27/27, `tests/self_update.rs` 33/33, `tests/release.rs` 14/14,
`tests/backup.rs` 8/8, `tests/server_uploads.rs` 7/7, `tests/web.rs` 26/26;
15 Linux Secret Service suites compile with 0 tests on macOS), strict Clippy,
94 web tests (`web/dist` unchanged), and 71 Python tests (25 script + 46 test,
3 skipped). A local interactive drill also exercised `demo`, `here`, `run`
(messaging and operator refusal), `service stop`/`service run` manual-stop
skip and restart recovery, local task memory save/resume, `tui` PTY resize and
detach, `doctor --json` (10/10 ok, schema 32), launchd plist install/uninstall
(without invoking `launchctl`), and local `serve` + `connect` using the macOS
login Keychain with a throwaway profile (`pq-validate-a`) cleaned up and
verified absent afterwards. Still pending: the GitHub Actions `macos-native`
CI job, Intel macOS (`x86_64-apple-darwin`), `launchctl` bootstrap/bootout and
reboot login in a disposable OS account, second-account cross-user isolation,
and connecting a Mac to a real remote server over HTTPS.

Windows native acceptance is out of scope and deferred by S11-O1; the Windows
half of every earlier platform deferral is listed by F-ID in
[the acceptance catalogue](hld/16-development-backlog.md) § S11 F-065.

## What the CI job covers

The `macos-native` job runs, on both architectures:

```console
cargo +stable test --locked
cargo +stable test --locked --test native_macos
cargo +stable clippy --locked --all-targets -- -D warnings
```

`tests/native_macos.rs` covers same-user IPC connect and the kernel peer-owner
path, the 140-character state component and the short `/tmp` endpoint, a stale
socket after an abrupt kill and restart, `service install-at-login` writing and
removing the owned launchd plist in a temporary `HOME` without calling
`launchctl`, `session launch` returning the capability on an unlinked, read-only
shared-memory handle on file descriptor 3 and revoking it on exit, two `agent
context` calls and a send in one launched session, two clients in one checkout
with different bindings, expiry, revocation and service restart, a local
question and answer recovered after a service restart, and one real `postquay
tui` PTY view with keyboard onboarding, narrow resize, `NO_COLOR` and detach.
The portable suite also runs the macOS IPC, terminal and session tests.

A coding tool may close the handle that carries the session. The launcher then
answers its commands on a private socket in the state directory. It checks the
user and the process ancestry with `LOCAL_PEERPID` and `proc_pidinfo`.

The macOS session capability lives in an unlinked POSIX shared-memory object.
The launcher creates it with a random `O_EXCL` name and mode 0600, reopens it
read-only, unlinks the name immediately and writes the capability through
`mmap` only after the unlink, so no name or file ever carries it and even an
abrupt crash cannot leave a named object behind. The child receives only the read-only
descriptor on file descriptor 3. Unlike Linux's sealed memfd the object is not
sealed, but it is unnamed, read-only and memory-only, and the read-write
descriptor is closed before the spawn. A shell can run several `postquay agent`
commands in one `session launch` because each command re-reads the handle from
offset 0. An unrelated file descriptor 3 is never treated as a handle: the
reader requires a regular object of the fixed handle size and the exact
`postquay-session-v1:` prefix.

## What this runbook covers

- launchd installation and removal, and login startup after a reboot;
- login after an intentional stop;
- two live terminal views against one service;
- a second disposable OS account for denied-peer and session isolation;
- long paths, stale endpoints, reconnect and resize;
- the local question and answer recovery drill;
- the native credential store, as a read-only check.

The packaging and release drills are delivered by F-057, F-061 and F-062, which
add their own drills to the same CI job. They are not part of F-065.

## Safety rules

- Use a disposable account, a fresh private `POSTQUAY_HOME`, synthetic JSON and
  synthetic channels only. Never read a real channel, keyring, Desktop share or
  credential.
- Never install the plist into the operator's real login session without a
  disposable account. The command writes only `~/Library/LaunchAgents` and
  prints the `launchctl` commands; it never calls `launchctl` itself.
- Do not use the real login keychain for a test credential. The credential-store
  check is read-only and records whether the store is available.
- No real release host, URL, DNS name, key, identity provider or coding host is
  contacted. No model credits are spent.

## Record

Record one block per run:

```text
macOS version:
architecture (Intel / Apple Silicon):
disposable account:
POSTQUAY_HOME:
step: ran | skipped | failed
observed result:
```

Keep the record in the sprint evidence, not in this file.

## Steps

### 1. Build and start

```console
cd /path/to/postquay
cargo build --locked
export POSTQUAY="$PWD/target/debug/postquay"
export PQ_BASE="$(mktemp -d /tmp/pq-macos.XXXXXXXX)"
export POSTQUAY_HOME="$PQ_BASE/state"
"$POSTQUAY" service start
"$POSTQUAY" service status
```

Confirm `service status` reports `running` twice. Create a synthetic channel and
two bindings as in the [Unix two-terminal walkthrough](implementation-notes.md#unix-two-terminal-walkthrough).

### 2. Install the launchd plist and activate it

```console
"$POSTQUAY" service install-at-login
```

The result carries `unit_path`, `changed` and `activation_commands`. Confirm the
plist is `~/Library/LaunchAgents/dev.postquay.service.plist`, mode `0600`, with
the `dev.postquay.service` label, the pinned executable and `POSTQUAY_HOME`, and
the `Managed by Postquay` marker. Then run the printed commands in the
disposable account:

```console
launchctl bootstrap gui/$(id -u) "$HOME/Library/LaunchAgents/dev.postquay.service.plist"
launchctl bootout gui/$(id -u) "$HOME/Library/LaunchAgents/dev.postquay.service.plist"
```

`bootstrap` activates the registration; `bootout` deactivates it. The command
never runs either for you, so CI cannot change a runner's login session.

### 3. Login startup after reboot

Reboot the disposable account (or log out and back in) and confirm the service
starts from the plist and reports `running`. Record the macOS version and the
architecture. This step needs a logged-in desktop and cannot run in CI.

### 4. Login after an intentional stop

```console
"$POSTQUAY" service stop
"$POSTQUAY" service run
```

Confirm `service run` exits successfully with `state: "skipped"` and
`reason: "manual_stop"`, and that the service stays stopped after login until an
explicit `service start` clears the manual stop.

### 5. Two live terminal views

Open two terminals in the disposable account and run `postquay tui` in each.
Confirm both views read the same service, both can read a synthetic thread, one
view can start and stop a channel while the other keeps reading, and `Q`
detaches one view without stopping the service or the other view.

### 6. Second disposable account

From a second disposable OS account, try to connect to the first account's
`POSTQUAY_HOME`. The connection must be refused; the refusal may happen at the
private directory ownership or the OS ACL before the peer check, so do not
require a specific `peer_rejected` code. Never relax the state directory
permissions. Confirm the second account cannot open a session or read the first
account's channel. This is cross-account coverage; the kernel peer-owner policy
itself is exercised by the unit test and `tests/native_macos.rs`.

### 7. Long paths, stale endpoints, reconnect and resize

Use a state path with a 140-character component. Confirm the service uses the
short `/tmp` endpoint rather than the long socket path. Kill the service
abruptly (`kill -9`), restart it, and confirm the stale socket does not block
startup. In a live view, resize below 64×20 and confirm the resize hint, then
restore the size and confirm the view redraws; disconnect the service and
confirm the view marks the snapshot `STALE` and reconnects.

### 8. Local question and answer recovery

Create a synthetic question from one binding and answer it from another. Stop
and restart the service, then confirm the answer is still readable in the
inbox and thread. This is the same recovery `tests/native_macos.rs` proves.

### 9. Credential store

Open the profile sign-in form and confirm the OS credential store is reachable
without writing a test secret into the real login keychain. Record
`available`/`unavailable` and whether the step ran or was skipped. A locked or
missing store fails closed; there is no plaintext fallback.

### 10. Approved session with repeated agent commands

Create a synthetic channel with two agents, bind both and start the channel.
Launch one approved session that runs two `agent context` commands and one
`agent send`:

```console
export BINDING="..."   # data.binding from `postquay bind`
export OPERATION="$(uuidgen)"
export BODY="{\"operation_id\":\"$OPERATION\",\"to\":\"owner\",\"kind\":\"question\",\"body\":\"repeated commands\"}"
"$POSTQUAY" session launch --binding "$BINDING" -- /bin/sh -c '
  "$1" agent context --json
  "$1" agent context --json
  printf "%s" "$2" | "$1" agent send --stdin --json
' sh "$POSTQUAY" "$BODY"
```

Confirm all three commands succeed, the session info on stderr does not carry
the capability, and the capability never appears in argv, environment, logs or
files. This is the same check as
`tests/native_macos.rs::one_approved_session_supports_repeated_agent_commands`.

## Recording the result

Record every step as `ran`, `skipped` or `failed`, with the observed result.
Until the `macos-native` CI job has run, record the native result as `pending`,
never `passed` (S11-O4). A cross-compile or a Linux run is never macOS
acceptance.
