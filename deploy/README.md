# Postquay deployment package (F-031)

This directory is the reproducible deployment package for one Linux Droplet.
It is a set of reviewed templates and scripts; **nothing here provisions,
starts, or contacts a paid host, a real domain or a certificate authority by
itself.** The live pilot is run by an operator against a
host they have separately authorised, and the automated test suite never runs
the pilot script (S5-O1).

## Contents

| File | Purpose |
|---|---|
| `Caddyfile.template` | Automatic TLS, streaming reverse proxy, HSTS/no-store headers, JSON access logs without bodies, URIs or headers |
| `postquay.service` | Hardened systemd unit for the unprivileged `postquay` user |
| `server.toml.template` | The exact `[server]` and `[auth]` keys, placeholders only. People are added with `postquay server setup` and the web app |
| `provision.sh` | Idempotent provisioning: user, directories, binary, rendered config, unit, `--check-config`, then enable |
| `pilot-check.sh` | Read-only operator checks for TLS, listeners, restart, WebSocket route and a restored host |
| `firewall.nft` | Default-drop nftables policy; SSH only from the operator CIDR; 8787 loopback-only |
| `rollback.md` | Forward-only rollback: restore the previous binary/config and, if migrated, the database backup |
| `README.md` | This pilot runbook |

## What is local and what is operator-only

Validated locally by the automated suite (Linux; macOS and Windows compile and
run the portable unit tests):

- `server.toml.template` parsed by the real configuration parser after
  placeholder substitution.
- `postquay serve --config PATH --check-config` accepts a valid configuration
  and refuses a relative `data_dir`, a non-loopback listener without opt-in, an
  unknown key, a blank organisation name, a group-readable data directory, a
  symlinked database and a newer schema, without binding, creating the lock,
  creating the data directory or migrating.
- Static checks on every template and script: required Caddy directives, systemd
  hardening directives, firewall default drop and SSH restriction, script
  safety (`set -euo pipefail`, `--yes`, no secret, no `curl | sh`, no
  DigitalOcean API call).
- `bash -n` for both scripts, `shellcheck` when installed, `systemd-analyze
  verify` and `caddy validate` when those binaries are installed, otherwise the
  required-directive checks.

Operator-only on a separately authorised host (recorded as an external gap in
the sprint review, not a defect):

- TLS chain and expiry.
- Private listeners: 443 public through Caddy, 8787 loopback-only.
- A forced systemd restart and recovery.
- A Caddy restart and recovery.
- A real WebSocket reconnect and catch-up with a signed-in client.
- A restore onto a replacement host (F-032 drill).
- The full-disk guard.

## Pilot runbook

### 1. Prerequisites

- A Linux LTS Droplet the operator has separately authorised, with DNS for the
  chosen name pointed at it. Never put a real hostname in this repository; the
  templates use placeholders.
- The operator-provided `postquay` binary, built for Linux from the reviewed
  commit.
- Caddy installed from the operator's package source, plus `nftables`,
  `curl` and `iproute2` for the loopback readiness check.
- A key-based SSH administration path and console recovery available before the
  firewall is applied.

### 2. Provision

Copy the `deploy/` directory and the Linux Postquay executable to the server
host. From the parent of the copied `deploy/` directory, run as root:

```console
deploy/provision.sh \
  --domain comms.example.invalid \
  --acme-email ops@example.invalid \
  --admin-cidr 203.0.113.0/24 \
  --binary /root/postquay \
  --yes
```

| Option | Value to supply |
|---|---|
| `--domain` | The server's DNS hostname, without `https://`. The script uses it for Caddy and the HTTPS origin in generated links. |
| `--acme-email` | The email address used for certificate registration. |
| `--admin-cidr` | The source IPv4 network allowed to reach SSH when the firewall is applied. |
| `--binary` | The path to the executable you copied to the server. |
| `--yes` | Confirms the script should provision without prompting. |

The script creates the `postquay` user, `/var/lib/postquay` (0700) and
`/etc/postquay`, installs the binary and rendered configuration, installs and
reloads the unit, runs `caddy validate`, and runs
`postquay serve --config /etc/postquay/server.toml --check-config` as the
service user. After those checks pass, it enables and restarts
`postquay.service`. It starts or reloads Caddy after verifying that the
Postquay service process answers on loopback. The operator applies the firewall
separately and supplies the binary and credentials.

