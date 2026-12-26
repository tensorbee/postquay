# F-061 working review, pass 1

- Story: F-061, one-command POSIX installer from a stable URL.
- Sprint: S11, branch `sprint/s11`.
- Owner: `deepseek`.
- Reviewed: working-tree diff for F-061 (no commit made). New files are `packaging/install.sh`, `tests/installer.rs` and `tests/test_installer.py`; modified files are `scripts/release.py`, `.github/workflows/preview.yml`, `README.md`, `docs/installation.md`, `docs/delivery.md`, `docs/agents.md` and `docs/hld/16-development-backlog.md`. The pre-existing `docs/sprints/BACKLOG.md` and `docs/sprints/CURRENT_SPRINT.md` edits were not touched.
- Scope: installer argument parsing, target/runtime detection, signed-manifest verification, archive size/SHA-256, extraction staging, install record, `current`/bin links, PATH edit and removal, reruns, pinning, dry run, conflicts, uninstall delegation and fallback, file:// mirror tests, CI and documentation evidence. No server, local schema, live host, network, PowerShell installer, service start, login startup, skills install or migration is in scope (S11-R2, S11-O1, S11-O3).

## Acceptance trace

| Requirement | Evidence |
|---|---|
| One-command per-user POSIX install | `packaging/install.sh`; `tests/installer.rs::clean_install_reports_version_and_doctor` installs `0.1.1` from a `file://` mirror, writes `install.json`, `current`, the bin link and a marked PATH block, then runs `--version` and `doctor`. |
| Verify before extracting/executing (S11-R3) | `verify_release`/`verify_archive` run `ssh-keygen -Y verify` and size/SHA-256 before `extract_and_install`; `tests/installer.rs::tampered_archive_is_refused_before_execution` replaces the archive with a marker binary and proves `release_unverified` (8) with the marker absent and no install root. |
| Pinned public-key placeholder and `--trust-key` (S11-O3) | `embedded_allowed` is marked `OPERATOR KEY CEREMONY REQUIRED`; `--trust-key` uses the supplied public key. `tests/test_installer.py` checks both markers and the verification commands. |
| Missing verifier/SHA tool fails closed | `verify_release` and `verify_archive` fail `release_unverified` (8); the static test asserts the codes. |
| Target/runtime refusal before writing (S11-O1, S11-R7) | `detect_os_arch`/`check_runtime`; `tests/installer.rs::unsupported_targets_are_refused_before_writing` covers Windows env, MINGW, MSYS, Cygwin, unknown arch, glibc 2.17 and macOS 11 with no install root. |
| Stable default, explicit pin, unavailable version | Stable `<base>/<target>/stable/manifest.json`; pin `<base>/<target>/releases/<V>/manifest.json`; `tests/installer.rs::pinned_install_switches_release_and_preserves_path` and `dry_run_version_unavailable_and_plain_http_write_nothing` cover pin and `version_unavailable` (3). |
| PATH optional and reversible | `--path` writes a marked block; `--yes` never edits silently; `tests/installer.rs::clean_install...`, `pinned_install...` and `uninstall_delegates...` cover add, preserve and removal; `same_version_path_repair_preserves_record_identity` covers re-adding a removed block. |
| Safe reruns preserve config/memberships/credentials/local data | Same-version rerun reports `unchanged` without rewriting `install.json`; `rerun_preserves_state_data` keeps synthetic journal and spool bytes across a pin. |
| Noninteractive conflicts fail | `confirmation_required` (2) without `--yes`; `install_conflict`/`uninstall_conflict` (6) for unmanaged or corrupt installs; `tests/installer.rs::noninteractive_without_yes_is_refused` and `install_conflict_and_corrupt_record_are_refused`. |
| Uninstall without data loss | Delegates to `postquay uninstall`; fallback removes only recorded owned files and the marked block; `tests/installer.rs::uninstall_delegates_and_preserves_data` and `fallback_uninstall_removes_only_owned_files_when_binary_is_missing` prove journal/data retention. |
| No network in tests; no PowerShell installer | Disposable Ed25519 key and `file://` mirror built with `scripts/release.py`; `tests/test_installer.py::test_no_powershell_installer` and `test_plain_http_and_unknown_schemes_are_refused`. |
| POSIX `sh` only | `sh -n`, `dash -n` and the static Bash-only-construct check pass; `shellcheck -s sh` is not installed here and is recorded as skipped (S11-R7). |

## Findings resolved during the pass

