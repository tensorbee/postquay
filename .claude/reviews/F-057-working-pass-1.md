# F-057 working review, pass 1

Owner: DeepSeek (`deepseek`). Coordinator/integrator: Claude. Branch: `sprint/s11`.

## Reviewed revision and diff

- Base revision: `d796a433c1747e7ce036c9d40d76336d5d9580a6` (`F-065 record completion`).
- Working tree, uncommitted. No commit was made by the implementer.
- Changed files (13 modified, 5 new):
  - `src/release.rs` (new; canonical manifest, pinned trust, signed rotation, expiry, replay, target/schema/protocol checks, archive size/SHA-256, OpenSSH `sshsig` verification)
  - `src/self_update.rs` (new; managed `install.json`, truthful version surface, read-only snapshot, ownership-verified uninstall)
  - `src/cli.rs` (`--version`, `self verify`, `self snapshot`, `uninstall`, help, route tests)
  - `src/domain.rs` (F-057 codes and exits)
  - `src/main.rs` (module registration)
  - `Cargo.toml`, `Cargo.lock` (`ssh-key` 0.7 with `std` and `ed25519`)
  - `scripts/release.py` (new; reproducible archives, canonical manifests, operator-supplied signing, disposable keygen)
  - `tests/release.rs` (new; 14 acceptance tests)
  - `tests/test_release.py` (new; 8 script tests)
  - `tests/cli.rs` (version, verify, snapshot, uninstall, exit mapping)
  - `tests/journal_schema.rs` (snapshot acceptance)
  - `.github/workflows/preview.yml` (`macos-native` runs `cargo test --locked --test release`)
  - `README.md`, `docs/installation.md`, `docs/delivery.md`, `docs/agents.md`, `docs/hld/16-development-backlog.md`
- Untouched by this pass: `docs/sprints/BACKLOG.md`, `docs/sprints/CURRENT_SPRINT.md`, `docs/sprints/SPRINT_PLAN.md`, `docs/sprints/SPRINT_TRACKER.md`, `docs/sprints/AS_BUILT.md`, `docs/sprints/as-built/` and `.claude/plans` carry the coordinator's pre-existing edits; no ledger, plan or as-built file was edited.

## Scope

Deliver S11 F-057: reproducible Unix release archives, an OpenSSH `sshsig` Ed25519 manifest signature with pinned trust, signed monotonic key rotation, expiry and `release_seq` replay protection; a truthful `--version`; `postquay self verify`; the visible `postquay self snapshot`; ownership-verified `postquay uninstall`; `scripts/release.py`; and the tests and documentation that evidence them. No Windows archive/installer/native check (S11-O1), no deb/rpm, no server or local migration (S11-R2), no environment-gated hook (R1), no real signing key, release host, HTTPS URL, DNS change or notarisation (S11-O3). Linux x86-64 is native here; Linux arm64 and macOS use the same script and CI/operator runs; strict cross-Clippy covers Windows x64 and macOS ARM64.

## Binding rulings and plan deviations

- **S11-R3 overrides the plan's detached-Ed25519 wording.** The manifest is signed as an OpenSSH `sshsig` Ed25519 signature in the `postquay-release` namespace over the exact `manifest.json` bytes. Rust verifies with the maintained `ssh-key` 0.7 crate (RustCrypto, `std` + `ed25519`), so `ssh-keygen -Y verify` and the Rust verifier agree.
- **S11-R4 overrides the plan's `--version` text.** `--version` prints the compiled `CARGO_PKG_VERSION`; `--version --json` adds `release_version`, `release_seq` and `target` from the managed `install.json` and reports `managed:true`. The record's version is never presented as the binary version.
- **Archive layout.** The archive contains only `postquay`; `manifest.json`, `manifest.json.sig`, `stable.json` and `stable.json.sig` are external release metadata. Putting the manifest inside the archive would be circular because the manifest carries the archive SHA-256, and S11-R3 requires verifying the signature and archive hash before extraction. The release directory still carries the manifest and signature beside the archive, as the install layout expects.
- **No deb/rpm, no Windows artefacts.** The client is per-user and self-updating; a distro package would install into a root-owned prefix and need a second signing/upgrade path. Windows is deferred by S11-O1; Apple codesign/notarisation remains an operator gap under S11-O3.

