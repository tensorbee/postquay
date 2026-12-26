# F-053 working review, pass 2 (Claude, coordinator microscope)

Reviewed: the uncommitted F-053 working diff on `sprint/s10` over bf32d70 (`src/legacy/{mod,protocol,share,inventory}.rs`, `tests/legacy_inventory.rs`, `docs/legacy-protocol.md`, edits to `src/cli.rs`, `src/domain.rs`, `src/main.rs`, `tests/cli.rs` and docs). Checked against `.claude/plans/F-053-design.md`, S10-O1, S10-R1, S10-R2, S10-R3 and S10-R7.

Confirmed in code:

- Every read uses `OpenOptions::new().read(true)` with no create or truncate; nothing is locked, renamed or written in the share. `read_file` refuses non-regular files and anything over its limit before reading; hashing is chunked.
- Symlinks and reparse points are refused at the root, role, message and file levels with a `symlink_refused` problem.
- Missing or non-directory shares, invalid `channel.json`, unknown protocol versions (`legacy_channel_invalid` with `supported:[1]`) and a mismatched `--channel-id` are refused; problems are listed with exit 0.
- Output carries IDs, counts, sizes, digests, role names and share-relative paths only; no body, subject or attachment name.
- No migration; server and local migrations unchanged.

Low, deferred to the S10 sprint review: `share::list_dir` (`src/legacy/share.rs:86-95`) silently skips entries whose names are not UTF-8, so a message directory with such a name is missing from the counts with no problem reported. The inventory should report it as a problem.

Evidence: `python3 scripts/verify.py` rc 0 with 1459 passed and 0 failed; Windows and macOS strict cross Clippy rc 0.

Verdict: clean