1. **High, `packaging/install.sh` parse_args (lines 880-887): shell injection through the PATH block.** The PATH line was written as `export PATH="$BIN_DIR:$PATH"`, and `$`, backtick and double quote were not rejected. Reproducer: `--bin-dir '$(id)' --path`, then source `~/.profile`; the command substitution would run. Fixed by rejecting `"`, `\`, `$`, backtick and newline in `--dir` and `--bin-dir`; `tests/test_installer.py::test_shell_metacharacters_in_paths_are_refused` covers `$`, backtick and quote values.
2. **Medium, `packaging/install.sh` `write_install_record` (lines 629-680): a same-version repair lost the install identity.** Rewriting the record minted a new `install_id`/`created_at` and set `previous_release` to null. Reproducer: install stable with `--path`, pin `0.1.0`, remove the PATH block and rerun `0.1.0 --path`; the record identity and previous release changed. Fixed by preserving the existing `install_id`, `created_at` and `previous_release`; `tests/installer.rs::same_version_path_repair_preserves_record_identity` covers it.
3. **Medium, `packaging/install.sh` `install_is_complete` (lines 378-405): missing links were reported as `unchanged`.** The function checked only owned-file digests, so removing `current` or the bin symlink still produced `unchanged` and `finish` could not run the installed binary. Reproducer: remove `current` and `$HOME/.local/bin/postquay`, rerun the same version. Fixed by checking both symlinks before returning complete; `tests/installer.rs::same_version_repair_recreates_current_and_bin_links` covers it.
4. **Medium, `packaging/install.sh` `remove_path_block` (lines 488-515): an unterminated marked block could delete following user lines.** The awk block consumed to EOF without the end marker and printed nothing. Reproducer: add `# >>> postquay installer >>>` plus user lines without the end marker, then uninstall. Fixed with an `END` clause that leaves an unterminated block in place.
5. **Low, `packaging/install.sh` parse_args/apply_path (lines 869, 889-892, 474): unsafe argument combinations and missing HOME.** `HOME` unset with only `--dir` silently used the current directory as the bin directory; `--dry-run --uninstall` could uninstall; `--purge-data` without `--uninstall` was ignored; `--path` without HOME failed late. Fixed by requiring both directories, refusing the unsafe combinations, and failing `--path` early when HOME is unavailable; `tests/test_installer.py::test_home_unset_requires_both_directories` and `test_unsafe_flag_combinations_are_refused` cover it.
6. **Low, PATH block matching used regex `grep`.** Paths containing regex metacharacters could match or miss the wrong line. Fixed by using `grep -Fq` for the marker and expected PATH line.

## Retests and evidence

- `sh -n packaging/install.sh`: pass.
- `dash -n packaging/install.sh`: pass.
- `python3 -m unittest tests.test_installer`: 11 tests, 10 pass, 1 skipped (`shellcheck` not installed; recorded for S11-R7).
- `cargo test --locked --test installer`: 15 passed.
- `cargo fmt --check`: pass.
- `cargo clippy --locked --all-targets -- -D warnings`: pass.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo clippy --locked --all-targets --target x86_64-pc-windows-gnu -q -- -D warnings`: pass.
- `PATH=/tmp/opencode/zig-tools:$PATH CC_aarch64_apple_darwin=aarch64-apple-darwin-clang AR_aarch64_apple_darwin=aarch64-apple-darwin-ar cargo clippy --locked --all-targets --target aarch64-apple-darwin -q -- -D warnings`: pass.
- `python3 scripts/verify.py`: pass on the final run. An earlier run hit a parallel-execution broken-pipe race in `tests/cli.rs::attachment_arguments_are_parsed_and_unsafe_paths_are_refused`; that test passes alone, and the final plain run of the whole gate passed.
- No real network, release host, HTTPS URL, DNS change, real signing key, private key commit, PowerShell installer, service start, login startup, skills install, server setup or migration was used. No commit was made.

## Residual notes

- The embedded pinned key block is deliberately a placeholder for the operator key ceremony (S11-O3). Production use must replace it before publishing a URL; the tests use `--trust-key`.
- Native macOS installer execution is added to the `macos-native` CI job but remains pending until the operator runs it (S11-O4). Windows installer evidence is deferred by S11-O1.
- `postquay doctor` on a completely fresh install reports a missing journal (exit 3); the installer prints an honest warning rather than hiding it.
- A signed archive is trusted input; the installer does not add a separate tar path-traversal sandbox beyond extracting into a private staging directory.

Verdict: clean