You can run it again, for example with a new binary or another `--admin-cidr`.
Before you run it with a new binary, follow [Before an upgrade](rollback.md#before-an-upgrade).
The new version may change the database when it starts, and the old version
cannot read it after that. A backup is then the only way back.
It then replaces the binary, the Caddyfile, the unit and the firewall file. It
keeps `/etc/postquay/server.toml` with every setting in it, such as a legal
hold, and stops if the address there is not the one of `--domain`. Only
`--replace-config` writes that file again from the template; the file before
stays next to it as `server.toml.previous`.

Then set up the server. It asks for your organisation's name and your own, and
prints the link that connects your first computer:

```console
runuser -u postquay -- postquay server setup
```

Every `postquay server` command runs as the `postquay` user in the same way.

### 3. DNS, TLS and firewall

1. Confirm DNS resolves to the Droplet from an external network.
2. Confirm Caddy obtained a certificate: `journalctl -u caddy -n 50`.
3. Review `/etc/postquay/firewall.nft` and apply it:
   `nft -f /etc/postquay/firewall.nft`. This lasts until the next reboot. Once
   you have checked from a second session that SSH still works, keep it:

   ```console
   echo 'include "/etc/postquay/firewall.nft"' >> /etc/nftables.conf
   systemctl enable nftables
   ```
4. Apply the DigitalOcean Cloud Firewall in the console: allow TCP 443 (and
   optional 80), restrict SSH to the operator CIDR, deny everything else.
5. Keep console recovery available in case a wrong CIDR locks out SSH.

### 4. Verify the server locally and remotely

On the host:

```console
runuser -u postquay -- postquay serve --config /etc/postquay/server.toml --check-config
curl --fail --silent http://127.0.0.1:8787/livez
curl --fail --silent http://127.0.0.1:8787/readyz
ss -ltn | grep 8787
```

`8787` must appear only on `127.0.0.1` (or `[::1]`). From a workstation:

```console
deploy/pilot-check.sh --domain comms.example.invalid --host root@203.0.113.10
```

The `/livez` URL checks whether the server process is running. The `/readyz`
URL checks whether it is ready to accept work. Both URLs above use the server
host's loopback interface. In the workstation command, `--domain` selects the
HTTPS hostname to check and `--host` gives the SSH login for the host checks.
Replace both example values.

The script prints `PASS`, `FAIL` and `MANUAL` lines and a final record. It
never reads a token, invitation code or key. Copy the record into the operator
log.

### 5. Exercise the pilot

Use synthetic data only:

1. Invite two test people with `postquay server invite` and connect two
   workstations with `postquay connect`.
2. Create a channel and send a synthetic message.
3. Upload and download a 150 MiB synthetic file; confirm the size and SHA-256.
4. Drop the network during an upload and confirm the client resumes from the
   durable offset.
5. Drop the client link and confirm the WebSocket reconnects and catch-up
   reaches lag 0 (`postquay sync status`).
6. Restart the unit (`systemctl restart postquay.service`) and confirm
   `/livez`, `/readyz` and a synthetic message.
7. Restart Caddy and repeat the liveness check.
8. Run the backup/restore drill from F-032 onto a replacement host, then rerun
   `deploy/pilot-check.sh --restore-host root@203.0.113.20`:
   `runuser -u postquay -- /usr/local/bin/postquay backup create --config /etc/postquay/server.toml --output /var/lib/postquay-backups`
   writes one `backup-<UTC timestamp>-<uuid>/` set (manifest, `server.sqlite3`,
   `files/<channel>/<blob>`, `revocations.jsonl`, `audit.jsonl`,
   `deletions.jsonl`, `checksums.sha256`) while the server keeps running.
   `--output` must be a local, owner-only directory on the server host (0700,
   for example `/var/lib/postquay-backups`); copy the completed set off-host
   afterwards, so the plaintext staging never touches the off-host destination.
   A recorded failure removes its own partial set; a directory without
   `manifest.json` is incomplete, restore refuses it, and it may be deleted.
   Export the deletion log too, after every purge, and copy it off-host:
   `runuser -u postquay -- /usr/local/bin/postquay backup deletions --config /etc/postquay/server.toml --out /var/lib/postquay-backups/deletions.jsonl`
   Copy the set and the log to the replacement host, then on that host with its own
   `/etc/postquay/server.toml` naming an absent or empty `data_dir`:
   `postquay backup restore --config /etc/postquay/server.toml --set /var/lib/postquay-backups/backup-... --deletions /var/lib/postquay-backups/deletions.jsonl`
   `chown -R postquay:postquay /var/lib/postquay`
   Run the restore as root: it builds the new folder beside the old one, where
   the service account may not write. `--deletions` names the log you exported
   with `backup deletions`, so removed channels stay removed. Only if there is
   no such log, use `--no-independent-deletions` instead; channels purged after
   the backup then come back.
   The restore verifies every digest and the SQLite integrity, applies the
   exported revocations, ends sessions and expires interrupted uploads before
   it renames the tree into place; it never binds. **People, computers, keys,
   passwords and passkeys return as they were when the backup was made. List
   those removed since then and remove them again before you let anybody else
   reach the server.** Start the unit and verify a
   synthetic sign-in, the message and attachment digests, the refused revoked
   device and disabled membership, and the `recovery_ms` the command printed.
   Record the measured recovery time and the data gap. Sets are plaintext by
   default; `--encrypt-to RECIPIENT` is optional and needs the operator's
   `age` tool, and an encrypted set restores only with
   `--decrypt-with IDENTITY`. No key material belongs on the Droplet or in the
   repository.
   **After a restore with a data gap, existing devices are ahead of the
   restored server.** Each device notices this at its next contact, sets its
   unsent work aside for its user to send again or discard (`postquay queue`)
   and reads the channel again from the restored server.
   **Every computer used after the backup must be connected again.** A running
   service renews its sign-in about every 15 minutes, and the restored server
   does not know the newer one. Everybody signs in to the web app and makes a
   link under Computers; for somebody who cannot sign in, use
   `postquay server reset NAME`. `postquay connect LINK` on the computer keeps
   its unsent work. Script keys go on working. Plan time for this, and include
   it in the drill. Before you start the restored server, stop the old one for good, and
   keep the per-channel heads of the restore report (`channel_heads`, IDs and
   `head_seq` only): they show how much is missing.
9. Record TLS chain and expiry, private listeners, restart, WebSocket reconnect
   and restore results.

### 6. Full-disk guard (F-029/F-030, carried into the pilot)

The server reports disk headroom on `POST /v1/channels/{id}/uploads`:

- At **70% used** it logs an alert and still accepts a reservation.
- At **85% used** it refuses a new bulk reservation with 503
  `insufficient_storage`.

Exercise this on a **disposable** host, never on the live pilot host with real
data:

1. Fill the filesystem until `statvfs` reports at least 85% used.
2. Reserve an upload and confirm 503 `insufficient_storage`.
3. Confirm an existing channel read, a sign-in and a control write still work.
4. Free space and confirm a new reservation succeeds.
5. Record the observed percentages and the response.

`serve --check-config` reports the same thresholds without failing the
diagnostic: a disk at or above 85% is reported in the `disk_headroom` detail
with the `insufficient_storage` consequence, so the operator can free space
before the pilot.

### 7. Maintenance lease directory (F-030, F-032)

`/var/lib/postquay/maintenance/` (0700) holds:

- `lease-<id>.json` — 0600, `{backup_id, owner_process, kind:"backup",
  created_at, expires_at}`, with an `expires_at` at most 6 hours after
  creation. `postquay backup create` renews it while running and removes it on
  success or a recorded failure; a second backup exits 4 `backup_in_progress`
  while an unexpired lease exists.
- `sweep.json` — a content-free checkpoint with counts and a timestamp.

An unexpired lease blocks blob reclamation but not stage cleanup. The sweep
re-reads the leases immediately before unlinking a blob, so a lease acquired
after its plan still preserves the file. An expired or
malformed lease is ignored and logged by lease ID only. A crashed backup stops
blocking reclamation once its lease expires. Do not delete a lease by hand
while a backup is running.

### 8. Rollback

Follow `rollback.md`. Stop the unit, keep the data directory, restore the
previous binary and configuration, restore the pre-migration database backup if
the schema changed, start the unit, run `--check-config`, verify `/livez`, a
synthetic sign-in and a synthetic message. Never downgrade the schema in place.

## Security notes

- The configuration file holds no secret. The server stores only
  hashes of its links, keys and tokens.
- An invite link works once and expires. Send it privately. Never pass a token or
  script key on the command line; `postquay connect --key-stdin` reads it from
  standard input.
- The service writes only `/var/lib/postquay`; `/etc/postquay` is read-only to
  it. The unit runs unprivileged with `NoNewPrivileges`, `ProtectSystem=strict`,
  `ProtectHome` and `PrivateTmp`.
- Join links carry a one-time code in the path. With a different proxy or a CDN,
  keep `/join/` addresses out of its logs too.
- Caddy's access and error logs delete the request URI and request headers; the server logs
  only the method, matched route template, status and latency. File names never
  appear in URLs because routes use opaque IDs.
- The diagnostic reads the database header without opening it, so it creates no
  lock, no WAL sidecar and no readiness line. Stop the service before relying on
  the reported schema version if the WAL has uncheckpointed migrations.
- Automated tests never contact this host, a paid host or a real domain. The
  live pilot remains an external gap in the sprint
  review until the operator records the `pilot-check.sh` output and the manual
  steps.

## Run the binary or Compose locally

Choose one machine to host the shared server. Use either the Postquay
executable on that machine or the Compose container. Both serve the same web
app and store server data in SQLite. Each agent workstation installs the
Postquay CLI and connects with the one-use link issued by this server.

### Option A — Run the binary on the server host

Install the executable first. On the server machine, run the guided first
start:

```console
postquay serve --init
```

The default listener is loopback. A first start writes an owner-only server configuration and starts the SQLite server. The terminal displays the setup link when an organisation is needed. Open the link and create the first operator. On an unattended first start, supply both names to create the organisation and issue the first one-use join link directly to the caller.

```console
postquay serve --init --config /path/to/server.toml --data-dir /path/to/postquay-data --organisation "Example Engineering" --name "Operator"
```

| Option | Meaning |
|---|---|
| `--init` | Creates the first configuration if it is missing and starts the server. |
| `--config` | Path on the server host for `server.toml`. Use the same path for later starts and config checks. |
| `--data-dir` | Absolute path on the server host for SQLite and other server state. Preserve it across restarts. |
| `--organisation`, `--name` | Names for the organisation and first operator. Supplying both creates the first operator join link from the terminal. |
| `--listen` | Local IP and port the server listens on. The default is `127.0.0.1:8787`. |
| `--address` | The origin used in browser and join links. Set it to the HTTPS address workstations will use, with DNS and a reverse proxy configured for it. |

Keep the one-use link with the person setting up the server. Reruns preserve
the existing configuration and organisation. To change settings later, stop
the server, edit the file and validate it with
`postquay serve --config /path/to/server.toml --check-config`. For
administration commands with a custom config, set `POSTQUAY_SERVER_CONFIG`
to the same path.

### Option B — Run Compose on the server host

From the repository root on the server host, run:

```console
docker compose -f deploy/docker-compose.yml up --build -d
docker compose -f deploy/docker-compose.yml exec postquay postquay server setup --organisation "Example Engineering" --name "Operator" --address http://localhost:8787
```

`-f` selects the Compose file, `--build` builds the image before starting it,
and `-d` leaves it running in the background. `exec postquay` runs the setup
command inside the running Compose service named `postquay`. The
`http://localhost:8787` example is for a browser on the server host. For
other computers, configure HTTPS at the reverse proxy and replace
`--address` with that HTTPS origin before creating links.

The image builds the locked binary for the platform used by Docker. Compose
publishes the container's listener on host loopback and mounts one named
data volume at `/var/lib/postquay`. Keep the volume when replacing the
container. Back up through the embedded SQLite backup command and preserve
the independent deletion and revocation logs separately.

### Connect the workstations

After the first operator is set up, issue a one-use join link for each
recipient. On each agent workstation, open the link in the browser to set up
sign-in, then run `postquay connect` with the entire link. The hostname in
the link is your server's HTTPS address, and the code authorises the
workstation connection. Continue with the
[workstation and agent setup](../docs/guide/multi-repo-fleet-playbook.html#workstation-setup).
