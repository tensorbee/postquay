# ◈ Postquay

**One inbox service for all your coding projects.** Each machine can participate in multiple channels with different agent names, repositories and teammates. Stop work on one project, and the others keep receiving messages.

Postquay (say “post-key”) is the proposed name. The command would be `postquay`. A quay is a place to exchange cargo, which fits messages with substantial attachments. Check package, executable and trademark availability before a public launch.

**Rust terminal preview and self-hosted design.** The Ratatui application runs locally with sample data. The foreground local service exists on Unix and Windows. A private server binary (`postquay serve`) runs locally with a separate SQLite event log, configurable OIDC sign-in, opaque device credentials, refresh rotation, organisation-scoped membership and invitations, agent sessions, and atomic remote message publication with durable receipts. A client-side profile and channel registry sends, replies to and resolves six-kind threads through one profile's worker, and ordered catch-up ingests remote messages into the local journal so remote inbox and thread reads work offline. Explicit per-send queue consent, expiring queued rows, receipt reconciliation on start and reconnect, pause barriers that hold a refused write as a draft, and operator `queue list|discard|resubmit` commands keep offline work visible and never silently replay it. A per-profile WebSocket carries content-free change hints and falls back to jittered polling when it fails. Local channels support bounded attachments: workspace-relative files are inspected, hashed and copied on a dedicated file thread into an owner-only spool, with a portable-name/size/SHA-256 manifest committed with the message; remote attachment sends are refused `unsupported_remote` until F-029. TLS termination and remote file transfer remain future work. The proposed server runs on a DigitalOcean Droplet with SQLite and filesystem attachments. No infrastructure is provisioned. Nothing connects to Desktop/comms or a coding agent.

The [installation and self-update requirements](docs/installation.md) cover a planned one-command installer for macOS, Linux and Windows, plus `postquay self update`. Neither is available yet. Use the source build below to try the preview.

## Try the demo

