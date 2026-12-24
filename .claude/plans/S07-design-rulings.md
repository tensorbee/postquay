# S07 design rulings (coordinator)

Reviewed: `.claude/plans/F-039-design.md` to `F-043-design.md` (DeepSeek design pass), against `.claude/scratch/S07-design-brief.md`, docs/removal.md, docs/retention.md and all earlier rulings. The plans are approved with the rulings below. Where a ruling and a plan differ, the ruling wins; plans are not edited, so read every plan together with these rulings.

## Migrations

- **S7-R1. Migration ownership.** Each story owns these migrations, and no other story adds one:
  - F-039: local 11.
  - F-040: server 011.
  - F-041: server 012.
  - F-042: local 12.
  - F-043: none.

  Server 013 and local 13 stay unused.

## Accepted recommendations

- **S7-R2. Accepted as recommended.** The open decisions not listed below are accepted, using the numbering of DeepSeek's consolidated table:
  - routes: 1 (route shape follows docs/digitalocean.md, and the conflict with the brief is recorded), 3 (`stale_preview` reasons) and 5 (normal hint, no new frame);
  - archive and preview: 6 (claims are not revoked on archive; renew, new claims and effect record or resolve are refused while the channel is not open) and 7 (`backup_expiry_known:false`);
  - purge: 8 (phrase `ARCHIVE|RESTORE|PURGE <name> <id8>`, compared exactly), 9 (global `[lifecycle]` config, all off by default), 10 (approval route), 11 (wait in `draining`), 12 (purge advances the generation), 13 (a failed job resumes at server start), 14 (channel row deleted, independent records kept), 15 (`purge_blocked` with a reason) and 16 (download-stream count, OS handles reported unobservable);
  - local and restore: 17 (`sync_quarantine` in local 12), 18 (tombstones in 012), 19 (refuse `deletions_unavailable` without an independent log), 20 (`deletions_available:true` after S07), 22 (quarantine disposition) and 23 (delete local events above the restored head);
  - account leave and detach: 24, 26, 27, 28, 29, 30 and 31;
  - CLI and terminal: 32, 33, 35, 36 and 38.

## Changed decisions

- **S7-R3. Recent sign-in (decision 2).** Accepted: `refresh_credentials.authenticated_at` is set only at OIDC exchange and copied on refresh. Lifecycle preview and action routes require it within 600 s of the injected server clock; otherwise they answer 401 `reauth_required` (exit 5). Existing credentials read `''` and must sign in again.
- **S7-R4. Coordinator on archive and restore (decision 4).** Accepted: archive ends every active role lease and keeps the holder and revision. Restore clears the holder to vacant with revision + 1, creates no lease, and appends the F-034 `coordinator_changed` notices, so members see the vacancy. Nothing reinstates a coordinator automatically.
- **S7-R5. Account leave and outside effects (decision 25 amended).** Account leave unassigns work and duties, clears a held role to vacant, revokes claims, ends sessions and retires agents and names, as recommended. Like F-037, it first refuses with 409 `effect_uncertain` (exit 6) while any of the account's agents' work has an uncertain or in-progress outside effect. It also keeps the existing `last_admin` exit mapping in src/domain.rs and does not change it.
- **S7-R6. A bare 404 never proves purge (decision 21 amended).** The uniform 404 also answers a revoked membership, so a confirmed 404 alone cannot distinguish purge from revocation.
  - **Proof of purge:** only a tombstone read from `GET /v1/channels/{channel_id}/tombstone` proves a purge. The route answers active organisation members with IDs, generation and timestamps only.
  - **A 404 without a tombstone:** the device marks the channel `membership_revoked` (the existing barrier). It stops syncing, holds its unsent rows, and performs no destructive cleanup.
  - **Never proof:** 401, 403, 5xx, a timeout or a missing response never proves anything.
- **S7-R7. Local handling of a confirmed purge (plan F-042 changed).** docs/removal.md step 8 says to quarantine unsent material for authorised disposition and to apply the agreed local retention policy. S08 owns retention policy, so in S07 a tombstone does not delete local history automatically. Instead, in one journal transaction the daemon:
  - stops the channel;
  - deletes its bindings;
  - suppresses its notifications;
  - sets `observed_state='purged'`;
  - moves every queued, uncertain and held row into `sync_quarantine` with reason `channel_purged`, keeping spool and `upload_progress` (add `channel_purged` to the reason CHECK).

  Local history stays readable but stopped. The operator removes it explicitly with the F-039 cache removal, which is allowed for a purged channel once its quarantine is settled. A purged channel can never be restarted or reattached: `channel_purged` (exit 3).
- **S7-R8. Check before replay.** On daemon start, reconnect and re-login, the per-channel check runs before any queue replay: the generation or tombstone check, and F-042's regression check. This follows docs/removal.md step 8: "a returning device checks membership and generation **before** replaying work". A queued row is never published to a channel that is archived, purging, purged or regressed.
- **S7-R9. Purged phase.** The F-041 job deletes the `channel_lifecycle` row together with the channel row. The tombstone is the durable record, so `purged` is never stored. F-042's startup reconciliation runs the same F-041 deletion routine and ends the same way. Keep `purged` out of the CHECK, or document it as unused; do not write it.
- **S7-R10. Independent deletion log (plan F-042 extended).** The plan accepts `--deletions PATH` but gives no way to produce that file. F-042 adds `postquay backup deletions --config PATH --out FILE`, which writes the versioned tombstone log from the server database on a read connection, at mode 0600. The runbook tells the operator to copy it off-host separately after every purge.
- **S7-R11. Exit-demonstration and long-window tests use fixtures, not clocks (decision 37 changed).** The crate is a binary with no library target, so integration tests cannot run the server in-process under `#[cfg(test)]`. Tests that need time to pass do so in one of two ways:
  - **Fixture edit:** stop the server and edit its SQLite database, moving `restore_deadline` or `authenticated_at` into the past. This is the existing fixture pattern in tests/queue.rs and tests/server_*.rs.
  - **Unit tests:** use `FixedClock` inside the binary.

  No production clock override, environment variable or hidden flag is added (R1).
- **S7-R12. Terminal keys (decision 34 changed).** `R` already means re-read in every live view, so it cannot also mean restore. Live `Y` opens the lifecycle screen. Inside it:
  - `A` previews archive;
  - `O` (reopen) previews restore;
  - `P` previews purge;
  - `R` stays re-read.

  Each action needs its server phrase, so no single key changes state. `L` is the persistent detach. The demo is unchanged. The implementer checks for collisions against the current live key map in src/tui.rs.

## Delivery

Serial: F-039, F-040, F-041, F-042, F-043. Each story follows the S06 pattern:
1. DeepSeek implementation pass 1, with its own working review.
2. Integrator microscope, pass 2.
3. A DeepSeek fix pass if needed.
4. Integrator final pass.

The integrator writes every `docs/sprints/as-built/S07/` note. F-043 owns the sprint exit demonstration test.
