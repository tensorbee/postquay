# Postquay release candidate 0.1.0 (S11)

**Candidate version:** `0.1.0`
**Sprint:** S11
**Date:** 2026-12-26
**Decision:** conditional (see [RELEASE_DECISION.md](RELEASE_DECISION.md))
**Shipping:** false · **Tag:** none · **Publish:** none · **Deploy:** none

**Since this record:** the server schema is now 50 and the local journal schema 34 (see [system.md](../system.md)). The numbers below are those of the candidate that was checked on the date above.

This record consolidates the support matrix, residual risks, upgrade notes, migration gate and release verification checklist. It is an evidence record, not a shipping claim. No tag was created, no release was uploaded, no infrastructure was deployed and no real release host was contacted (S11-O3). The decision record is kept separate from shipping.

The user-facing guide is [docs/guide/index.html](../guide/index.html). It is one self-contained offline HTML file with inline CSS, no scripts, no remote fonts, images or resource loads, and a table of contents; it is readable in a browser and printable.

## Support matrix

| Target | Archive | Installer | Self-update | Rollback | Doctor | Uninstall | Evidence |
|---|---|---|---|---|---|---|---|
| Linux x86-64, glibc 2.31+ | `postquay-0.1.0-x86_64-unknown-linux-gnu.tar.gz` | POSIX `sh` | yes | yes | yes | yes | **passed** locally |
| Linux arm64, glibc 2.31+ | `postquay-0.1.0-aarch64-unknown-linux-gnu.tar.gz` | POSIX `sh` | yes | yes | yes | yes | **pending** CI/cross-build |
| macOS Intel, macOS 12+ | `postquay-0.1.0-x86_64-apple-darwin.tar.gz` | POSIX `sh` | yes | yes | yes | yes | **pending** F-065 CI |
| macOS Apple Silicon, macOS 12+ | `postquay-0.1.0-aarch64-apple-darwin.tar.gz` | POSIX `sh` | yes | yes | yes | yes | **passed** locally (macOS 27.0.1 arm64, 2026-12-31); CI & reboot pending |
| Windows x64 and arm64 | not built | not provided | not provided | not provided | not provided | not provided | **deferred** by S11-O1 |

Linux x86-64 is built and tested natively here. Linux arm64 and macOS archives use the same reproducible `scripts/release.py` path with those targets; native macOS evidence comes from F-065's `macos-native` CI job (`macos-15-intel` and `macos-15`) and remains pending until the operator runs it (S11-O4). The F-065 plan named a `tests/macos_drill.rs`; the job instead runs `native_macos`, `release`, `installer`, `self_update` and `exit_s11`, as `docs/native-macos.md` records. Windows native support is deferred by S11-O1 and is never presented as a supported target; the portable code still compiles for the Windows target and strict cross-Clippy is green. There is no deb or rpm package: the client is per-user and self-updating.

## Residual risks

- macOS CI has not run yet; native Apple silicon install, update, rollback, terminal, Keychain, and suite checks passed locally on 2026-12-31, while Intel macOS, `macos-native` CI, `launchctl` reboot login, second-account isolation, and remote HTTPS server testing remain pending (S11-O4).
- Apple signing and notarisation are not used, by operator decision on 2026-12-26: installs go through `curl`, which macOS does not quarantine. An archive downloaded in a browser may show a Gatekeeper warning. See [publishing](../publishing.md).
- The production signing key ceremony, stable HTTPS URL and DNS ownership are not done. `get.postquay.dev` has no verified ownership or live installer in this project; do not run scripts from that address (S11-O3).
- No real release host was contacted. The installer and updater were exercised against local `file://` mirrors with test keys generated inside temporary directories.
- No live DigitalOcean pilot: TLS chain and expiry, private listeners, a forced restart, a Caddy restart, a real WebSocket reconnect and catch-up, a replacement-host restore and the full-disk guard are operator-only (S5-O1).
- No live coding-host pilot: Codex, Claude Code, Antigravity, OpenCode and OMP were not launched and no model credits were spent (S9-O1). Antigravity and OMP binaries are absent on the reference machine.
- The real Desktop/comms layout is an assumption. The repository has no specification of the real protocol; the operator must run `legacy inventory` against the real share (S10-O1).
- Windows x64/arm64 is deferred by S11-O1.
- No deb or rpm package is built in S11.
- No periodic update check and no OS notification are built in. Updates are operator-initiated only.
- The installer's candidate-binary trust boundary remains: the bootstrap script is a trust boundary, and a checksum fetched beside an unverified script is insufficient.
- Rollback after a migration depends on the snapshot and the content-free write fingerprint. A rollback is refused when newer writes would be lost.

## Upgrade notes

