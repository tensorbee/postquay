# F-050, Install and update runtime skills

## Scope

S09, size S. Depends on F-006 (the bundled product skills and host metadata) and F-049 (the versioned contract the installed skill text must match). It delivers `postquay skills plan|install|update|uninstall` for one project directory: host discovery for the five documented hosts, a sidecar manifest of managed files, atomic writes, symlink and path-escape refusal, conflict reporting that never overwrites a user edit without an explicit flag, idempotent installs, a shared discovery root registered once, and `plan` that writes nothing. It installs only into the selected project, never into a user's global host configuration, and it never touches an unrelated file.

Docs: docs/agents.md § Two skills, five hosts (the discovery table, one project copy per distinct path, the coordinator skill as a sibling folder under the same root); docs/agents.md § Operator workflow ("A future `skills plan` should show target paths, conflicts and diffs before installing. Preserve independent user edits on update and uninstall."); docs/agents.md § Portable command surface (operator envelope and exit codes); docs/installation.md § F-061 ("Require separate consent for login startup, server setup and skill installation. Uninstall removes only owned files unless the user explicitly elects to delete data."); docs/system.md § One service on each machine (the CLI is a client; this command needs no daemon); docs/hld/16-development-backlog.md § S09 F-050.

Affected paths: new `src/skills.rs`; `src/cli.rs` (top-level `skills` route, operator refusal inside a session, help text); `src/domain.rs` (six new codes and exits); `skills/postquay/SKILL.md` and `skills/postquay/agents/openai.yaml`, `skills/postquay-coordinator/SKILL.md` and `skills/postquay-coordinator/agents/openai.yaml` (embedded sources, text only where F-049 or F-052 requires it); tests new `tests/skills.rs`, extensions to `tests/cli.rs`; `README.md`, `docs/agents.md`, `docs/hld/16-development-backlog.md`.

Explicitly outside: installing into `$HOME`, a global host directory, a package manager or an installer; F-052's pilot harness; any daemon or IPC change (this command opens no service and writes no journal); any migration.

## Design

**Prior decisions.** S3-R1 (no hooks); S4-R1 (operation IDs and receipts — not applicable, this command performs no remote or journal mutation); S7-R1 (migration ownership); S8-R11 (fixtures, not clocks); S9-O1 (no real host, no paid credits). F-050 owns no migration: manifests live in the project tree, server 015 and local 15 stay current, server 016 is unused and local 16 belongs to F-051.

**Bundled content.** `src/skills.rs` embeds the four files with `include_str!` — `skills/postquay/SKILL.md`, `skills/postquay/agents/openai.yaml`, `skills/postquay-coordinator/SKILL.md`, `skills/postquay-coordinator/agents/openai.yaml` — and computes each file's SHA-256 at runtime with the existing `sha2` dependency (no build script). `SKILL_VERSION` is `env!("CARGO_PKG_VERSION")`; the bundle digest is the SHA-256 of the concatenated per-file digests, reported as `version` (`0.1.0+<12 hex>`) and `digest`. The whole bundled directory is the unit, so a host root receives `<skill>/SKILL.md` and `<skill>/agents/openai.yaml` with the relative layout preserved; a host that ignores `agents/openai.yaml` is unaffected.

**Hosts and roots.** One deterministic map, keyed by root so a shared root is one manifest entry:

| `--host` | project root |
|---|---|
| `codex` | `.agents/skills` |
| `antigravity` | `.agents/skills` |
| `opencode` | `.agents/skills` |
| `claude-code` | `.claude/skills` |
| `omp` | `.omp/skills` |

Two skills per root, as siblings: `postquay` and `postquay-coordinator` (docs/agents.md § Two skills, five hosts). `.agents/skills` serves codex, antigravity and opencode with one copy, so `--host codex` then `--host antigravity` reports `unchanged` and keeps one entry. `.opencode/skills` is documented as opencode's native alternative but is not installed by default (see open decisions). `--host all` targets the three distinct roots (`.agents/skills`, `.claude/skills`, `.omp/skills`).

**Manifest.** `.postquay/skills.json` at the project root, owner-only (mode 0600 on Unix), written atomically:

```json
{"version": 1, "roots": [{"root": ".agents/skills", "hosts": ["codex"],
  "skills": {"postquay": {"version": "0.1.0+ab12cd34ef56", "files": {"SKILL.md": "<sha256>", "agents/openai.yaml": "<sha256>"}},
             "postquay-coordinator": {"version": "0.1.0+ab12cd34ef56", "files": {"SKILL.md": "<sha256>", "agents/openai.yaml": "<sha256>"}}},
  "installed_at": "2026-12-25T10:00:00Z"}]}
```

