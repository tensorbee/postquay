# F-050 working review, pass 2 (Claude, coordinator microscope)

Reviewed: the uncommitted F-050 working diff on `sprint/s09` over fc0d612 (`src/skills.rs`, `tests/skills.rs`, edits to `src/cli.rs`, `src/domain.rs`, `src/main.rs`, `tests/cli.rs` and docs). Checked against `.claude/plans/F-050-design.md`, S9-R2, S9-R4 and S9-R8.

Checks traced in code:

- Containment: `canonical_project` refuses `..` and non-directories; `safe_path` and `ensure_dir` refuse symlinks, non-directory intermediates and anything whose canonical path leaves the project root; `read_target` refuses symlinks and directories.
- Writes: `atomic_write` uses a `create_new` temp file in the target directory and `fs::rename`; stale temps are cleaned under the manifest lock; `preflight` validates every target before `.postquay` is created.
- Preserving user edits: `inspect_root` classifies by bundled, recorded and on-disk digests; `install` and `update` refuse `modified` (and `install` refuses `unmanaged`) with `skill_conflict` unless `--force`; `uninstall` removes only files whose digest still equals the manifest and reports the rest as preserved.
- No duplicate registration: the shared `.agents/skills` root is one manifest entry whose `hosts` list is deduplicated; uninstalling one host from a shared root keeps the files while another host remains.
- Session refusal: `skills` commands are refused inside an agent session.
- S9-R4: every test uses a temp project and cwd; the repository's pre-existing `.agents/skills` development skills (dated 2026-12-20) are unchanged, and no `.postquay`, `.omp` or Postquay skill appeared in the repository.
- No migration (S9-R1); no hooks or content in logs (S9-R8).

Accepted deviations: a first install interrupted before the manifest is written leaves unmanaged files that `install --force` adopts; the plan diff shows the operator's own skill-file bytes locally; a check-then-rename path race remains without an `openat` write path, matching the file-pool discipline.

Evidence:

- `python3 scripts/verify.py`: rc 0, 1388 passed, 0 failed.
- Windows `x86_64-pc-windows-gnu` and macOS `aarch64-apple-darwin` strict cross Clippy: rc 0 and rc 0.

Platform limits: native macOS and Windows path and permission acceptance remains F-065.

Verdict: clean