- Local journal 19 and server schema 015 are unchanged by S11. F-060 adds no migration and no update table (S11-R2).
- A release whose manifest requires a newer local schema takes a snapshot before migration. The updater refuses an incompatible release before activation.
- A client update never upgrades a remote server. Server upgrades follow `deploy/rollback.md`.
- A package-managed install reports its own upgrade command and refuses `self update` with `package_managed` (2). No package is built in S11.
- Stopped channels stay stopped across an update. Only a previously running service restarts; a paused service stays paused and a manual stop stays a manual stop.
- Queued, uncertain and held work, cursors, leases and receipts are preserved because no update writes a journal row.
- PATH edits are reversible and recorded in the marked installer block.
- Uninstall keeps local data unless `--purge-data` is explicit and confirmed.
- Rollback is refused with `rollback_would_lose_writes` (6) when the content-free fingerprint shows newer writes; the recovery steps are printed. A rollback never lowers `last_release_seq`.
- Interrupted updates are recovered by the next `postquay self update` or `postquay service start` from the fsynced restart journal.

## Migration gate

- **Server schema:** 015. The committed server migrations stay byte-identical.
- **Local journal schema:** 19. The committed local migrations stay byte-identical.
- F-060 adds no migration. No server migration and no local migration are performed by this story (S11-R2).
- `tests/journal_schema.rs` proves the local journal stays at 19, the update state adds no journal table and a schema-1 fixture upgrades to 19 across restarts. The server migration tests prove schema 015.
- A release manifest carries `local_schema_min`, `local_schema_max` and `protocol_major`. The updater refuses an incompatible release before activation. The installer does not compare them: after `--allow-downgrade` an older program may refuse a newer journal (`schema_newer`) until a newer release is installed again.
- The migration gate is a release precondition: a manifest that requires a newer schema must be accompanied by the matching snapshot and migration evidence.

## Release verification checklist

The checklist follows `docs/installation.md` § Release evidence. Linux x86-64 rows are filled from local tests. Linux arm64 and macOS rows cite F-065's CI and runbook and remain pending. Windows rows are deferred by S11-O1.

| Step | Command | Expected result | Evidence | Status |
|---|---|---|---|---|
| Clean install | `sh packaging/install.sh --base-url file://<mirror> --trust-key <key.pub> --yes --path` | Install tree, `install.json`, `current`, bin symlink, PATH block; `--version` and `doctor` pass | `tests/installer.rs` (`clean_install_reports_version_and_doctor`) | passed (Linux x86-64) |
| Repeat install | same command at the same version | `unchanged`; `install.json` not rewritten; data preserved | `tests/installer.rs` (`rerun_same_version_is_unchanged`, `rerun_preserves_state_data`) | passed |
| Pinned install | `sh packaging/install.sh --base-url ... --version 0.1.0 --yes` | `current` switches, `previous_release` recorded, PATH and owned files preserved | `tests/installer.rs` (`pinned_install_switches_release_and_preserves_path`) | passed |
| Noninteractive install | same command with `--yes` off a TTY | succeeds; without `--yes` refuses `confirmation_required` (2) | `tests/installer.rs` (`noninteractive_without_yes_is_refused`) | passed |
| Update from previous supported version | `postquay self update --yes` | install record, `current` and `--version` move; queue and stopped channels survive | `tests/exit_s11.rs`, `tests/self_update.rs` | passed (83.13 s exit drill) |
| No-op update | `postquay self update --yes` at the current version | success with no byte change to the install record or state | `tests/self_update.rs` (`update_is_a_no_op_when_current...`) | passed |
| Uninstall | `postquay uninstall --yes` | install tree and bin symlink removed; state, journal and queued row kept | `tests/exit_s11.rs`, `tests/installer.rs` | passed |
| Rollback | `postquay self rollback --yes` | previous verified release active; queue, stopped channel and replay floor preserved | `tests/exit_s11.rs`, `tests/self_update.rs` | passed |
| Invalid signature | tampered `manifest.json.sig` or archive | `release_unverified` (8), nothing activated | `tests/release.rs`, `tests/self_update.rs` | passed |
| Wrong target | manifest for another target | `unsupported_target` (2) before writing | `tests/installer.rs` | passed |
| Interrupted download | broken or truncated archive | `release_unverified` (8) or `download_failed` (4), nothing activated | `tests/installer.rs`, `tests/release.rs` | passed (local mirror) |
| Expired metadata | manifest past `expires_at` | `release_expired` (8) | `tests/exit_s11.rs`, `tests/self_update.rs` | passed |
| Low disk | free space below archive + extracted + snapshot + 64 MiB | `insufficient_storage` (4), nothing staged | `src/self_update.rs` unit tests | passed |
| Locked executable | updater lock held | `update_in_progress` (6), nothing written | `tests/self_update.rs` | passed |
| Concurrent updaters | two updaters at once | one proceeds, the second is `update_in_progress` (6) | `tests/self_update.rs` | passed |
| Failed migration | health check fails after replacement | previous verified release and snapshot restored; `update_health_failed` (8) | `src/self_update.rs` unit tests, `tests/self_update.rs` | passed |
| PATH and channel states after recovery | `postquay doctor --json`, `channel list --all`, `queue list` | PATH block intact; stopped channel stopped; queued row preserved | `tests/exit_s11.rs` | passed |
| Tested install URL | `file://` mirror built by `scripts/release.py` | signature and SHA-256 verified before extraction | `tests/installer.rs`, `tests/exit_s11.rs` | passed (offline mirror; no live URL) |
| macOS clean install/update/rollback | F-065 CI job and `tests/native_macos.rs` | native pass | Apple silicon local (`native_macos`, `exit_s11`, `installer`, `self_update`, `release`); Intel & CI pending | passed locally (arm64); Intel & CI pending (S11-O4) |
| Linux arm64 clean install/update/rollback | same suite on the arm64 target | pass | cross-build and CI | pending |
| Windows install/update/rollback | none | not supported | S11-O1 / F-065 trace | deferred |