A manifest entry is the only proof that a file was written by Postquay. A file present at a target path but absent from the manifest is `unmanaged`, never touched unless the operator passes `--force`; a manifest file whose current digest differs from the recorded digest is `modified`. No in-file marker is written, because a marker would change the content hosts parse and would break digest comparison (see open decisions).

**Commands.**

- `postquay skills plan [--host HOST|all] [--project PATH] --json` — writes nothing (no manifest directory, no temp file). Returns `{project, roots:[{root, hosts, state:"absent"|"installed"|"partial", skills:[{skill, version, files:[{path, state:"missing"|"unchanged"|"update_available"|"modified"|"unmanaged", installed_digest, bundled_digest, diff}]}]}], summary:{missing, unchanged, update_available, modified, unmanaged}}`. `diff` is a bounded unified diff (≤16 KiB per file) only for a `modified` or `update_available` managed file and is omitted otherwise.
- `postquay skills install [--host HOST|all] [--project PATH] [--force] --json` — without `--host`, installs for the roots already present in the project; with none present, refuses `host_required` (exit 2) naming the five hosts. Missing files are written; `unchanged` files are left byte-identical; `modified` or `unmanaged` files refuse `skill_conflict` (exit 6) with the paths and write nothing at all unless `--force`, which overwrites and adopts them into the manifest. Returns `state:"installed"|"unchanged"` and the per-file results.
- `postquay skills update [--host HOST|all] [--project PATH] [--force] --json` — rewrites only managed files whose bundled digest differs from the installed one; all-or-nothing: one `modified` managed file refuses `skill_conflict` (exit 6) and writes nothing unless `--force`. Returns `state:"updated"|"unchanged"` with `updated`, `unchanged` and `conflicts`.
- `postquay skills uninstall [--host HOST|all] [--project PATH] --json` — removes only files whose digest matches the manifest, removes a skill directory and its `agents` directory only when empty, leaves the root directory itself in place, and drops the host from the entry; the root's files stay while any other host is still registered for it. A `modified` file is preserved and reported. Returns `state:"uninstalled"|"partial"` with `removed` and `preserved`. It never deletes `.postquay/skills.json` while any entry remains.

All four require `--json`, share the documented envelope, and are refused inside an approved agent session with `operator_forbidden` (exit 5) by the `route` `has_session` list before any parsing (the `has_session` list gains `"skills"`). They are standalone CLI commands that contact no daemon and write no journal, so they work with the service stopped, like `backup create`.

**Safety.** `--project` defaults to the current directory; a missing path or a non-directory is `invalid_project` (exit 2). The project root is canonicalised once and every target is joined to that canonical root and re-checked after canonicalisation: an absolute target, a `..` component, a symlinked root, a symlinked target file or a path that resolves outside the canonical project root is refused before any write (`invalid_project`, exit 2), reusing `attachments::validate_relative_path` for the lexical checks and the file pool's canonical-path and symlink discipline, plus `ipc::refuse_reparse` for the root itself. A project path that is itself a symlink is accepted only because the canonical root becomes the containment boundary; nothing outside it is ever opened. Writes are temp-file-plus-`fs::rename` in the target directory (`std::fs::rename` replaces an existing file on all three platforms), with the temp removed on failure; a write failure is `write_failed` (exit 2) and leaves the previous file intact. No environment variable changes behaviour.

**Errors and exits.** `skill_conflict` (6), `skill_unmanaged` (2, update or uninstall with no readable manifest entry for the root or skill, including a missing or corrupt manifest, because ownership cannot be proven), `unsupported_host` (2, unknown `--host`), `host_required` (2), `invalid_project` (2), `write_failed` (2), plus `operator_forbidden` (5), `json_required` (2) and `invalid_request` (2). Each is added to `ErrorBody::exit_code` and the exit-code test.

**Failure and rollback.** `plan` is side-effect free. A refused install, update or uninstall writes nothing (all-or-nothing before the first rename). A crash between renames leaves the manifest unchanged, so the next `plan` reports the half-written files as `update_available` or `modified` and `install` completes them; rollback is `uninstall` plus the previous binary, and a user-edited file is always preserved.

**Platform matrix.** Linux native for the path, conflict, atomicity and shared-root tests; Windows x64 and macOS ARM64 strict cross Clippy only. Portable relative paths and `std::fs::rename`; disposable project fixtures only.

## Tests

