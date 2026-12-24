# S07 sprint review, pass 3 (integrator, final)

Scope: sprint/s07 from s06 to HEAD plus DeepSeek fix passes 1 and 2 (`.claude/reviews/S07-sprint-fixes-1.md`, `S07-sprint-fixes-2.md`).

## Findings from passes 1 and 2

- Pass 1 High 1, Medium 2, Low 3 and Low 4: fixed and checked in pass 2.
- Pass 2 Medium 1, a purged local row blocking a same-name adopt: fixed. `bindings::apply_purged` renames the row in the same transaction to `<name>~purged-<id8>`, falling back to the full local ID on a scoped-name collision. `~` is not a valid short-name character, so creation (`is_valid_short_name`) can never produce or accept the tombstone name; lookups (`is_valid_lookup_name`) accept it for status, queue inspection and detach export. The adopt path still requires a valid short remote name. tests/exit_s07.rs now has the returning laptop bind the new `pilot`, get the new ID, keep its old history under the renamed row and see nothing of the old channel in the new one. docs/removal.md records the rule.

## Compatibility

No migration was added or edited after F-043: server schema 012 and local 12, and the shipped migration files are unchanged in the working tree. The S07 migrations are server 011 and 012 and local 11 and 12, as S7-R1 assigns.

## Exit demonstration

"Archive with a laptop offline, restore once, then purge a test channel and prove the laptop cannot recreate it." tests/exit_s07.rs runs under a disposable Secret Service on this host (not skipped) and passes inside verify.

## Verification

- `python3 scripts/verify.py`: exit 0, 1209 passed, 0 failed.
- Windows x86_64-pc-windows-gnu and macOS aarch64-apple-darwin strict cross Clippy: exit 0.

Residual gaps: F-065 native macOS and Windows acceptance; S5-O1 live pilot and off-host restore (operator runbook); S08 retention; the messages (channel_id, thread_id) index; stale_generation drafts are discard-only. A device that never probes the tombstone keeps the old local name until it does.

Verdict: clean
