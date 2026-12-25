# F-053 working review, pass 1 (DeepSeek)

Reviewed: `sprint/s10` working tree, no F-053 commit. `HEAD` is `bf32d70`
(`S10 design plans and rulings`). Scope: F-053 only, the read-only legacy
inventory. Read `CLAUDE.md`, `.claude/WORKFLOW.md`,
`.claude/commands/implement-feature.md`, `microscope.md`, `verify.md`, the
skills, `.claude/plans/F-053-design.md`, the S03-S10 rulings (S10-O1,
S10-R1, S10-R2, S10-R3, S10-R7 are binding), the F-053 acceptance entry in
`docs/hld/16-development-backlog.md`, and the existing CLI, domain, attachment
and IPC code.

## Scope and diff

New files:

| Path | Lines | Purpose |
| --- | --- | --- |
| `src/legacy/mod.rs` | 12 | module surface; only `inventory` is exposed |
| `src/legacy/protocol.rs` | 529 | v1 `channel.json`, `message.json`, `state.json`, `manifest.json` parsing, UUID and RFC 3339 validation |
| `src/legacy/share.rs` | 318 | read-only file reads, symlink/reparse refusal, manifest verification, ordered digest |
| `src/legacy/inventory.rs` | 875 | redacted report: roles, messages, duplicates, broken chains, manifests, temporaries, problems |
| `tests/legacy_inventory.rs` | 792 | synthetic v1 share, no-write proof, read-only mode proof, refusal matrix, redaction sweep |
| `docs/legacy-protocol.md` | 207 | assumed v1 layout, refusals, redaction rules, operator runbook |

Tracked edits: `README.md`, `docs/delivery.md`, `docs/system.md`,
`docs/hld/16-development-backlog.md`, `src/cli.rs` (route, parsing, help,
session refusal), `src/domain.rs` (three codes and exit mapping), `src/main.rs`
(`mod legacy;`), `tests/cli.rs` (help and argument-shape tests). No
`Cargo.toml`, `Cargo.lock`, migration, server route, IPC name, journal table or
`.claude/plans` file changed. Server 001-015 and local 001-016 stay
byte-identical (S10-R1). Ledger files were not touched.

## Requirements traced

- S10-O1: `docs/legacy-protocol.md` states the layout is an assumption from
  `docs/system.md:164` and `docs/delivery.md` only. Every fixture is a
  synthetic share under `tempfile`; no test, script or code path reads
  `~/Desktop`, the real Desktop/comms share or any real legacy share. The
  runbook makes the real-share read an operator step and a reported mismatch an
  external gap.
- S10-R2: one `legacy_channel_invalid` (exit 2) for a malformed descriptor,
  unknown version and wrong role set; an unknown numeric version carries
  `details {protocol_version, supported:[1]}` (`src/legacy/protocol.rs:118-131`,
  `src/domain.rs`). Roles are exactly `OWNER` and `INFRA`
  (`protocol.rs:same_role_set`). A damaged share exits 0 with a `problems` list
  (`inventory.rs:298-319`). The CLI is standalone: it opens no journal, contacts
  no daemon and works with the service stopped (`cli.rs:legacy_command`).
- S10-R3: every read uses `OpenOptions::read(true)` (`share.rs:read_file`,
  `sha256_file`); no create, truncate, rename, lock or temp directory anywhere.
  `tests/legacy_inventory.rs` snapshots the entry set, bytes, mtime, mode (Unix)
  and content digest before and after, asserts equality, and repeats the read
  with all directories at 0555 and files at 0444. `.lock` and `.tmp-*` are
  reported only.
- S10-R7: the report carries IDs, counts, sizes, digests, role names and
  share-relative directories only. Manifest findings carry an index and
  digests, never a name (`share.rs:verify_manifest`). The test greps the whole
  envelope for the synthetic body and subject markers, the absolute share path,
  the attachment name and an unlisted file name.
- Refusals: missing path or unmounted share is retryable
  `legacy_share_unavailable` (4); an existing non-directory is `invalid_request`
  (2); missing, unreadable or malformed `channel.json`, unknown version or wrong
  role set is `legacy_channel_invalid` (2); a `--channel-id` mismatch is
  `legacy_channel_mismatch` (2); missing `--json` is `json_required` (2); an
  approved session is `operator_forbidden` (5) before any parse or read
  (`cli.rs` session refusal list). The integration test proves the session
  refusal with a real sealed memfd and a nonexistent share path, so no share is
  touched.
- Reader discipline: `ipc::refuse_reparse` is applied to the share, roles,
  messages, body, manifest, state and every file. A symlinked role, message,
  state or file is reported `symlink_refused` and skipped. Absolute and `..`
  paths are refused by `attachments::validate_relative_path`; a manifest name
  with a path separator is a malformed manifest. A missing `PROTOCOL.md` is a
  problem, not a refusal.
- Portability: library code uses only `std`, `serde_json`, `sha2`, `uuid`,
  `unicode-normalization` and the existing `ipc` abstraction. Unix-only mode
  assertions and symlink fixtures are `cfg`-gated; the Linux session test is
  `cfg(target_os = "linux")`.

## Issues found and fixed during the pass

1. `ManifestEntry::index` is `u32`, while the first draft stored the report
   index as `u64`. Fixed the conversion in `protocol::Manifest::entries` and
   `ManifestIssue.file_index`; the JSON still emits a number.
2. `RoleState` stored only the processed count, so the unknown-ID count could
   not be computed. Added a private `processed_ids` field and computed
   `unknown` against the role's parsed message IDs.
3. Duplicate IDs were emitted in alphabetic role order (`INFRA`, `OWNER`).
   Changed to the documented `OWNER`, `INFRA` order.
4. A symlinked `state.json` returned a default state with `missing:false`. It now
   reports `missing:true` and `symlink_refused`.
5. A non-directory role path was labelled `symlink_refused`. It now reports
   `invalid_role_dir`; the symlink case stays `symlink_refused`.
6. Clippy `collapsible_if` on the channel filter and `--channel-id` validation;
   collapsed with let chains. Clippy `only_used_in_recursion` on the test mode
   walker; removed the unused parameter. A test-local `manifest` variable
   shadowed the helper function; renamed it.

No issue remained open at the end of the pass.

## Retests

- `cargo test --locked --test legacy_inventory`: 10 passed, 0 failed.
- `cargo test --locked --bin postquay legacy`: 26 passed, 0 failed (24
  `src/legacy/*` unit tests plus 2 CLI routing tests).
- `cargo test --locked --test cli legacy`: 2 passed, 0 failed.
- `cargo fmt --check`: clean.
- `PATH=/tmp/opencode/zig-tools:$PATH LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo
  clippy --locked --all-targets -q -- -D warnings`: clean.
- Windows GNU cross Clippy: clean.
- macOS ARM64 cross Clippy with the Zig/Clang sysroot: clean.
- `python3 scripts/verify.py`: exit 0; 89 `test result: ok` suites, no failed
  suite.

## Platform limits

Linux native is the only platform that executed the no-write proof, including
mode bits and the 0444/0555 read-only repeat. Windows x64 GNU and macOS ARM64
were checked with strict cross Clippy only. Native macOS and Windows path,
reparse-point and inventory acceptance is deferred to F-065, as the plan
states. No real legacy share was read and no real credential, identity provider
or agent message was used.

Verdict: clean