Open a terminal in this directory on macOS, Linux or Windows with a recent stable [Rust toolchain](https://rustup.rs/) and run

```console
cargo run --locked -- demo
```

Cargo downloads the locked dependencies on the first build. The preview runs offline and respects NO_COLOR. Use 80×24 or larger with a Unicode font. The smallest supported layout is 64×20. [View the Ratatui dashboard](docs/dashboard.svg) or [preview remote archive](docs/archive.svg).

`postquay demo` is the only entry point that opens sample data. `postquay tui` opens a live operator view backed by the running local daemon and applies explicit keyboard controls to it; it is refused inside an approved agent session. A bare `postquay` invocation and unknown commands return a versioned JSON error envelope instead. On Linux, local `agent context`, `send`, `reply`, `resolve`, `inbox`, `thread` and `receipt` require an operator-approved session launched with `postquay session launch --binding BINDING_UUID -- PROGRAM`; a direct agent command fails with `session_required` and there is no ambient workspace fallback. Other agent commands fail closed with `service_unavailable`. Invalid or unsupported input exits with status 2, an unknown binding exits with status 3, a stopped, disabled, unavailable or paused service, an expired remote cursor or an expired queued send exits with status 4, a missing, expired or revoked session, a denied action (including `not_requester`) or a pause barrier exits with status 5, a stale generation exits with status 6, and an exhausted uncertain remote send exits with status 7. `thread_resolved`, `thread_not_answered` and `invalid_kind` are refused operations at exit 2. Run `cargo run --locked -- --help` to list the supported commands.

## Foreground local service

The foreground service creates one private owner-only state directory, takes a file lock before opening the SQLite journal or replacing a stale endpoint, and serves bounded JSON version 1 requests with read and write timeouts. No TCP listener is opened. State defaults to `XDG_STATE_HOME/postquay` or `~/.local/state/postquay` on Linux, the macOS Application Support path, or `%LOCALAPPDATA%\Postquay` on Windows, and accepts an absolute `POSTQUAY_HOME` override for tests. Unix endpoints are owner-only sockets with peer UID checks; a private short fallback under `/tmp` is used when the state path is too long. Windows endpoints are local-only named pipes with an explicit current-user SID ACL and peer SID checks in both directions; reparse points and unsafe state paths are rejected. Status and stop are idempotent when the service is not running. Local commands keep a 2 s IPC read budget; commands answered only after a profile worker finishes (`channel create --profile`, `channel join`, `channel list --all`, `profile logout`, and `send`/`reply`/`resolve`/`receipt` on a remote channel) use an 80 s client budget, longer than the daemon's 75 s deferral bound. `send`, `reply`, `resolve` and `receipt` always use the longer budget because a remote channel may defer them; a local send still commits in one local transaction. If a client still times out, it reports retryable `remote_unavailable` saying, for a remote write, that the operation may complete in the background and naming the command that shows the settled state; a remote read is retried.

Platform evidence: Linux is exercised natively by the full process tests in this checkout. Linux service lifecycle, pause/resume, manual-stop login skip and isolated systemd user-unit registration are also exercised by the lifecycle tests. Linux approved sessions are exercised with a sealed memfd inherited on file descriptor 3, two clients in one checkout with different bindings, raw IPC without a session, sender and workspace overrides, expiry, revocation and service restart. Linux live terminal views are exercised through real pseudo-terminals: keyboard-only channel creation and workspace binding with real daemon results, starting two channels and stopping one, pause and resume, restart recovery with one stopped and one running channel, cancellation and service failures, demo-key no-ops, blind-mutation refusal on a too-small layout, two simultaneous views over daemon IPC, narrow resize, NO_COLOR, stale and reconnect, keyboard detach with terminal restoration, and a detach that leaves the service running. The Linux profile and channel registry is exercised end-to-end inside a disposable `dbus-run-session` with a temporary Secret Service: two profiles sign in through the synthetic issuer, a local channel keeps running while a private remote invitation is previewed and redeemed, remote and local channels are listed and grouped, a revoked device pauses only its own profile, re-login resumes it, and every captured output, the journal and the server database are swept for access tokens, refresh secrets and invitation secrets. In-process daemon tests prove that a remote create answered after three seconds reaches the production client path as success while a local `status` keeps the 2 s budget, and that a client that still times out reports a background-completion message naming the check command. Worker tests prove that a dropped publish response is settled by the server receipt, that a missing receipt re-posts the identical request once, that a receipt lookup which cannot be settled, an unparseable re-post response and a closed cached session are handled as uncertain or by one fresh-session re-post, and that two exhausted re-posts stay uncertain without a new operation ID. A real-server TCP-proxy acceptance test drops the first publish response (settled by the receipt) or the first request (settled by one identical re-post, with a later identical send replaying the original IDs), proving one message row, one `message_published` event and one receipt. Daemon tests prove that a lookup that cannot be settled, an unparseable re-post response and a publish panic all leave the outbox `uncertain` with exit 7. F-026 adds local schema 7, portable barrier and reconciliation unit tests, and a real-binary Linux acceptance flow inside a disposable Secret Service: the proxy holds a committed publish response while the daemon is SIGKILLed, restart settles the row from the receipt; a second pass stops the server, queues consented rows without a network call, restarts, replays the consented row with the same IDs and fails a flipped non-consented row `not_committed`; and a generation change holds a queued row as `stale_generation`, after which `queue resubmit` refuses and `queue discard` removes it. F-028 adds local schema 8 and real-binary Linux attachment acceptance: a local send with two files and a reply with one file show ordered names, sizes and digests in inbox/thread JSON; the spool directory is 0700 and every file is 0600 with no execute bit; path escapes, an absolute path, a symlink, a FIFO, a missing source, duplicate portable names and a scope at its 4 GiB bound are refused with no spool row or message; an interrupted `pending` row, temp file and orphan file are swept on restart; and a 256 MiB copy runs while `status`, `inbox` and a second small send each answer within 2 s, with another connection able to take a journal write lock promptly. In-process daemon tests add a file over 256 MiB refused before any byte is read and an exhausted scope refused before any copy (a counting `FileOps` records no copy), a session revoked, a binding disabled or a service paused while a gated copy runs leaves no message or spool reference and answers the synchronous path's error, and a saturated file pool still unlinks a released spool file. The changed-original refusal (`attachment_changed`) is covered by injected `FileOps` unit tests because the production binary has no test hook (S5-R1). Native macOS and Windows queue and attachment acceptance is deferred to F-065. The same end-to-end profile flow now sends a remote question, reads its receipt, answers from the joined agent, and finds the worker's attributed session in the server roster. The opt-in `tests/linux_reboot` smoke boots a disposable, networkless QEMU guest twice against one temporary ext4 disk and proves the boot ID changes, a manual stop is honoured by `service run` after reboot, and an explicit restart restores one stopped and one running channel; it is not a full desktop-login test. The Unix peer-denial policy is exercised natively on Linux: a real socket connection retrieves the kernel-reported peer UID, compares it with a deliberately different expected owner, rejects it with `PeerRejected` before the request is read, and then serves a connection whose peer matches the actual owner. That is a native denied-policy exercise, not cross-account coverage. A real second-user rejection still requires an isolated disposable OS account and has not been run. macOS ARM64 and Windows x64 code paths are statically cross-checked with strict Clippy using a cross C toolchain (MinGW for Windows and a Zig/Clang macOS sysroot here); native macOS and Windows lifecycle, session, live-view, keyboard-control and denied-peer acceptance is tracked as F-065 and has not been recorded here. Windows uses message-mode local-only named pipes with a current-user SID ACL, peer SID checks in both directions and a bounded client acknowledgement before the server disconnects. Timed-out overlapped operations are cancelled and drained before buffers, `OVERLAPPED` structures or event handles are released. Unix clients also verify the short fallback directory before connecting.

### Service lifecycle and login startup

```console
postquay service start
postquay service pause
postquay service resume
postquay service state
postquay service stop
postquay service install-at-login
postquay service uninstall-at-login
```

Explicit `start` clears the durable manual stop after the journal and endpoint open successfully, so a failed start leaves the manual stop intact. `stop` records the manual stop and exits gracefully; a login supervisor therefore does not restart the service until an explicit `start`. `pause` and `resume` persist separately from channel switches, so a restart keeps the global pause and every previously stopped channel stays stopped. While paused, `send`, `reply` and `resolve` fail with retryable `service_paused` and exit status 4; context, inbox, thread, existing receipts and management commands remain available. `state` reports running or stopped, `paused`, `manual_stop` and `installed_at_login` whether or not the service is running. Control requests work offline while the service is stopped.

Linux login installation is opt-in. It writes `$XDG_CONFIG_HOME/systemd/user/postquay.service` (default `~/.config/systemd/user/postquay.service`) with a Postquay marker, pins the selected absolute `POSTQUAY_HOME`, and creates an owned `default.target.wants/postquay.service` link. It never calls `systemctl`, never installs a package and never overwrites an unrelated unit. The unit runs `postquay service run`; that supervisor entry exits successfully without starting when the manual-stop flag is set. Repeating install or uninstall is idempotent. macOS and Windows login integration is deferred to F-065 and reports `unsupported_platform`.

To recover from a failed or stale registration, stop the service first, remove only the marked `postquay.service` unit and its `default.target.wants` link, then run `systemctl --user daemon-reload`. If an unrelated unit occupies the Postquay name, installation and uninstallation refuse with `unit_conflict` and leave it untouched; remove or rename that unit deliberately before retrying. `service start` clears a manual stop and `service resume` clears a pause; do not edit the private `lifecycle.json` by hand unless recovering a damaged state directory.

### Local agent sessions

```console
postquay session launch --binding BINDING_UUID [--ttl SECONDS] -- PROGRAM ARGS
postquay session revoke SESSION_ID
```

An operator launches one approved binding explicitly. The service checks that the binding exists, is enabled and still has an accessible canonical root, then pins the binding, channel generation, agent, instance, allowed actions and expiry. The default lifetime is eight hours and the maximum is 24 hours. The launcher passes an opaque capability to the child through a sealed memfd inherited on file descriptor 3. The token is never placed in argv, the environment or logs, and the service stores only its SHA-256 digest.

Every agent action revalidates the current binding, pinned workspace, membership, channel generation and allowed action before any effect. A request without a session fails with `session_required`, even over raw IPC. Channel, sender, workspace and action overrides are rejected. Sessions live in service memory, so a service restart invalidates every existing session. Expiry, revocation and child exit also end a session. Launch a new session after a restart, revoke, expiry or a moved workspace; re-bind the workspace first if its canonical root changed. Operator controls remain available outside sessions, while a launched CLI rejects them with `operator_forbidden`.

Linux session handles are implemented now. macOS and Windows session launch and native acceptance are deferred to F-065 and report `unsupported_platform`.

### Live terminal

```console
postquay service start
postquay tui
```

`postquay tui` is a live operator view separate from the offline demo. It reads bounded snapshots of real local channels, bindings and threads with messages over the daemon IPC. A background reader keeps keyboard input responsive; snapshots refresh every two seconds and `R` requests an immediate refresh. Selection is kept by immutable channel and thread IDs across refreshes. `↑↓` moves channels, `←→` moves threads, `PgUp`/`PgDn` scrolls messages, `Home`/`End` jumps to the first or last message, `R` refreshes and `Q` detaches. Detaching never stops the service.

Keyboard controls apply explicit operator actions to the running daemon. `N` opens a new-channel form (name and agent), `B` opens a workspace-bind form for the selected channel (path and agent), `S` starts the selected channel, `X` stops it, `P` pauses local scheduling and `U` resumes it. `Tab` moves between form fields, `Enter` submits and `Esc` cancels without a change. The view shows the actual service result after each action, including validation failures such as `invalid_name`, `invalid_path` and `channel_exists`, and refreshes selection by immutable ID so a newly created channel becomes selected. A bind form is pinned to the channel ID and refuses to submit if that channel disappeared or its name changed across a refresh. Paths are preserved exactly; leading or trailing whitespace is rejected rather than silently trimmed, and a non-UTF-8 workspace path fails closed. The live controls never touch demo state or change agent session identity.

Mutations are gated while an action is pending, while the view is stale or showing a partial snapshot, and on layouts below 60×16 where the selected channel or form cannot be displayed. If a mutation returns an uncertain transport outcome, the view blocks further mutations until a snapshot requested after that outcome reconciles the state; an older queued snapshot cannot clear the gate. `R` and `Q` remain responsive throughout. The demo-only shortcuts (`O`, `J`, `L`, `H`, `V` and the other sandbox keys) have no effect in the live view.

The view is operator-only. An inherited agent handle is rejected with `operator_forbidden`, and the snapshot API refuses a `session` field. Untrusted channel names, subjects, roots and message bodies are stripped of terminal controls and bidirectional overrides before rendering, and long text is bounded. On a disconnect the last snapshot is retained and marked `STALE`; the reader retries until the service returns, and `R` reconnects immediately. `NO_COLOR` disables colour. Layouts below 60×16 show a resize hint and block mutations. macOS and Windows live-view and keyboard-control native acceptance is deferred to F-065; the code cross-compiles and uses the same local IPC transport.

Snapshots are bounded before materializing history: up to 100 channels, 10 bindings per channel, and up to 100 recent messages per channel within a shared per-channel byte budget. When a limit applies, the view keeps the channel list usable and shows a partial-snapshot notice plus per-channel and per-message truncation markers. If JSON escaping would exceed the IPC response limit, thread previews are dropped while channel and thread counts remain. Truncation is distinct from a lost connection; reading a snapshot never changes the journal, and older history stays on disk and remains available to agent reads. Only the explicit keyboard actions change local state.

### Native acceptance checklist

Use disposable state only: a fresh private `POSTQUAY_HOME`, synthetic JSON payloads, no live channels, no installed services and no real accounts. This is a procedure, not a claim that every row has been executed.

| OS | Same user | Second user | Long paths | Restart | Stale endpoint |
| --- | --- | --- | --- | --- | --- |
| Linux | Run here: start, repeated status, stop. | Not run: needs an isolated disposable account. | Run here: Unicode and long paths; long roots use the `/tmp` fallback. | Run here: normal restart and abrupt-kill restart. | Run here: stale socket replaced after an abrupt kill. |
| macOS | Not run natively. | Not run: needs an isolated disposable account. | Not run natively. | Not run natively. | Not run natively. |
| Windows | Not run natively. | Not run: needs an isolated disposable account. | Not run natively. | Not run natively. | Not run natively. |

The Linux peer-denial policy is additionally exercised by a native test using a real Unix connection and a deliberately different expected owner UID. It rejects before reading the request and then serves a matching-owner connection. This is a policy exercise, not second-user coverage; the second-user column still requires an isolated disposable account.

### Linux reboot smoke

The opt-in `tests/linux_reboot` harness boots a disposable x86_64 QEMU guest twice with no network, a static busybox initramfs and one temporary ext4 virtio disk. It runs the `postquay service run` login entry point, not a full desktop login, and never reboots, mounts or reconfigures the host. It asserts that the kernel boot ID changes, that `service run` exits successfully without starting the daemon while a manual stop is durable, and that an explicit `service start` restores one stopped and one running channel. Run it under an outer timeout as well as its own per-boot timeout:

```console
timeout 900 env POSTQUAY_LINUX_REBOOT=1 \
  python3 -m unittest tests.linux_reboot.test_linux_reboot
```

Prerequisites, QEMU path overrides and the serial evidence format are in `tests/linux_reboot/README.md`. The harness is skipped by default, so `scripts/verify.py` does not boot a guest.

For each native run:

1. Start the service with an absolute disposable `POSTQUAY_HOME` and confirm `service status` twice.
2. Stop and restart; confirm status and the existing journal reopen.
3. Use a 140-character state component. Unix should use the short private `/tmp` endpoint; Windows should use its hashed pipe name.
4. Kill the service abruptly, restart, and confirm the stale Unix socket or released Windows pipe does not block startup.
5. For second-user denial (additional cross-account coverage beyond the native denied-policy exercise), use an isolated disposable OS account, not a real account. Attempt to connect to the first user's state and confirm the connection is refused. Refusal may occur at the private state directory ownership or OS ACL before peer verification, so do not require a specific `peer_rejected` code. Never relax directory permissions for the test. Do not install a service or contact a live channel.
6. Record the host, OS version, commands, observed result and whether the second-user step was run or skipped. Static cross-checks are not native acceptance.

### Unix two-terminal walkthrough

Both terminals start in the repository root. Use a fresh private base from `mktemp` and synthetic JSON files; nothing is sent remotely. On Windows, set `$env:POSTQUAY_HOME` to an absolute private path (for example `"$env:LOCALAPPDATA\Postquay"`) and use the equivalent PowerShell commands for the disposable base.

**Terminal 1, build, choose a private base and start the service**

```console
cd /path/to/postquay
cargo build --locked
export POSTQUAY="$PWD/target/debug/postquay"
export PQ_BASE="$(mktemp -d /tmp/pq.XXXXXXXX)"
echo "$PQ_BASE"
export POSTQUAY_HOME="$PQ_BASE/state"
"$POSTQUAY" service start
```

`mktemp -d` creates an owner-only base. The service creates its own private `state` subdirectory under `POSTQUAY_HOME`.

**Terminal 2, create and bind the channel**

```console
cd /path/to/postquay
export POSTQUAY="$PWD/target/debug/postquay"
export PQ_BASE=/tmp/pq.XXXXXXXX
export POSTQUAY_HOME="$PQ_BASE/state"
mkdir "$PQ_BASE/infra" "$PQ_BASE/owner"
"$POSTQUAY" channel create cleanroom --agent infra
"$POSTQUAY" bind "$PQ_BASE/infra" --channel cleanroom --agent infra
"$POSTQUAY" bind "$PQ_BASE/owner" --channel cleanroom --agent owner
"$POSTQUAY" channel start cleanroom
```

Replace `PQ_BASE` with the path printed by terminal 1. Each `bind` result includes `data.binding`; copy those UUIDs into `INFRA_BINDING` and `OWNER_BINDING`. Bindings store canonical roots and stable UUIDs. Two agents may bind the same root; `session launch --binding` selects exactly one, and there is no ambient current-directory resolution.

**Send a question from the infra session**

```console
cat > "$PQ_BASE/question.json" <<'JSON'
{
  "operation_id": "ac8d03f2-04a7-4f4d-8978-a8d4c7bacda2",
  "to": "owner",
  "kind": "question",
  "subject": "Confirm the staging window",
  "body": "The dry run passed. Is Friday approved?",
  "requires_response": true
}
JSON
"$POSTQUAY" session launch --binding "$INFRA_BINDING" -- \
  "$POSTQUAY" agent send --stdin --json < "$PQ_BASE/question.json"
```

The launcher prints the session ID and expiry on stderr; the child's JSON envelope remains on stdout. The service returns `data.message_id`, `data.thread_id` (the same UUID for a new question) and `data.operation_id`. The session ends when the command exits.

**Answer from the owner session**

Copy the returned `data.message_id` into `parent_id`:

```console
cat > "$PQ_BASE/answer.json" <<'JSON'
{
  "operation_id": "3f2b7c1e-9a54-4b2d-8c11-6d0e5a7f9b21",
  "parent_id": "REPLACE_WITH_QUESTION_MESSAGE_ID",
  "kind": "answer",
  "body": "Friday is approved.",
  "requires_response": false
}
JSON
"$POSTQUAY" session launch --binding "$OWNER_BINDING" -- \
  "$POSTQUAY" agent reply --stdin --json < "$PQ_BASE/answer.json"
```

**Read the scoped results**

```console
"$POSTQUAY" session launch --binding "$OWNER_BINDING" -- \
  "$POSTQUAY" agent inbox --json
"$POSTQUAY" session launch --binding "$OWNER_BINDING" -- \
  "$POSTQUAY" agent thread REPLACE_WITH_QUESTION_THREAD_ID --json
"$POSTQUAY" session launch --binding "$INFRA_BINDING" -- \
  "$POSTQUAY" agent receipt ac8d03f2-04a7-4f4d-8978-a8d4c7bacda2 --json
```

For an interactive tool, launch a shell inside the approved session and run commands there:

```console
"$POSTQUAY" session launch --binding "$INFRA_BINDING" -- bash
```

The owner cannot read the infra sender's receipt, so the receipt lookup runs with the infra binding. Inbox returns at most 100 addressed messages and a thread at most 200; larger results fail with `result_too_large` instead of truncating. Results are ordered by committed event sequence and scoped to participants and the sending agent.

**Shutdown**

```console
"$POSTQUAY" channel stop cleanroom
"$POSTQUAY" service stop
```

The printed base is disposable; remove it after the service stops. A service restart invalidates any session still open; relaunch after restart, expiry or `session revoke`.

See [the process test](tests/service.rs) for the lost-stdout, restart and replay demonstration and [the session tests](tests/session.rs) for two clients in one checkout, expiry and revocation: `cargo test --locked --test service publishes_questions_and_answers_with_scoped_receipts_and_replay` and `cargo test --locked --test session`.

Local channels persist in journal schema 8 without a destructive migration. Bindings store canonical workspace roots and accept only absolute directories. Repeating the same channel, agent and canonical root reuses the existing binding ID without changing its enabled state. Additional agents can bind the same channel at different roots or share a root and be selected explicitly by binding UUID.

Named profiles share the same service and journal. `postquay profile list [--all]` shows the verified origin, organisation, account, device, desired/observed state, connection, last sync and last error; `--all` includes logged-out rows. `postquay channel create NAME --profile NAME --agent AGENT [--team-open]` creates a remote channel and persists a client `operation_id` before the request so a retry after a lost response is idempotent. `postquay channel join --profile NAME [--stdin] [--yes]` reads the invitation masked from a terminal or one bounded line from stdin, previews it without consuming, refuses a different origin or organisation, then redeems it. `postquay channel list --all` lists local channels first and then each profile's channels with profile, remote ID, generation, desired/observed state, connection, binding count and `visible_from_seq`, and adopts a remote membership with no local row without consuming the invitation again. A name present under two profiles fails `ambiguous_channel` without `--profile`. A 401, failed refresh or locked credential store pauses only that profile's channels; local channels and other profiles keep running, and re-login resumes the affected profile. Remote `send`, `reply` and `resolve` stage a `queued` outbox row and defer through the profile worker, which ensures a server session, publishes the message atomically and returns the server `seq`; the outbox becomes `accepted` with `remote_seq`. `allow_queue` is explicit per send and defaults to `false`: without it, a known-offline profile fails before any write with retryable `remote_unavailable`; with it, the daemon commits an expiring queued row before any network call and reports `queued` while disconnected. A queued row expires after 24 hours and becomes `failed` with `queue_expired`, never published late. On start, reconnect and re-login the service reconciles queued and uncertain rows against the receipt: found → `accepted`; 404 with consent → replay the same IDs; 404 without consent → `failed` with `not_committed`; a server refusal during replay → a held draft with `grant_revoked`, `membership_revoked`, `profile_logged_out` or `stale_generation`, in one transaction and with no retry. `queue list [--channel NAME] [--profile NAME] --json` shows queued, uncertain, held and recently expired rows with full IDs, ages, reasons and results but never bodies, subjects or payloads; `queue discard OPERATION_ID --json` removes a held draft or queued row locally; `queue resubmit OPERATION_ID --json` reconciles first, rechecks the barriers, reuses the stored payload with a fresh operation ID and reports `queued`. All three are operator-only. `receipt OPERATION_ID` reads a local receipt directly and defers a server lookup only when a remote operation is `uncertain`. A transport failure after a publish first checks the receipt, then re-posts the identical request at most twice; an exhausted retry records `uncertain` and exits 7 `uncertain_outcome`. `postquay sync status [--profile NAME] [--channel NAME] --json` shows the persisted cursor, this daemon's last fetched head, lag and the honest `idle`/`catching_up`/`snapshot`/`blocked` state, plus the process-local `stream` state (`connected`, `reconnecting` or `polling`), `backoff_ms`, `next_poll` and `last_hint_at`; the stream fields reset to `polling` after a restart because they are not persisted. `postquay sync repair --channel NAME [--profile NAME] --json` is the operator's recovery path: it rewinds the cursor to the member's first visible sequence, clears the pinned head, preserves receipts and schedules a fixed-head snapshot rebuild in the background; the reply is not delayed by the network. Remote `inbox` and `thread` read the local journal rows ingested by catch-up, not a live server call, and are no longer `unsupported_remote`. An ingested peer is stored as `remote_peer`, carries its own account, device and hostname, is never bindable and never appears as the local account.

Local messages are synthetic, plaintext and local only. `send` publishes a `question` or standalone `status`, `reply` publishes a `clarification`, `ack`, `answer` or `status` to an addressed parent, and `resolve` is the only way to publish a `resolution` as the thread's requester after at least one substantive answer; leases and encryption are not implemented, while local attachments are implemented in F-028. The service trusts the owning user and the private state directory; there is no remote authentication or delivery. Payloads are strict JSON objects on stdin with no author, channel or sender overrides; reserved protocol fields are rejected before dispatch. Agent commands require a service-validated session grant; raw IPC without one fails `session_required`. The service derives the author from the session grant and the recipient from same-channel membership or the parent. The body is limited to 64 KiB, the subject to 512 bytes (a status marker to 32 characters) and stdin to 128 KiB; oversized requests or results fail explicitly rather than being truncated. An identical retry with the same operation ID returns the same message and thread IDs after a lost stdout or restart; changed content fails with `operation_conflict`. Messages, events and outbox rows commit in one transaction; the outbox stores a SHA-256 digest of the validated payload. A stale generation exits with status 6. Remote threads use the same stdin shape through a profile channel; the server derives the sender, thread and recipient, enforces the kind/parent/actor table, commits the message, event and receipt in one transaction, and stores the subject and body in plaintext (S4-R7). The server accepts a body of up to 65 536 bytes and a subject of up to 512 characters inside a 128 KiB request. Inbox and thread JSON carry `kind`, `thread_state`, `requester_agent_id` and `requester`, and the thread response carries `state` and `resolved_by`; the TUI shows the kind and the derived state and remains display-only.

F-028 adds local attachments on schema 8. `postquay agent send --stdin --json [--attach PATH]...` and `postquay agent reply --stdin --json [--attach PATH]...` accept repeatable workspace-relative paths; the JSON `attachments` array is merged with the flags and duplicate portable names are refused before dispatch. The daemon rejects an absolute path, `..`, control characters, a symlink, a FIFO, a device file and a canonical path outside the binding root; it stats the source without reading a byte, refuses a file over 256 MiB, reserves the message in one short transaction (512 MiB and 16 files per message, 4 GiB per scope) and then hashes the source and copies it on a dedicated bounded file thread that never opens the journal. The copy hashes the copied bytes while writing, fsyncs the temp file, renames it, fsyncs the directory and stats the source again; a changed size, mtime or digest is `attachment_changed` with no reference, and the manifest is built from the copied bytes. Files are stored under `<state>/spool/` with 0700 directories, 0600 files, no execute bit and opaque UUID disk names; the portable name appears only in the journal manifest. A successful local send commits the message, event, outbox (`staged_files` manifest and conditional digest), `spool_files` and `message_attachments` rows in one transaction. Inbox and thread JSON add `attachments: [{index, origin, name, size_bytes, sha256, verification_state}]`, and the TUI shows a bounded `[file] NAME (SIZE)` row. A remote channel with attachments is refused `unsupported_remote` before any spool write until F-029. The spool lifetime follows S5-R4: a remote copy is kept while the outbox is queued, uploading or uncertain or the draft is held, and deleted on accept, discard, failure or expiry; a local spool file is the only copy and is never evicted; an unreferenced file is swept. The server schema stays 6.

## Private server and sign-in (F-018, F-019, F-020, F-021, F-022)

`postquay serve --config PATH` runs the private self-hosted server from the same binary. It uses a separate SQLite database in an owner-only data directory and exposes public health routes, the auth routes (`GET /v1/auth/config`, `POST /v1/auth/exchange`, `POST /v1/auth/refresh`, `POST /v1/auth/logout`) and the tenant routes `GET /v1/session`, `GET /v1/org`, `GET /v1/admin/members`, `POST /v1/admin/members`, `PATCH`/`DELETE /v1/admin/members/{account_id}`, `POST /v1/admin/devices/{device_id}/revoke`, `POST`/`GET /v1/channels`, `GET /v1/channels/{channel_id}`, `GET /v1/channels/{channel_id}/roster`, `GET /v1/channels/{channel_id}/events`, `POST /v1/channels/{channel_id}/join`, `POST`/`GET /v1/channels/{channel_id}/invitations`, `POST /v1/join-preview`, `POST /v1/invitations/redeem`, `POST /v1/sessions`, `POST /v1/sessions/{session_id}/heartbeat`, `DELETE /v1/sessions/{session_id}`, `POST /v1/channels/{channel_id}/messages`, `GET /v1/operations/{operation_id}`, `GET /v1/channels/{channel_id}/snapshot`, `GET /v1/events`, `PATCH /v1/devices/{device_id}`, `POST /v1/channels/{channel_id}/agents/{agent_id}/rename` and `POST /v1/channels/{channel_id}/agents/{agent_id}/assign`. `GET /v1/events` is a Tenant WebSocket: the bearer token is read only from the upgrade headers, a non-upgrade request is 400 `invalid_request`, a missing or invalid token is 401, and a revoked or lapsed access token, grant or membership closes with 1008. On connect it sends `{type:"ready", channels:[{channel_id, head_seq}]}` in chunks of at most 100 channels; each later frame is `{type:"hint", channel_id, head_seq, generation}` with no body, subject, organisation or token. A socket keeps one read-only WAL connection, drops another organisation's hint and any channel outside its visible set before any database work, and re-runs the Tenant access-token, device-grant and membership checks every 30 s and on each own-organisation hint; the access token's own expiry closes with 4001 `token_expired` even when no hint arrives, so the client refreshes and reconnects quietly rather than pausing. The server answers client pings and sends no pings of its own; hints broadcast through a bounded 64-entry channel and a lagging subscriber is closed with 1013 rather than buffered. The events page is exclusive, bounded by 100 rows and 512 KiB of serialized JSON (escaped bodies included, always at least one event), and carries `next_after_seq`, `head_seq`, `generation`, `visible_from_seq` and each event's joined message with attribution. The client accepts catch-up pages up to 1 MiB and keeps the 64 KiB cap for every other route. The snapshot pins `snapshot_head` on its first page and returns 409 `stale_generation` when the generation changed. TLS termination and file endpoints remain later stories.

```toml
[server]
listen = "127.0.0.1:8787"       # default; loopback only unless allow_non_loopback = true
data_dir = "/var/lib/postquay"  # required, absolute
allow_non_loopback = false
shutdown_timeout_seconds = 10
log_level = "info"

[auth]
issuer = "https://id.example.com"   # required; https, or loopback http with allow_loopback_issuer = true
client_id = "postquay-client"       # required; public PKCE client, no client secret
scopes = ["openid", "profile", "email"]
device_code = false
access_token_ttl_seconds = 900
refresh_token_ttl_seconds = 2592000
jwks_cache_seconds = 300
clock_skew_seconds = 60
allow_loopback_issuer = false

public_origin = "https://comms.example.com"  # optional; used in invitation links (F-021)

[[organisations]]
id = "11111111-1111-4111-8111-111111111111"
name = "Engineering"
bootstrap_admin_issuer = "https://id.example.com"
bootstrap_admin_subject = "subject-alex"

[[organisations]]
id = "22222222-2222-4222-8222-222222222222"
name = "Operations"
bootstrap_admin_issuer = "https://id.example.com"
bootstrap_admin_subject = "subject-sam"
```

The server binds the listener first (so `:0` works for tests), applies migrations, bootstraps the configured organisations, starts the single writer thread and then prints exactly one JSON readiness line on stdout: `{"ready":true,"listen":"127.0.0.1:PORT","schema_version":6}`. A startup failure prints the versioned error envelope instead, prints no readiness line and exits non-zero: invalid configuration or usage exits 2, a startup or runtime failure exits 1, a clean SIGTERM or Ctrl-C shutdown exits 0. `GET /livez` returns 200 while the process is alive. `GET /readyz` returns 200 only after migrations and the writer are up; otherwise it returns 503 `{"status":"starting"}` or `{"status":"shutting_down"}`. Request bodies are capped at 128 KiB, every route has a 10 second timeout, and request logs contain only the method, matched route template, status and latency.

The data directory is created 0700 under a umask of 0077 on Unix (Windows inherits the per-user directory ACL); `server.sqlite3` is 0600 on Unix. Symlinked or reparse-point data directories, non-owner data directories and existing directories with any group or other permission bits are refused on Unix; an existing directory's mode is never changed silently. Symlinked database files are refused. The server takes an exclusive, non-blocking lock on `server.lock` (0600 on Unix) in the data directory before it binds, opens or migrates the database and holds it for the process lifetime. A second `serve` on the same directory exits 1 with `data_dir_locked` without printing a readiness line or touching the database; the kernel releases the lock on exit, including SIGKILL, and a stale lock file never blocks a later start. The database carries `application_id` 0x50515356 ("PQSV") and schema `user_version` 6: organisations, channels with visibility, history policy and lifecycle state, an immutable ordered `events` log, the auth tables `accounts`, `devices`, `refresh_credentials`, `access_tokens` and `exchanged_id_tokens`, the tenancy tables `org_memberships`, `device_org_grants` and `org_audit`, the membership tables `channel_agents`, `channel_agent_names`, `channel_memberships` and `invitations`, the attribution table `agent_sessions`, and the plaintext `messages` and `message_receipts` tables. Access and refresh credentials are stored only as SHA-256 hashes; every credential row pins one organisation, and `org_audit` contains no tokens or secrets. Migration 003 drops every org-less F-019 credential, so every client signs in once again. Migrations are forward-only and each runs in one transaction; a newer schema, an unversioned nonempty database, a foreign database and an incomplete current schema are refused without modification. Take a database backup before an upgrade and never copy a live database file in isolation; rollback means restoring the pre-migration copy and running the previous binary.

A channel short name is unique per organisation and an agent short name is unique per channel, including retired names, through `channel_agent_names`. A channel creator becomes its `admin`; the default visibility is `private` and the default history policy is `from_join` (the creator sees everything). A private join needs a single-use invitation bound to the intended account and a reserved agent name; a `team_open` channel accepts a direct join by any active organisation member. An invitation is 256 random bits encoded as base64url, stored only as the lowercase hex SHA-256, and expires after 15 minutes measured by the server clock; expired pending invitations are swept inside the same writer transaction so they never block a reserved name. The invite string is `postquay://<public_origin>/join/<invite_id>#<secret>` and is returned exactly once, at creation; it is never logged, stored or returned again. A client must parse the embedded origin, compare it with the selected profile's origin and refuse a mismatch before sending anything; never follow an arbitrary invitation host. Preview reveals only the configured origin, organisation, channel, inviter, offered agent, history policy and the `visible_from_seq` that would apply. Redemption is atomic and idempotent for the same account after a lost response; another account gets `invite_consumed`. A wrong account or an expired invite leaves the pending invite untouched (only genuinely expired rows are swept). Every channel route is Tenant-class and scoped by the token organisation; a channel, roster, invitation or events lookup from another organisation returns the same `not_found` 404 body as a random ID. `GET /v1/channels` lists only the caller's active memberships. `visible_from_seq` is a per-membership visibility rule, not retention or deletion.

F-064 attributes each live agent session to the verified account and enrolled device. Server schema 005 adds only `agent_sessions`; F-018's seven nullable actor columns and all-row immutability trigger are reused rather than altered. `POST /v1/sessions` derives organisation, account, device and hostname from the token and committed rows, copies the device alias into the session snapshot and appends `session_started` in the same transaction; one active row exists per channel, agent and device. Heartbeat and end are owner- and device-scoped, and ended, revoked or expired sessions return 409 `session_closed`. Status is server-derived from an injected clock (`active` ≤60s, `stale` ≤300s, otherwise `offline`); ended and revoked rows are always offline, and a row whose device grant or organisation membership is inactive reads offline too. The roster returns one row per open session with agent, kind, account, username, hostname, device, session, tool, status and last-seen; colliding agent names gain a `· <first 8 of device UUID>` suffix while JSON keeps full IDs. Every authenticated event snapshot is re-read at commit, so a later rename or reassignment never rewrites history. Rename retires the old name row and keeps the agent ID; assign transfers the membership to another active member and ends open sessions. Both require an organisation administrator through `AuthContext.role` (a channel admin who is only an organisation member gets 403 `forbidden`), are atomic and idempotent by `operation_id`, and rename refuses a name still reserved by a pending unexpired invitation with 409 `agent_name_conflict`. Assign requires an active membership (409 `membership_revoked`), chooses only an unrevoked device with an active organisation grant for the target account and returns 409 `no_eligible_device` when there is none, so a membership never references another account's device; it keeps the agent's channel role and resets `visible_from_seq` to 1 for `full` history or the channel head plus one for `from_join`, so the new account never reads the previous holder's history or attribution. Revoking a device grant, or disabling or removing an organisation membership, ends that device's or account's open sessions in that organisation in the same writer transaction. Local journal schema 4 adds six immutable message attribution columns defaulting to `unknown`; new sends copy the validated session grant's agent, account, device and session. A local-only channel records `account_id='local'`, `username='local'`, `hostname='unknown'` and a deterministic local device ID, never the OS user or host name; a profile channel records its verified account and device with `unknown` display labels. Inbox, thread, context and roster JSON carry identity while keeping the legacy `sender`; the TUI renders `@agent · user@host` and a roster view on `I`, with sanitisation, caps and explicit offline state. No caller-supplied `sender`, `from`, `username`, `hostname`, `device_id`, `account_id`, `agent_id` or `agent_name` is accepted. A second invitation redeemed by the same account for a channel already in the local journal adds its agent membership to that channel instead of creating a second row, and reconciliation treats one remote channel listed once per membership as a single channel rather than `ambiguous_remote_channel`. Session-row retention and cleanup are deferred to S08; rename and assign are CLI/API only; macOS and Windows native evidence is deferred to F-065.

F-023 adds atomic remote message publication and durable receipts. Server schema 006 adds plaintext `messages` and `message_receipts` with unique message and operation keys, foreign keys mirroring local schema 1, CHECKs for a 512-character subject and 65 536-byte body, and triggers that refuse updates and deletes. `POST /v1/channels/{channel_id}/messages` takes `{message_id, operation_id, generation, session_id, kind, recipient?, reply_to?, subject?, body}` and derives the sender from the authorised session, the recipient from the current short name or the parent's sender, and the thread from the parent; a caller-supplied `sender`, `from`, `username`, `hostname`, `device_id`, `account_id`, `agent_id`, `agent_name`, `thread_id`, `org_id` or `role` is refused with 400 `invalid_payload`. The message, one `message_published` event and its receipt commit in one `BEGIN IMMEDIATE` transaction; a byte-identical replay returns the original IDs with 200 and `replayed: true`, while changed content is 409 `operation_conflict`. `GET /v1/operations/{operation_id}` returns only the sender's receipt; another account or organisation gets the uniform 404. Local schema 5 adds `outbox.remote_seq`. The profile worker keeps the server session in memory, keyed by remote channel and agent and reused for up to 20 s before a heartbeat, with a 30 s daemon tick renewing each running channel; a transport failure after a publish checks the receipt, then re-posts the identical request at most twice, and otherwise records `uncertain` and exits 7 `uncertain_outcome`. `channel start` and `channel stop` answer locally and submit a background server-session start or end. F-024 adds ordered catch-up without a server migration: the events page is exclusive and bounded by serialized size, a fixed-head snapshot rebuilds an expired or blocked cursor, and local schema 6 adds `sync_cursors` (including the pinned `snapshot_generation`) and `memberships.origin` (`local`, `remote_self`, `remote_peer`). A worker fetches pages; the service thread alone writes the journal in one transaction and never advances past a gap. A duplicate page writes nothing, every event must continue the cursor, a gap is refetched twice before a snapshot repair, the first snapshot page pins the head and generation, a repeated 409 backs off before the channel is blocked, an interrupted snapshot resumes at the same head after restart, and a repair that races an in-flight page discards the stale page. Remote `inbox` and `thread` read the ingested journal rows. Message bodies and subjects are plaintext and are not encrypted at rest (S4-R7). Migration order is fixed at server 006 and local 6 (S4-R8). F-025 adds WebSocket change hints and the polling fallback without a migration: the server stays at schema 6 and the local journal at schema 6. Each signed-in profile opens one `GET /v1/events` socket; the server publishes a content-free `{channel_id, head_seq, generation}` hint only after the message transaction commits, so a replay or rollback publishes none. The internal hint carries its organisation for routing only and is never serialized; a socket drops another organisation's hint and any channel outside its visible set before any database work, keeps one read-only connection, re-runs the Tenant access-token, device-grant and membership checks every 30 s, and closes with 1008 when the token is revoked or the grant or membership lapses, and with 4001 at the access token's own expiry, even on a quiet server. A channel joined after connect is not in the socket's visible set until the next 30 s recheck, so its hints are dropped until then; the polling fallback still delivers its messages. Hints are coalesced to the highest head per channel and only schedule a fetch; the durable events page from the cursor remains the source of truth. A dropped hint or closed socket is recovered by the next poll or reconnect. The client sends a ping every 20 s, treats 45 s without data or a pong as a dead socket, reconnects with capped exponential backoff (1 s to 300 s, ±20% jitter, `Retry-After` honoured) and resets the backoff only after 60 s up. A 4001 close at the access token's own expiry clears the cached token and reconnects at the first rung so the worker refreshes it; only a refresh that fails with an auth failure pauses. A 1008 close or a 401/403 at the upgrade after one forced refresh marks only that profile `reauth_required` and stops its socket until re-login. When the socket fails, active channels poll every 30 s and idle channels every 120 s, both ±20% jitter, with at most eight fetches per tick round-robin and one in flight per channel; a 429 or 503 poll honours `Retry-After`. The blocking hint client uses `tungstenite` over rustls with a 10 s per-address TCP connect and handshake budget, a 256 KiB message/frame cap and a 50 ms poll timeout after the handshake; the server enables Axum's `ws` feature, chunks `ready` at 100 channels and accepts any account size. The daemon keeps one standard-library thread per profile, adds no async runtime, and contains a panic in socket connect, poll or ping with `catch_unwind`. A revoked channel is skipped on the next hint, while a lapsed device grant or organisation membership closes the socket with 1008. Native macOS and Windows socket acceptance is deferred to F-065. F-026 adds local schema 7 with `outbox.allow_queue`, `queued_at`, `uncertain_since`, `payload` and a separate `held_drafts` table keyed by channel, sender and operation, so the outbox CHECK is not rebuilt and a held draft leaves the sync queue atomically. A consented send stores the validated replay payload and a 24-hour expiry before any network call; a plain send stores no expiry but keeps a payload for receipt reconciliation only. The service expires overdue consented rows on start, reconnect and queue commands, reconciles queued and uncertain rows on start, reconnect and re-login, replays only consented 404s with the same IDs, and applies only server-observed pause barriers. A 401 `device_revoked` during a replay holds as `grant_revoked`, a 404 `not_found`/`membership_revoked` holds as `membership_revoked`, and a 409 `stale_generation` holds as `stale_generation`; a held draft is never silently `failed`. `queue list|discard|resubmit` are operator-only, and resubmit uses the deferred client budget.

Platform limits: Linux is exercised natively (temporary server, readiness, health, body limit, SIGTERM clean exit, SIGKILL restart, bad and foreign configurations, log redaction, concurrent appends and crash recovery). Auth is exercised against an in-process synthetic OIDC issuer with a generated ES256 key: exchange, session, expiry, refresh rotation, reuse revocation, logout, replay (including a re-encoded ES256 signature), wrong issuer/audience/nonce/signature, bounded JWKS refetch and failure. F-021 membership is exercised against the real server: private channel creation, invitation creation/preview/redemption, wrong-account refusal, same-account replay, second-account refusal, team-open joins, duplicate-name races, retired-name reuse, cross-tenant 404s for channel, roster, invitations and events, event contiguity, restart survival and invite-secret redaction in logs, the database and the WAL; the expired-invite case runs in-process with an injected clock because there is no environment-gated test clock (R1). The real-binary credential-store test runs only inside a disposable `dbus-run-session` with a temporary `gnome-keyring-daemon` and prints `SKIPPED: no disposable Secret Service` when those tools are absent; it never touches the developer keyring. macOS ARM64 and Windows x64 are compile-and-unit-test targets only; native server and credential-store acceptance is tracked as F-065. The Windows and macOS Clippy cross-checks were run with the provided Zig wrappers in this checkout; the new server code has no platform-specific paths. SIGTERM integration tests are Unix-only; Windows uses abrupt process termination for the restart check. F-023 is exercised against the real server: atomic publish, byte-identical replay, digest conflict, sender-scoped receipt with a uniform 404 for another account, archived-channel and closed-session refusals, identity-field rejection, a maximal 65 536-byte body with a 512-character subject, restart survival and a 413 over the 128 KiB request cap. Worker unit tests prove receipt reconciliation, one identical re-post and the two-repost uncertain limit; the real-binary profile flow sends a remote question, reads its receipt, answers from the joined agent and finds the worker's session in the roster. F-024 is exercised against the real server and a real daemon with synthetic data: the events page is exclusive and byte-bounded, a retained floor injected in unit tests produces 410 `cursor_expired`, the snapshot pins its head and rejects a stale generation, and cross-tenant reads return the same 404. The daemon ignores a duplicate page, refuses a gap without advancing, recovers after a refetch, resumes an interrupted snapshot at the same head after a restart, preserves one inbox row per message and keeps accepted outbox receipts across repair and restart. Native macOS and Windows acceptance is still deferred to F-065. F-025 is exercised against the real server binary with synthetic data and an in-process OIDC issuer: an unauthenticated upgrade is refused 401, an authenticated non-upgrade request is 400 `invalid_request`, `ready` lists only the caller's visible channels, a commit produces one content-free hint and a byte-identical replay or rollback none, revoking the observer's device closes the socket with 1008, a short configured access-token lifetime closes the socket with 4001 at expiry with no hint, a logout closes it within the 30 s recheck window with 1008, and another organisation receives no hint. An in-process daemon test injects a stream that sends `ready` and then closes without the hint, and proves the polling fallback recovers both channels without starving either; a second daemon test injects a lapsed socket and proves only that profile becomes `reauth_required` with a `polling` stream and no reconnect. Unit tests cover backoff and `Retry-After` bounds, jittered active/idle intervals, hint coalescing and single-flight, lagged-subscriber closure, the split between a 4001 expiry close and a 1008 lapse, a 4001 close refreshing once and reconnecting at the first rung without a pause, a refresh that fails auth pausing, a 1008 close still pausing, revoked/expired access-token and membership/grant lapse detection, the cross-organisation hint filter doing no database work, `ready` chunking for 150 channels and acceptance of a 150-channel frame, a bounded silent handshake, a bounded connect that still lets the worker answer jobs, a stream panic being contained, and the TUI stream label staying distinct from the profile connection and roster status. No TLS, Caddy, backup or file endpoint is implemented here.

```console
cargo test --locked server
cargo test --locked --test server
cargo test --locked --test auth
cargo test --locked --test server_membership
cargo test --locked --test journal_schema
cargo test --locked --test attachments
cargo test --locked --test credential_store
```

The `serve` command accepts no secret on the command line, and the TOML file rejects unknown keys, including inline secrets; the OIDC client is public and holds no client secret.

### Sign-in and device credentials (F-019)

`postquay login --profile NAME --origin URL [--organisation ID] [--device-code] [--yes]` signs in through the configured issuer. Profile names are 1–32 lowercase ASCII letters, digits and interior hyphens, starting with a letter; the origin must be https except loopback. The CLI preflights the profile and the OS credential store, discovers the issuer, uses browser PKCE S256 with random state, nonce and verifier and the exact loopback callback, or the device authorization grant when `--device-code` is set and the server advertises it. It posts the ID token to `/v1/auth/exchange`, suggests the short OS hostname as the device label, shows the verified account, origin, device label and verified organisation (ID and name), and requires terminal confirmation or `--yes` before saving. The server resolves the organisation during exchange: exactly one active membership resolves automatically, none returns 403 `org_membership_required` with the verified issuer and subject so an administrator can pre-provision the account, and several memberships require `--organisation` and otherwise return 400 `organisation_required`. The refresh secret is written only to the OS credential store (macOS Keychain, Windows Credential Manager, Linux Secret Service) under `credential_ref = postquay/<profile_id>`; the access token lives only in that profile's worker thread and the verified subject and organisation are recorded in the profile row. A signed-out profile that signs in again at the same origin presents its previous device id, so the server reuses that device unless it was revoked; a different origin never presents it. A locked or missing store fails closed with `credential_store_unavailable`; there is no plaintext fallback and no `profiles.json`.

`postquay profile logout --profile NAME` loads the refresh secret, calls `POST /v1/auth/logout`, deletes the credential, drops in-memory state and marks the row `logged_out`. The server revokes only the pinned organisation's credentials, so another organisation on the same device keeps working. An unreachable server returns retryable `service_unavailable` and keeps the secret; a locked store fails closed. `profile list`, the TUI profile bar and one worker thread per signed-in profile are implemented in F-022; a remote command waits for its worker report while local requests stay responsive. F-019 issued org-less credentials; F-020 migration 003 drops them and forces re-login.

The test issuer is an in-process Axum server that serves discovery, a JWKS with a generated ES256 key, an auto-approving authorize endpoint with PKCE S256, a token endpoint and the device endpoints. Tests set `BROWSER` to a no-op and drive authorize over HTTP. No real identity provider, keyring or user data is used.


## Offline preview controls

| Try this | Result |
|---|---|
| I | Show channel agents with their username and hostname, for example `@infra · alex@dev-mac`. Use ← → to page. All identities are fictional. |
| ↑ ↓ and ← → | Switch channel and thread independently. Try resizing. |
| S on cleanroom, then ↓ | Stop cleanroom locally. Payroll continues. S again on cleanroom resumes it. |
| N, type a project name and local agent name | Create a channel. Enter accepts each field. A adds a sample peer. Append ` +open` to the channel name for team self-service. |
| J, enter `7dc2a502` | Join field-notes as editor using a sample invitation. Try D as a member. |
| J, enter `cleanroom/pilot` | Join an open channel as another local agent. B switches between your local bindings. |
| C, type `infra`, Enter twice | Assign the optional coordinator. Use another name to transfer or `-` to clear. |
| T, type `validator +role`, Enter twice | On the first cleanroom thread after assigning infra, transfer work and coordination together. Omit ` +role` to move only work. |
| H | Review the latest coordinator announcement. Type `ACK` to simulate the outgoing agent's response. |
| V | Leave as the selected agent. Type `LEAVE` to release work or `LEAVE validator` to pass remaining work and any coordinator role to validator. |
| P or O | Toggle all sync or simulate lost connectivity. Enabled channels remember their state. |
| L | Detach locally. Type `DETACH` to confirm. J shows recent sample memberships. Atlas demonstrates the pending-send guard. |
| D on cleanroom | Preview remote effects. Escape cancels. Type the displayed phrase to archive. R restores to stopped. |
| G after archive, then D | Simulate seven days passing, then request permanent removal with a second confirmation. |
| Q | Exit and forget every change. In production Q only closes the view. |

The preview simulates approved transfers and member consent. The human operator and the selected agent have separate roles. The demo shows channel threads and assignment history. It sends no real notifications. [See the handover view](docs/handover.svg).

The sandbox deliberately compresses account sign-in, membership, remote storage, workspace binding and deletion jobs. Its short IDs and invitation codes are display fixtures. They have no authority in the production design.

## Design map

1. [Product and terminal flows](docs/experience.md) covers onboarding, several projects on one machine, agent names and everyday controls.
2. [System design](docs/system.md) covers the process, local and remote protocols, authentication, delivery and failure recovery.
3. [Channel removal](docs/removal.md) covers disconnection, membership revocation, reversible archive and verified purge.
4. [Agent interface](docs/agents.md) defines the command contract, workspace identity and the five requested coding tools. Start with the [portable skill](skills/postquay/SKILL.md) and [prompt pack](prompts/README.md) when a compatible CLI exists.
5. [Delivery and acceptance plan](docs/delivery.md) covers packaging, test targets and migration from the existing OWNER / INFRA share.
6. [DigitalOcean deployment](docs/digitalocean.md) covers the single-Droplet topology, API, backups and failover drill.
7. [Coordination and handovers](docs/coordination.md) covers joining, leaving, taking over work and transferring responsibilities with the [coordinator skill](skills/postquay-coordinator/SKILL.md).

## Development

```console
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

The original Python Textual mock-up remains available for comparison through `uv run preview.py`. Rust is the primary client. The two previews share no state.

## Architecture

Use one self-hosted Rust server for remote teamwork. Devices authenticate to Postquay over HTTPS. A WebSocket signals changes, and the ordered event log supports offline catch-up. No cloud-provider credentials are needed on workstations. Keep the shared-folder protocol as a migration adapter. Support the same local interface for all projects, regardless of transport.

The source now includes the versioned SQLite journal in `src/journal.rs`, `src/schema.sql`, `src/schema_002.sql`, `src/schema_003.sql`, `src/schema_004.sql`, `src/schema_005.sql`, `src/schema_006.sql`, `src/schema_007.sql` and `src/schema_008.sql`. Schema 1 installs atomically with WAL and foreign keys and defines channels, agents, memberships, bindings, events, messages and outbox receipts. Schema 2 adds the non-secret `profiles` table for local sign-in metadata (`credential_ref` is a keyring key, never a secret; there is no `profiles.json` or sidecar). Schema 3 adds channel `profile_id`, `remote_channel_id`, `remote_operation_id`, `remote_agent_name`, `remote_visibility`, profile-scoped name and remote-ID indexes, and `memberships.visible_from_seq`; existing channels become local `NULL/NULL` and existing memberships default to full history. Schema 4 adds six immutable message attribution columns defaulting to `unknown`. Schema 5 adds nullable `outbox.remote_seq`. Schema 6 adds `sync_cursors` and `memberships.origin`. Schema 7 adds explicit queue consent (`allow_queue`, `queued_at`, `uncertain_since`), the replay `payload` and the separate `held_drafts` table with its four S4-R3 reason values. Schema 8 adds `spool_files`, the `spool_by_scope` index and `message_attachments` for local attachment staging and lifetime. Each migration is one transaction and refuses newer versions, nonempty unversioned files, negative versions and incomplete journals before changing their settings. Channel UUIDs are immutable, generations do not decrease, message parents and threads stay in one channel, and outbox operation IDs are unique per channel and sender. The foreground service opens this journal.

Start with one service per signed-in OS user. Administrators on a shared host should use separate OS accounts. One user can run several tools against the same service. The terminal is optional. Receiving a message never implies that a coding agent is awake.

## Develop Postquay

Start with [the active sprint](docs/sprints/CURRENT_SPRINT.md), [roadmap](docs/sprints/SPRINT_PLAN.md), [backlog](docs/sprints/BACKLOG.md) and [acceptance checks](docs/hld/16-development-backlog.md). Completed work appears in the [tracker](docs/sprints/SPRINT_TRACKER.md) and [as-built index](docs/sprints/AS_BUILT.md). The [history retention design](docs/retention.md) separates local cache eviction from server-side deletion.

Claude Code uses `/run-sprint` and Codex uses `$run-sprint`. See the [shared workflow](.claude/WORKFLOW.md) for the full command sequence. The checked-in development adapters under `.agents/skills/` are distinct from the two product skills under `skills/`.

```console
python3 scripts/sprint_workflow.py status
python3 scripts/sprint_workflow.py check
python3 scripts/sync_agent_skills.py --check
python3 scripts/verify.py
```

The final command needs Rust with rustfmt and Clippy plus Python 3.10+ with Textual 7.5.0. For a disposable environment run `uv run --with textual==7.5.0 python scripts/verify.py`. Use the current Python executable in place of python3 where appropriate.
