# F-031 working review, pass 2 (Claude microscope)

Reviewed: working tree on `sprint/s05` over 9b3479d (DeepSeek pass 1). It covers `deploy/` (Caddyfile.template, postquay.service, server.toml.template, firewall.nft, provision.sh, pilot-check.sh, rollback.md, README.md), `src/server/check.rs`, the `src/server/config.rs`, `src/server/fs.rs`, `src/server/mod.rs` and `src/cli.rs` changes, `tests/deploy.rs`, `tests/test_deploy.py`, `tests/cli.rs`, `tests/server.rs` and the docs.

Scope: checked against `.claude/plans/F-031-design.md` and operator decision S5-O1 (runbook only). Areas covered:
- the safety of each deploy artifact;
- how `provision.sh` handles its inputs;
- whether `--check-config` is truly read-only;
- whether the runbook is honest about what was not verified here.

## What holds

- **S5-O1 (runbook only):** no script or test contacts DigitalOcean, a real domain, a certificate authority or an identity provider. `provision.sh`:
  - downloads nothing and applies no firewall;
  - requires root and `--yes`;
  - validates every input before rendering, refusing quotes, backslashes and control characters in TOML values and constraining the domain, email, CIDR and UUID;
  - renders into temp files and runs `caddy validate` plus the real `serve --check-config` as the service user;
  - only then installs the files, keeping `.previous` copies, and refuses to overwrite an unrelated unit.
- **Read-only config check:** `serve --check-config` reads only the 100-byte SQLite header. It never creates the data directory, takes the lock, binds or migrates. Tests cover a relative `data_dir`, a non-loopback listener, an unknown key, a group-readable directory, a symlinked database and a newer schema.
- **systemd unit:** it runs as an unprivileged user with `ProtectSystem=strict`, `ProtectHome`, `NoNewPrivileges`, `UMask=0077` and a 0700 `StateDirectory`.
- **Firewall:** the input policy defaults to drop. SSH is allowed only from the operator CIDR, 443 and 80 are public, and the 8787 listener stays loopback-only.
- **Caddy:**
  - streams both ways (`flush_interval -1`, no read or write timeout for a 150 MiB transfer);
  - keeps the admin API local;
  - deletes the request URI, Authorization and Cookie from access logs, which are 0600.
- **Pilot check and runbook:**
  - The automated pilot checks are TLS, `/livez`, internal `/readyz`, the listeners, the unit and Caddy restarts, the WebSocket upgrade, the schema version and the optional restore host.
  - A signed-in WebSocket reconnect and the full-disk guard on a disposable host are printed as MANUAL.
  - `docs/digitalocean.md` records the live pilot as an external gap and claims none of it as verified.

## Notes (no change requested)

- **`/readyz` is public:** Caddy proxies it as well. Its body carries only a status word, so nothing leaks.
- **Redundant firewall rule:** the explicit loopback rule for 8787 duplicates `iif lo accept`. It is harmless.
- **Enable order:** `provision.sh` enables the service and Caddy before the operator applies the reviewed firewall. The server binds loopback only, and the runbook orders the firewall step next.

## Checks

- `python3 scripts/verify.py`: exit 0, 859 passed, 0 failed.
- Strict Clippy, `x86_64-pc-windows-gnu` and `aarch64-apple-darwin` with the Zig wrappers: pass.
- `caddy` and `shellcheck` are not installed here, so their checks fall back to static directive checks.

External gap (S5-O1): the live Droplet pilot is not run here and remains for the operator to run with `deploy/pilot-check.sh`.

Verdict: clean