**Acceptance demonstration.** "Check generated paths in isolated host fixtures. Preserve unrelated user edits and avoid duplicate registrations." `tests/skills.rs` uses one temp project per host and asserts: each `--host` writes exactly `<root>/postquay/SKILL.md`, `<root>/postquay/agents/openai.yaml`, `<root>/postquay-coordinator/SKILL.md` and `<root>/postquay-coordinator/agents/openai.yaml` with the embedded bytes and digests; `plan` on an empty project writes nothing (a recursive snapshot of the tree is identical, including no `.postquay`); a second `install` reports `unchanged` and rewrites nothing; `install --host codex` then `--host antigravity` keeps one `.agents/skills` entry with both hosts and no duplicate copy; an unrelated `.agents/skills/other/SKILL.md` and `.claude/skills/lld-discipline.md` are untouched; an edited managed file makes `update` refuse `skill_conflict` with the path and write nothing; `uninstall` on that project preserves the edited file while removing the unchanged files and empty directories, and `--force` on `update` overwrites the edit; a pre-existing unmanaged file at a target path is never overwritten without `--force`; a symlinked `.agents` directory pointing outside the project, a symlinked target file, `--project ..`-style escapes and a missing project are refused before any write; a missing or corrupt manifest makes `update` and `uninstall` refuse `skill_unmanaged` and leave every file alone; every output is content-free apart from project-relative paths and digests; `postquay skills install` inside an approved session is `operator_forbidden` (exit 5); unknown `--host` is `unsupported_host`. `tests/cli.rs` covers the exact spellings, `--json` requirement, duplicate flags and exit mapping. Run focused `cargo test --locked`, strict Clippy/build on all three targets and `python3 scripts/verify.py` (which also proves the repository's generated `.agents/skills` adapters are unaffected: they carry the generated marker and are not managed files).

## Risks

`--force` is the only way to overwrite a user edit; without it a conflict must block every write in that run. The manifest is the sole ownership proof, so a deleted manifest must never cause a delete or an overwrite. A shared root must be one entry, or codex and antigravity will drift apart. `plan` must not create `.postquay` or a temp file, or "plan writes nothing" is false. A symlinked or reparse-point root, a Windows path with a trailing dot or space, and a case-variant path must be refused before the first rename. The repository's own `.claude/skills/*.md` workflow files and generated `.agents/skills/*` adapters are never targets: `claude-code` targets the `postquay/` subdirectory only, and an unmanaged target file is a conflict. Nothing may read a credential, a journal or a message.

**Open decisions.**

- **OpenCode root.** Recommended: `.agents/skills` for `--host opencode`, the first path in the docs/agents.md table and the shared root, so one copy serves codex, antigravity and opencode with no duplicate registration; alternative: `.opencode/skills` when that directory already exists, which is more native but duplicates content whenever codex is also installed.
- **Manifest location.** Recommended: `.postquay/skills.json` at the project root, owner-only, outside every host discovery root; alternative: a manifest inside each root, which a host may scan and which splits ownership across roots.
- **Managed-file marker.** Recommended: sidecar manifest only, because a marker inside `SKILL.md` changes the content hosts parse and breaks digest comparison; alternative: a marker line plus the manifest, which survives a deleted manifest but cannot detect a user edit reliably.
- **Diff in `plan`.** Recommended: a bounded unified diff in the `--json` result for managed files only, because docs/agents.md § Operator workflow asks `plan` to show diffs and the file belongs to the operator; alternative: digests plus added/removed line counts only, with the diff printed to stderr, which keeps JSON smaller but hides the change.
- **Uninstall with a user edit.** Recommended: exit 0 with `state:"partial"` and the preserved paths, because docs/agents.md § Operator workflow says to preserve independent edits; alternative: `skill_conflict` (exit 6) for the whole run, which reports the preservation as a failure.
- **Install without `--host`.** Recommended: the roots already present in the project, refusing `host_required` when none exists; alternative: all three roots by default, which writes into a project that may use one host only.
- **Conflict exit code.** Recommended: `skill_conflict` at exit 6, because the target drifted from the recorded manifest like a stale generation and a script can distinguish it from a usage error; alternative: exit 2, which groups a real local conflict with every refused argument.
- **Session refusal.** Recommended: `operator_forbidden` inside an approved agent session, because an agent must not install its own instructions; alternative: allow it, which lets a compromised or injected session rewrite its own skill text.

## Documentation

Update docs/agents.md § Two skills, five hosts with the implemented `skills plan|install|update|uninstall` spellings, the host-to-root map, the manifest, conflict and `--force` rules, the shared-root rule and the `plan`-writes-nothing guarantee; § Operator workflow with the installed-path, conflict and diff behaviour; § Portable command surface with the six codes, exits and the operator-only refusal. Update docs/installation.md § F-061 so skill installation remains separate consent and uninstall removes only owned files. Update docs/system.md § One service on each machine to state that `skills` is a client-only command that opens no daemon and no journal. Update `README.md` and `postquay --help`. Update docs/hld/16-development-backlog.md § F-050 with the acceptance evidence. Record evidence in `docs/sprints/as-built/S09/F-050.md`, state that no migration was added and that native Windows and macOS path acceptance is deferred to F-065 (cross Clippy only). Do not change ledger status here.