## Reproduction from the guide on Linux

The three reproduction paths below were run on Linux x86-64 with synthetic data. The commands are the ones in the guide. No real host, identity provider, credential store, release host or Desktop share was contacted.

### Fresh local deployment (server plus client)

Commands (with a disposable configuration naming an owner-only temporary data directory):

```console
postquay serve --config /path/to/server.toml --check-config
postquay serve --config /path/to/server.toml
postquay service start
postquay channel create localdemo --agent infra
postquay bind /path/to/workspace --channel localdemo --agent infra
postquay channel start localdemo
postquay channel list --all
postquay doctor --json
postquay channel stop localdemo
postquay service stop
```

Latest local result:

- `serve --check-config` exited 0 with every check `ok`; it did not create `server.sqlite3`, the lock or the data subdirectories.
- `/livez` returned `{"status":"ok"}` and `/readyz` returned `{"status":"ready"}` on the loopback listener.
- The client service reached `running`; `channel create` returned a channel with desired state `stopped`, `bind` returned a binding UUID, and `channel start` returned desired state `running`.
- `channel list --all` showed one local channel with `binding_count: 1` and `connection: local`.
- `doctor --json` reported `ok:true`, schema 19, protocol major 1, all ten checks `ok`.
- `channel stop` returned desired state `stopped`; `service stop` returned `manual_stop:true`, `state:stopped`.
- The server and client children were stopped; no listener remained on the test port.

This path is also automated by `tests/release_reproduction.rs` (Unix-only, real server and real client, drop guards), which passed in 0.72 s.

### Two-machine handover with two disposable homes

Commands:

```console
cargo test --locked --test exit_s09
```

The drill starts one real `postquay serve`, two disposable homes (`requester` and `handler`) in one synthetic organisation and channel. It installs the bundled skill project-locally for each of the five documented host profiles, runs fixed POSIX shell drivers through the approved session path, asks and answers a question, completes a consented handover to the second agent, runs the four refusals and records the wake mode. It launches no real coding host and spends no model credits (S9-O1). It runs only inside a disposable Secret Service on Linux (S11-R6).

Latest local result: 1 passed, 0 failed; the inner test finished in 6.28 s (6.88 s wall including the disposable-session re-exec). No daemon survived the test.

### Retention recovery

Commands:

```console
cargo test --locked --test exit_s08
```

The drill starts one real `postquay serve`, two disposable homes (`desk` and `laptop`) in one channel holding old resolved threads, a recent open thread and new work. The laptop trims its local cache while offline; the desk trims the server with a person's approval, preview ticket and `TRIM` phrase. A pre-trim backup is restored with the exported deletion log, and the returning laptop clears retired bodies, holds its queued reply as `thread_retired` and delivers a legitimate new message exactly once. Time moves only through a stopped server's SQLite fixture.

Latest local result: 1 passed, 0 failed; the inner test finished in 4.75 s (5.14 s wall). No daemon survived the test.

## Evidence table

