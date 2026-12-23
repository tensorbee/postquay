# F-031 working review, pass 1 (DeepSeek self-review)

Reviewed: working tree on `sprint/s05` (uncommitted) for F-031 "DigitalOcean deployment package", owner deepseek, against `.claude/plans/F-031-design.md`, `.claude/plans/S05-design-rulings.md` (S5-O1, S5-R1..R8) and the S05 acceptance catalogue.

Scope: the whole story diff. New `deploy/` package (`Caddyfile.template`, `postquay.service`, `server.toml.template`, `provision.sh`, `pilot-check.sh`, `firewall.nft`, `rollback.md`, `README.md`), new `src/server/check.rs`, read-only inspection helpers in `src/server/fs.rs`, template-parse tests in `src/server/config.rs`, dispatch in `src/server/mod.rs`, CLI routing/help in `src/cli.rs`, diagnostic codes in `src/domain.rs`, new `tests/deploy.rs` and `tests/test_deploy.py`, appended `tests/server.rs` and `tests/cli.rs` cases, and docs updates (`README.md`, `docs/digitalocean.md`, `docs/system.md`, `docs/delivery.md`, `docs/installation.md`).

## Acceptance against the plan

- **Package.** Every planned file exists. `Caddyfile.template` sets automatic TLS, `reverse_proxy 127.0.0.1:8787`, `flush_interval -1`, `dial_timeout 5s`, `read_timeout 0`, `write_timeout 0`, HSTS/no-store/nosniff, a JSON access log to a file with `request>uri` and the authorization/cookie headers deleted, and no request-body cap below 1 MiB (`request_body` left commented). `postquay.service` runs as `postquay` with `UMask=0077`, `StateDirectory=postquay`, `StateDirectoryMode=0700`, `ReadWritePaths=/var/lib/postquay`, `ProtectSystem=strict`, `ProtectHome`, `PrivateTmp`, `NoNewPrivileges`, `RestrictSUIDSGID`, `LockPersonality`, `Restart=on-failure`, `RestartSec=5s`, `TimeoutStopSec=30`, `KillSignal=SIGTERM`. `server.toml.template` carries the exact `[server]`/`[auth]` keys, a top-level `public_origin` before the first table header, a commented `[[organisations]]` block and placeholders only. `firewall.nft` is `inet postquay` default-drop with established/related, loopback, ICMP/ICMPv6, TCP 443, optional TCP 80 and SSH limited to a placeholder CIDR; 8787 is loopback-only.
- **Provisioning and pilot scripts.** `provision.sh` requires `--domain`, `--acme-email`, `--issuer`, `--client-id`, `--org-id`, `--org-name`, `--bootstrap-subject`, `--admin-cidr`, `--binary` and `--yes`; it creates the unprivileged user and owner-only directories, installs the operator-provided binary, renders config/Caddyfile/firewall, runs `caddy validate` and `runuser -u postquay -- ... --check-config` on the rendered files, then installs them and only then enables `postquay.service` and Caddy. It never fetches a binary, embeds a secret, calls the DigitalOcean API or applies the firewall. `pilot-check.sh` is read-only apart from the deliberate unit/Caddy restarts, uses BatchMode SSH, reads no token, and marks restore, the full-disk guard and WebSocket reconnect as manual where not automatable.
- **Diagnostic.** `postquay serve --config PATH --check-config` parses with the same `config::load`, then performs only read-only checks: data directory exists and is owner-only (never created or chmodded), `server.sqlite3` is a regular non-symlink file inspected by reading its 100-byte SQLite header (`application_id` at offset 68, `user_version` at 60, page count at 28, magic at 0), `server.lock` is reported informationally without being acquired, `files/`, `stage/` and `maintenance/` are owner-only if present, and disk headroom is reported against the 70%/85% thresholds. It prints one JSON object `{ok, checks:[{name, ok, code?, detail}]}` and exits 0/1/2. It never binds, locks, migrates, bootstraps, creates anything or prints a readiness line.
- **Refusals.** A relative `data_dir`, a non-loopback listener without opt-in, an unknown key, a blank organisation name, a group/other-readable data directory, a symlinked database and a newer schema are refused with exit 1 or 2 and no side effect; the newer-schema case reopens the database and confirms `user_version` is unchanged.
- **Static safety.** `tests/test_deploy.py` runs `bash -n` on both scripts and `systemd-analyze verify`/`caddy validate` only when installed; it asserts no secret, no `curl | sh`, no DigitalOcean API call, default-drop firewall and SSH restriction.
- **S5-O1.** Automated tests never provision, contact a paid host, resolve a real DNS name, contact a certificate authority or an identity provider, or run `pilot-check.sh`. The live pilot (TLS chain and expiry, private listeners, forced restart, Caddy restart, WebSocket reconnect/catch-up, restore onto a replacement host, full-disk guard) is documented as an operator runbook plus `deploy/pilot-check.sh` and is an external gap, not a defect.
- **No migration or route.** Server schema stays 7 and local schema stays 9; no migration and no server route were added. The diagnostic is a CLI surface on the existing `serve` command.
- **Portability.** `owner_only` and `mode_bits` are `cfg`-gated; the non-Unix path compiles. Cross Clippy passes for `x86_64-pc-windows-gnu` and `aarch64-apple-darwin`.

