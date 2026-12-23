# Build, test and cut over

## Delivery sequence

The [sprint plan](sprints/SPRINT_PLAN.md) governs run order. Each acceptance test has an F-ID in the [development backlog](hld/16-development-backlog.md).

| Sprint | Deliverable | Demonstration |
|---|---|---|
| S00 | Design, sandbox, workflow and skills | Exercise synthetic channels and handover controls |
| S01–S02 | Local service, native clients and persistent bindings | Restart two bound projects and verify separation |
| S03–S05 | Authenticated server, event log and attachments | Resume a 150 MiB transfer in an isolated DigitalOcean pilot |
| S06 | Coordination and handover | Move a task and optional role without changing authorship |
| S07–S08 | Channel lifecycle and [history trimming](retention.md) | Verify old clients and restored backups honour removals |
| S09 | Coding-host workflows and wake verification | Exercise all five supported hosts |
| S10 | Legacy share and migration rehearsal | Demonstrate parity, freeze and rollback |
| S11 | Packaging and release readiness | Verify URL installation, self-update, recovery and operating instructions |

### Installation and updates

F-057 produces the signed packages. F-061 provides a stable installer URL and F-062 adds client self-update and rollback. The [installation requirements](installation.md) define the commands, compatibility checks and release tests. F-060 requires evidence for both delivery paths.

### Platforms

Build native binaries for macOS Intel and Apple Silicon, Linux x86-64 and arm64, and Windows x64 and arm64. Ship a signed and notarised macOS package, Linux archives and packages, and a signed Windows executable with a per-user installer. Offer a portable foreground mode. Sign release manifests and verify artefacts before updates. Retain rollback binaries and create a consistent local database snapshot before a schema change. An uninstall keeps data unless an operator separately chooses to erase it.

Target Linux desktop and headless SSH, macOS Terminal and iTerm, Windows Terminal with PowerShell and cmd. Cover spaces, non-ASCII names, reserved Windows filenames, case-folding, long paths, file locks, UNC roots, newlines, large transfers, suspend and logoff. Hash original bytes. Keep configuration and user data out of the executable directory. No dependency on Bash, POSIX-only file watchers, Docker or an interactive shell for production. Use event watchers only as hints and retain periodic reconciliation.

F-028 adds portable attachment names and a local spool. Names are compared after NFC normalization and Unicode lowercase folding (NFC from the pinned `unicode-normalization` 0.1 tables, Unicode 16.0.0; the fold from the Rust toolchain that built the binary, so both hosts must run the same build), so an NFD macOS name and an NFC Linux name of the same file collide instead of becoming two entries; the Windows reserved-name list applies with or without an extension, and trailing dots or spaces, separators and control characters are refused. Every platform uses `symlink_metadata` to refuse a symlink, reparse point, FIFO or device file, and a canonical path outside the binding root. Linux exercises the full real-daemon attachment acceptance, including a 256 MiB copy that does not block other IPC; macOS and Windows run the portable unit tests and strict cross-Clippy, while their native attachment, session and spool acceptance is deferred to F-065.

F-031's deployment package targets a Linux LTS Droplet. The server and the diagnostic compile and unit-test on Linux, macOS and Windows, and strict cross-Clippy covers Windows x86-64 and macOS aarch64; the templates, systemd unit and firewall are Linux-specific, so the template tests run on Linux and the other platforms perform the schema-level checks only. Native macOS and Windows server evidence is deferred to F-065. The live Droplet pilot (TLS, private listeners, restart, WebSocket reconnect and restore onto a replacement host) is operator-run on a separately authorised host and is an external gap in the sprint review, not a defect (S5-O1).

The supplied [workflow](../.github/workflows/preview.yml) checks Rust formatting, Clippy, native build and tests, and exercises the Python reference on hosted Linux, macOS and Windows runners once this directory is placed in a repository with Actions enabled. It does not test the future background daemon or self-hosted server. Test the real signed builds on each target architecture before release.

### Acceptance drills