| Item | Value |
|---|---|
| Candidate version | `0.1.0` |
| Compiled target | `x86_64-unknown-linux-gnu` |
| Local journal schema | 19 |
| Server schema | 015 |
| Protocol major | 1 |
| Installer/updater mirror | local `file://` mirror built by `scripts/release.py` |
| Signing key | disposable Ed25519 key generated inside a temporary directory; no key committed |
| `cargo test --locked --test guide` | 2 passed; 0 failed; 0.01 s |
| `cargo test --locked --test release_reproduction` | 1 passed; 0 failed; 0.72 s |
| `cargo test --locked --test exit_s11` | 1 passed; 0 failed; 83.13 s |
| `cargo test --locked --test exit_s09` | 1 passed; 0 failed; 6.28 s inner / 6.88 s wall |
| `cargo test --locked --test exit_s08` | 1 passed; 0 failed; 4.75 s inner / 5.14 s wall |
| `cargo test --locked --test installer` | 15 passed; 0 failed; 2.37 s |
| `cargo test --locked --test self_update` | 8 passed; 0 failed; 60.81 s |
| `cargo test --locked --test doctor` | 7 passed; 0 failed; 0.59 s |
| `cargo test --locked --test release` | 14 passed; 0 failed; 50.01 s |
| `cargo test --locked --test journal_schema` | 5 passed; 0 failed; 0.64 s (re-run alone; see note) |
| `cargo fmt --check` | clean |
| Native strict Clippy (`cargo clippy --locked --all-targets -- -D warnings`) | clean |
| Cross-Clippy `x86_64-pc-windows-gnu` | clean |
| Cross-Clippy `aarch64-apple-darwin` | clean |
| `python3 scripts/verify.py` | exit 0; 103 `test result: ok` suites; ledger, skill drift, Python preview, formatting, Clippy, build, full tests and diff checks passed |

The `journal_schema` suite failed once while it ran in parallel with the release suite and passed on three consecutive isolated re-runs. The failure was not reproduced in isolation and no F-060 code touches the journal or the update state; the parallel run is recorded here rather than hidden. The release gate runs the suite again.

No message body, subject, attachment name, token, key, header or local path is recorded in this table.

## Native Apple silicon evidence (2026-12-31)

Run locally on `macOS 27.0.1` (`arm64`, Build `26A434`), `rustc 1.97.1`, Node 24, at schema 37 (server) / schema 32 (local):

- `uv run --with textual==7.5.0 python scripts/verify.py`: exit 0 — **2,378 Rust tests passed, 0 failed, 0 ignored** across 63 active suites (1,788 unit tests + 590 integration tests including `native_macos` 12/12, `exit_s11` 1/1, `installer` 27/27, `self_update` 33/33, `release` 14/14, `doctor` 8/8, `backup` 8/8, `server_uploads` 7/7, `web` 26/26; 15 Linux Secret Service suites compile with 0 tests on macOS), strict Clippy, `cargo fmt --check`, 94 web tests (`web/dist` unchanged), and Python checks (25 script + 46 test, 3 skipped).
- Native interactive drill (disposable `/tmp` state and synthetic data): `demo` PTY, `here` (`--local`), `run` (messaging + operator refusal), `service stop`/`service run` manual-stop survival and restart recovery, local task memory create/append/resume, `tui` PTY resize and detach keeping the daemon running, `doctor --json` (10/10 ok), launchd plist install/idempotence/uninstall without invoking `launchctl`, and local `serve` + `connect` using the macOS login Keychain with throwaway profile `pq-validate-a` logged out and verified absent afterwards.
- Still untested on macOS: Intel (`x86_64-apple-darwin`), GitHub Actions `macos-native` CI job, `launchctl` bootstrap/bootout + reboot login, second disposable OS account isolation, and connecting a Mac to a real remote server over HTTPS.

## External gaps and owners

| Gap | Owner | Status |
|---|---|---|
| S5-O1: live DigitalOcean pilot, TLS chain and expiry, private listeners, forced restart, Caddy restart, real WebSocket reconnect and catch-up, replacement-host restore, full-disk guard | Operator | external; no live Droplet contacted |
| S9-O1: live Codex, Claude Code, Antigravity, OpenCode and OMP runs; no model credits spent | Operator | external; Antigravity and OMP binaries absent |
| S10-O1: real Desktop/comms layout; the assumed v1 protocol may mismatch the real share | Operator | external; real share never read by tests |
| S11-O3: production key ceremony, stable HTTPS URL and DNS ownership | Operator | external; `get.postquay.dev` unverified |
| S11-O4: native macOS CI evidence | Operator/CI | Apple silicon local passed (2026-12-31); Intel, CI, reboot & remote HTTPS pending |
| S11-O1: Windows x64/arm64 native support | Operator/F-065 | deferred |

## Release decision boundary

This candidate record does not create a tag, upload a release, deploy infrastructure, change DNS or contact a real release host. The separate [RELEASE_DECISION.md](RELEASE_DECISION.md) records `decision: conditional`, `shipping:false`, `tag:none`, `publish:none`, `deploy:none` and version `0.1.0`. The operator decides shipping after the macOS CI run, key ceremony and URL ownership are recorded.