## Acceptance trace

| Acceptance clause | Code | Test / evidence | Result |
|---|---|---|---|
| Reproducible release archives | `scripts/release.py::_archive_bytes` (sorted entries, mtime 0, owner/group 0, mode 0755, `gzip(mtime=0, filename="")`) | `tests/test_release.py::test_archive_is_reproducible_and_fixed` (byte-identical builds, tar/gzip metadata) | passed |
| Signed manifest | `src/release.rs::parse_manifest`/`verify_with_store`; `scripts/release.py::_sign` | `tests/release.rs::valid_manifest_verifies_with_rust_and_ssh_keygen`; `tests/test_release.py::test_signing_key_must_be_owner_only_and_signature_verifies` | passed |
| Invalid signature/manifest refused | `verify_with_store` verifies exact signed bytes | `tests/release.rs::tampered_manifest_is_refused_by_both_verifiers` (Rust and `ssh-keygen -Y verify`) | passed |
| Invalid archive refused before execution | `verify_with_store` checks size and SHA-256 and never extracts or executes | `tests/release.rs::tampered_archive_is_refused_before_execution` (same-size byte flip, marker never created) | passed |
| Wrong size/target/version/channel/schema/protocol refused | `verify_with_store`; `parse_manifest` | `tests/release.rs::wrong_size_target_version_and_schema_are_refused` | passed |
| Expiry | `parse_rfc3339`; `expires_at`; `key_not_yet_valid`/`key_expired` | `tests/release.rs::expired_metadata_is_refused`, `expired_or_not_yet_valid_signing_keys_are_refused` | passed |
| Pinned trust and rotation | `parse_trust_store`, `apply_rotation`, `parse_rotation` | `tests/release.rs::unknown_and_revoked_keys_are_refused`, `signed_rotation_adds_a_key_and_revokes_the_old_one` (add, revoke, untrusted signer, replayed rotation) | passed |
| Replay protection | `release_seq` against `updates/state.json`; `--allow-downgrade` reports `downgrade` | `tests/release.rs::replayed_release_seq_is_refused_without_downgrade` | passed |
| Truthful version | `self_update::version_json`; `cli::version_command` | `tests/release.rs::version_is_truthful_for_source_and_managed_install`; `tests/cli.rs::version_prints_the_compiled_binary_version` | passed |
| `self verify` surface and exits | `cli::route_self_verify`, `self_verify`; `release::verify_release` | `tests/release.rs`; `tests/cli.rs::self_verify_requires_arguments_and_reports_missing_files`; unit route test | passed |
| `self snapshot` visible and read-only | `self_update::snapshot`; `copy_journal` read-only online backup; 0600 index | `tests/journal_schema.rs::self_snapshot_copies_schema_nineteen_without_writing`, `self_snapshot_refuses_a_missing_or_newer_journal` | passed |
| Uninstall ownership and data preservation | `self_update::uninstall`; digest pre-check; owned files only; `--purge-data` confirmation | `tests/release.rs::uninstall_removes_only_owned_files_and_preserves_data`, `uninstall_refuses_digest_mismatch_and_unmanaged_target`, `uninstall_purge_requires_confirmation`, `uninstall_purge_refuses_a_state_directory_inside_the_install_root` | passed |
| Operator refusal | `cli::route` refuses `self`/`uninstall` when an approved session is present | `cli::tests::routes_version_self_verify_snapshot_and_uninstall`, `self_and_uninstall_refuse_invalid_shapes_and_agent_sessions` | passed |
| No migration | no schema change; server 015/local 19 unchanged | `tests/journal_schema.rs`; `scripts/verify.py` | passed |
| macOS CI | `.github/workflows/preview.yml` adds `cargo +stable test --locked --test release` | job definition; native result pending (S11-O4) | pending |
| Windows | no archive/installer/native check | strict Windows cross-Clippy exit 0 | deferred (S11-O1) |