1. Open three terminal views and five clients while starting the service twice. Expect one user lock, one scheduler and no duplicate network polls. Kill the service during a database commit and during an upload. Reopen and reconcile without duplicate publication.
2. Register 25 channels in two profiles. Stop one during an upload, expire one profile's login and saturate another channel with a 150 MiB bundle. Healthy channels continue. Target local control feedback within 250 ms and delivery within two poll intervals on a healthy network. Treat these as targets to measure.
3. Use two bindings in a single checkout, then a symlink, nested worktree and renamed repository. Expect an explicit choice on ambiguity. Switch the TUI while an agent prepares a reply. Its sender, parent and destination must remain pinned.
4. Disable connectivity after server commit but before receipt. Retry the same operation from a restarted client. Expect the same message ID. Submit changed bytes under the same key and expect rejection. Verify a corrupt attachment cannot become accepted evidence.
5. Let two machines race to handle one question and simulate a lease expiry. Only the current holder may submit a reply. Check what happened in the external system before repeating any interrupted work.
6. Remove a member while offline, archive during staging, race restore against purge, simulate a retained backup and retry cleanup. Recreate the channel name. Verify no resurrection, no silent loss of queued messages and no deletion success while live objects remain.
7. Test dry-run triage, explicit send, missing binary, prompt injection in a received file, accidental cross-project instructions, stale context and host shutdown in each agent. Confirm an unattended notification cannot authorise a reply, code execution, new binding or administrative action.
8. Verify no credentials, authorisation headers, bodies or local file paths appear in diagnostics. Audit channel isolation, consent, account recovery and service operator access before real project use.
9. Run the [handover drills](coordination.md) with two devices, two simultaneous proposals, an offline predecessor and independent assignments on another channel. Verify scoped agent departure without losing history or transferring administrator rights.
10. On a separately authorised Linux pilot host, run `deploy/pilot-check.sh` and record TLS chain and expiry, private listeners (443 public, 8787 loopback-only), a forced restart, a Caddy restart, a real WebSocket reconnect and catch-up, and a restore onto a replacement host. Exercise the full-disk guard on a disposable host (85% used refuses bulk uploads with `insufficient_storage`; 70% logs an alert). Automated tests never provision, contact a paid host, a real domain, a certificate authority or an identity provider, or run the pilot script; the live pilot remains an external gap until the operator records it (S5-O1).
11. Run the backup and restore drill. Locally and automatically, a synthetic pilot with a published attachment, a revoked device, a disabled membership and an interrupted upload is backed up with `postquay backup create`, restored into a fresh temporary data directory with `postquay backup restore`, and started with `serve`; the drill checks the readiness schema and build, the message and attachment bytes and digests, the refused revoked device and disabled membership, ended sessions, expired uploads with no stage files, the revocation records and the measured `recovery_ms`, and refuses a corrupt set, a missing manifest, a non-empty target and an encrypted set without `--decrypt-with`. On a separately authorised replacement Droplet the operator runs the same commands from `deploy/README.md` and `deploy/pilot-check.sh --restore-host`, and records the recovery time, the data gap and the restored schema and build. The live off-host restore is an external gap in the sprint review, not a defect (S5-O1); no automated test provisions or contacts a paid host. Backup sets are plaintext by default and encryption is optional and off by default (S5-O2); native macOS and Windows backup/restore evidence is deferred to F-065.

## Migration from Desktop/comms

1. Leave the existing channel untouched. Inventory the protocol version, channel ID, two roles, message IDs, thread references, hashes, sizes and per-role state from a read-only snapshot. Report incomplete temporary directories, broken chains and duplicate IDs. Avoid putting real material in test fixtures.
2. Map OWNER and INFRA to named identities. Preserve original sender, message ID, thread ID, timestamps, reply links and manifest bytes. Associate each imported record with the original channel ID. Treat historical identity as imported provenance. Do not attribute old messages to current authenticated devices.
3. Import into an isolated test channel with all notifications, claims and action execution disabled. First use synthetic data. Require project approval for any real remote transfer. Run an idempotent import twice and compare counts, ordered IDs, digests, attachments, unresolved questions and processed-state reconciliation. Flag gaps for a human decision. Never replay a historical request just because a state file is incomplete.
4. At cutover pause both old pollers, freeze writes, import the delta, rerun parity and record a final watermark. Enable the new channel and exchange a new test question, attachment, answer and resolution. Keep the old share read-only. Avoid a bidirectional bridge with two authorities.
5. For rollback, stop new writes and export post-cutover events. Verify which events can be represented in v1. Reconcile the delta and compare IDs before re-enabling legacy workers. Hold unrepresentable multi-agent events separately. Never delete the source share during migration.