## Issues found and fixed in this pass

1. **Template top-level key placement.** The first draft put `public_origin` after the `[auth]` table, which TOML assigns to `auth` and `config::parse` refused. Moved `public_origin` above `[server]`; `the_rendered_template_passes_the_real_check_config` now passes.
2. **Provisioning order.** The first draft installed the config and Caddyfile before validating them. Reordered to validate the rendered temp files first, install only after `caddy validate` and `--check-config` succeed, and keep the previous files as `.previous`.
3. **Headroom wording.** `headroom_check` reported "not available on this platform" when the data directory was missing (statvfs fails). It now distinguishes a missing directory from a non-Unix platform, so the detail matches the `data_dir` failure.
4. **Lock detail.** The informational lock detail now reports `0600` plainly and says a wider mode is restricted on start, instead of implying the diagnostic changes it.
5. **WAL note.** A non-empty `server.sqlite3-wal` makes the header-only schema version potentially stale; the database detail now says to stop the service for an authoritative value, and a unit test covers it.

## Checks I ran

- `cargo fmt --check`: clean.
- `cargo clippy --locked --all-targets -- -D warnings`: clean.
- Cross Clippy with the Zig wrappers for `x86_64-pc-windows-gnu` and `aarch64-apple-darwin`: clean.
- `tests/deploy.rs`: 13 passed.
- `tests/test_deploy.py`: 7 passed, 2 skipped (`caddy` and `shellcheck` are not installed here; `systemd-analyze` and `nft` are).
- `tests/server.rs` check-config cases: 7 passed; `tests/cli.rs` check-config cases: 2 passed.
- `src/server/check.rs` unit tests: 8 passed; `src/server/fs.rs` inspection tests: 9 passed; `src/server/config.rs` template tests: 4 passed.
- `python3 scripts/verify.py`: exit 0, 31 Rust test-result groups passed (859 Rust tests), Python `Ran 10 tests ... OK` and `Ran 12 tests ... OK (skipped=3)`.

## Residual gaps (accepted)

- **S5-O1:** the live Droplet pilot was not run; it is operator-only on a separately authorised host and remains an external gap until the operator records `deploy/pilot-check.sh` output and the manual steps.
- **Local tooling:** `caddy` and `shellcheck` are not installed here, so those Python checks are skipped; `systemd-analyze verify` and the static directive checks cover the unit and Caddyfile.
- **F-065:** native macOS and Windows server evidence is deferred; those platforms compile and run the portable unit tests only.
- **Integrator-owned records:** `docs/sprints/as-built/S05/F-031.md`, the ledger status and the sprint review are left to the integrator, per the story rules.

Verdict: clean