## Issues found and fixed

1. **`scripts/release.py` used `os.stat_result.is_symlink()`.** `--binary` failed with `AttributeError` before building a fixture. Fixed by checking the unresolved `pathlib.Path` with `is_symlink()`/`is_file()` before `resolve()`. Reproducer: `python3 scripts/release.py build ... --binary PATH`; the Rust fixture test initially failed with the same error.
2. **Strict Clippy collapsible `if` in `src/self_update.rs`.** The `symlink_metadata` directory check was collapsed to a let-chain. Reproducer: `cargo clippy --locked --all-targets -- -D warnings`.
3. **Concurrent snapshot index appends.** Two `self snapshot` runs could read-modify-write `index.json` and lose an entry. Added an owner-only `.index.lock` with `create_new`, a 60 s stale-lock reclaim and `service_busy` (exit 4) when another writer holds it. Reproducer: two concurrent snapshots against one state directory.
4. **Snapshot backup could spin forever under a busy journal.** Added a 30 s backup deadline that returns retryable `service_busy` instead of looping on `Busy`/`Locked`. Reproducer: hold a write transaction while snapshotting.
5. **Uninstall ordering could leave a partial removal.** The marked PATH block is now removed first, before links and owned files, so a failed profile write leaves every owned file and `install.json` intact for a retry. A missing profile file is tolerated as “no block” instead of refusing the whole uninstall.
6. **Path-traversal hardening.** `current` and `bin_dir` symlink targets with `..` are refused; `install.json` `bin_dir`, `releases_dir`, `current`, `trust_store` and `path_edit.file` reject `..`; duplicate owned paths are refused. Reproducer: a record with `bin_dir=/tmp/../etc` or a link target `root/../elsewhere`.
7. **RFC 3339 parser accepted trailing junk and invalid calendar dates.** It now requires exactly 20 bytes ending in `Z`, a real day for the month/leap year and valid time bounds. Reproducer: `2026-01-01T00:00:00Zjunk`, `2026-02-30T00:00:00Z`.
8. **Manifest/trust/rotation parsers ignored unknown fields.** Added strict field allowlists; `parse_trust_store` now requires `rotation_seq`; a key validity window must be non-empty. Reproducer: add `"extra":1` to a signed manifest or omit `rotation_seq`.
9. **`self verify` accepted no trust source at the route layer.** It now requires exactly one of `--trust-key`/`--trust-store` (and rejects both), with CLI tests. Reproducer: `self verify --manifest a --signature b --archive c`.
10. **Missing test coverage for channel/protocol and key expiry.** Added channel and protocol cases, expired/not-yet-valid key tests, a same-size archive tamper (so SHA-256, not size, rejects it), and a state/install overlap purge refusal. `scripts/release.py` also now refuses `expires_at <= created_at`, with a Python test.

No stale-state, concurrent-write, failed-operation, crash-recovery, redaction or unsupported-platform defect remained after these fixes:
- `self verify` writes nothing and never executes or extracts the archive;
- the snapshot source is opened read-only and the test proves source bytes, `user_version` and journal row count are unchanged;
- uninstall verifies every owned digest before removing anything and keeps the state directory unless `--purge-data` is confirmed;
- `--version` reports the compiled version and never the record's version as the binary version;
- Windows and macOS cross-Clippy stay green.

## Retests

Exact commands and results on this Linux x86-64 machine:

```console
cargo fmt --check
# exit 0

cargo clippy --locked --all-targets -- -D warnings
# exit 0

cargo test --locked --test release
# 14 passed; 0 failed

cargo test --locked --test cli
# 34 passed; 0 failed

cargo test --locked --test journal_schema
# 4 passed; 0 failed

cargo test --locked --bin postquay release
# 16 passed; 0 failed

python3 -m unittest tests.test_release
# 8 passed

PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 \
  cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -q -- -D warnings
# exit 0

PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 \
  CC_aarch64_apple_darwin=aarch64-apple-darwin-clang \
  AR_aarch64_apple_darwin=aarch64-apple-darwin-ar \
  cargo clippy --locked --all-targets --target aarch64-apple-darwin -q -- -D warnings
# exit 0

python3 scripts/verify.py
# exit 0; 1604 Rust tests across 98 suites, 25 script tests, 20 Python preview tests (3 skipped)
```

`git diff --check` and `cargo fmt --check` are clean. The Linux release, CLI, journal and unit tests prove the Linux behaviour and the documented exits.

## Evidence

- `tests/release.rs` generates disposable Ed25519 keys in temporary directories with `ssh-keygen`, builds synthetic archives through `scripts/release.py`, and signs manifests with `ssh-keygen -Y sign -n postquay-release`. It proves `ssh-keygen -Y verify` and the Rust `ssh-key` verifier accept the same bytes and both refuse a tampered manifest; the Rust verifier refuses a same-size tampered archive by SHA-256 before any execution, unknown/revoked/expired/not-yet-valid keys, wrong size/target/version/channel/schema/protocol, expired metadata, replay with and without `--allow-downgrade`, an untrusted or replayed rotation, and accepts a signed rotation that adds a key and revokes the old one. It also proves the source and managed version surfaces and uninstall ownership, digest mismatch, purge confirmation and state/install overlap refusal.
- `tests/test_release.py` builds the same fake binary twice with the same `SOURCE_DATE_EPOCH` and compares archive bytes; it proves sorted entries, fixed mtime, owner/group 0, mode 0755 and a timestamp-free gzip header, canonical JSON, no private key from `build`, owner-only `keygen` outside the repository, refusal of unsupported targets and expired metadata, and a static check that the script imports no network module and contains no URL.
- `tests/journal_schema.rs` proves `self snapshot` produces a readable schema-19 copy, leaves the source bytes and `user_version` unchanged, writes no journal row, uses 0600 modes, appends a content-free index entry, honours `--out`, and refuses a missing journal (`not_found`, 3) or newer schema (`schema_newer`, 2).
- `tests/cli.rs` covers `--version`, `--version --json`, `self verify`, `self snapshot`, `uninstall`, missing files, missing/duplicate trust sources, unmanaged uninstall, purge confirmation, unknown arguments and exit mapping; the `cli::tests` route test covers operator refusal in an approved session.
- The `macos-native` job runs `cargo +stable test --locked`, `cargo +stable test --locked --test native_macos`, `cargo +stable test --locked --test release` and `cargo +stable clippy --locked --all-targets -- -D warnings` on `macos-13` and `macos-14`, `fail-fast: false`.
- No server or local migration is added: server 015 and local journal 19 stay byte-identical (S11-R2). No environment-gated production hook is added (R1). No real signing key, release host, HTTPS URL, DNS change, private key or credential is used or committed.

## Platform limits

- **Linux x86-64 native.** Archives, verification, snapshot, version and uninstall are built and tested natively here.
- **Linux arm64 and macOS Intel/Apple Silicon are pending native/CI acceptance.** The script supports those targets; the `macos-native` CI job now runs the release test suite, but CI has not run. This machine only cross-compiles and runs strict Clippy for `aarch64-apple-darwin`; that is supplementary, never native acceptance (S11-O4).
- **Windows is deferred by S11-O1.** No Windows archive, installer, PowerShell entry point or native check is added; strict Windows cross-Clippy is green.
- **No deb/rpm.** The client is per-user and self-updating; a distro package would conflict with the managed-install manifest and need a second signing path.
- **Apple codesign/notarisation is not claimed.** It remains an operator runbook gap under S11-O3; the macOS archive is not claimed as signed or notarised by Apple in this sprint.
- **No real release host.** The script never publishes, uploads or contacts a host; tests use disposable keys and synthetic archives only.

Verdict: clean
