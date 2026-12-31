# Postquay rollback runbook (F-031)

A rollback restores the previous binary and configuration and, if the schema was
migrated, the pre-migration database backup. The server schema is forward-only,
so an older binary refuses a newer schema; never downgrade the schema in place.

## Before an upgrade

1. Record the current binary version, the server `user_version` (the readiness
   line or `postquay serve --config /etc/postquay/server.toml --check-config`
   reports it) and the last successful backup timestamp.
2. Take a consistent backup set with F-032 while the server still runs:
   `runuser -u postquay -- /usr/local/bin/postquay backup create --config /etc/postquay/server.toml --output /var/lib/postquay-backups`
   It holds `maintenance/lease-<backup_id>.json` (0600, at most 6 h, renewed
   while it runs), takes the SQLite online backup through a read-only
   connection, copies every referenced blob with its size and SHA-256, exports
   the revocation, audit and deletion records and writes the manifest last. A
   second backup exits 4 `backup_in_progress` while an unexpired lease exists;
   never delete a lease by hand while a backup is running. The set is plaintext
   by default; `--encrypt-to RECIPIENT` is optional and off by default.
3. Keep the previous binary and the previous `/etc/postquay/server.toml`
   outside the Droplet or in a versioned directory on it.

## Rollback sequence

1. Close public ingress before changing the backend. Stop Caddy with
   `systemctl stop caddy` and check from a normal client network that the public
   address no longer serves Postquay. Keep Caddy stopped during the recovery.
   If you use another proxy or a load balancer, disable the Postquay route there
   as well. Then stop the unit and confirm it exited after draining:
   `systemctl stop postquay.service`
   `systemctl is-active postquay.service` should report `inactive`.
   `journalctl -u postquay.service -n 50 --no-pager`
2. Keep `/var/lib/postquay` untouched. Do not delete `server.lock`, the
   database, `files/`, `stage/` or `maintenance/`.
3. Restore the previous binary to `/usr/local/bin/postquay` and the previous
   `/etc/postquay/server.toml`. Keep the configuration owner `root` and group
   `postquay`, mode `0640`.
4. If the schema was migrated, restore the pre-migration backup set, which
   carries the pre-migration `server.sqlite3` and the matching blob set. Stop
   the unit, move `/var/lib/postquay` aside (keep it; never delete it), then
   restore into the now-absent path with the configuration that names it:
   `postquay backup restore --config /etc/postquay/server.toml --set /var/lib/postquay-backups/backup-... --deletions /var/lib/postquay-backups/deletions.jsonl`
   `chown -R postquay:postquay /var/lib/postquay`
   Run the restore as root: it builds the new folder beside the old one, where
   the service account may not write. `--deletions` names the log you exported
   with `backup deletions`, so removed channels stay removed. Only if there is
   no such log, use `--no-independent-deletions` instead; channels purged after
   the backup then come back.
   Restore refuses a non-empty target, verifies the manifest, every stored and
   plaintext digest, the SQLite `application_id`/`user_version`/`integrity_check`
   and the versioned revocation/audit/deletion logs, applies the exported
   revocations, ends sessions and expires interrupted uploads, and only then
   renames the verified tree into place; it never binds. An encrypted set needs
   `--decrypt-with IDENTITY` and the operator's external tool, and a missing or
   mismatched revocation log refuses the restore rather than serving unverified
   access history. An older binary refuses a newer schema with
   `unsupported_schema`; restoring the database backup is the only correct
   downgrade. Never run a migration down.
   People, computers, keys, passwords and passkeys return as they were when the
   backup was made. List those removed since then, and remove them again after
   step 5 before you let anybody else reach the server.
   Every computer used after the backup has to be connected again: the restored
   server does not know its newer sign-in. Everybody makes a link in the web app
   under Computers; for somebody who cannot sign in, use
   `postquay server reset NAME`. Then `postquay connect LINK` on the computer.
   Script keys go on working. Messages that were not sent yet are set aside on
   each computer; its user sends or discards them with `postquay queue`. Tell
   people before you start the server.
5. Start the unit on its loopback listener with public ingress still closed:
   `systemctl start postquay.service`
6. Validate the restored state from the recovery host:
   `runuser -u postquay -- /usr/local/bin/postquay serve --config /etc/postquay/server.toml --check-config`
   `curl --fail --silent http://127.0.0.1:8787/livez`
   `curl --fail --silent http://127.0.0.1:8787/readyz`
   Review the restored accounts, devices and script keys against your change
   records and reapply every intervening removal and revocation while ingress
   remains closed. Use the local server administration commands for those
   changes. Use a restricted administration connection to check a synthetic
   sign-in, channel read and message. Check any revoked access that was
   restored before reopening traffic.
7. Start Caddy with `systemctl start caddy` and re-enable the Postquay route
   if an external proxy or load balancer was fenced. Check readiness through
   the public hostname from an authorised workstation. If it fails, close
   ingress again and investigate.
8. Record the rollback reason, the restored schema version, the restored
   binary version and the data gap (messages accepted after the backup
   watermark) in the as-built and the operator log.

## Replacement host (F-032 drill)

The same restore is the lost-Droplet drill on a separately authorised
replacement host. Copy the newest completed backup set (the directory carrying
`manifest.json`) and the newest exported deletion log to the replacement host. Write `/etc/postquay/server.toml` with owner `root`, group
`postquay` and mode `0640`, so that the service can read it. It names an absent
or empty `data_dir`. Then run
`postquay backup restore --config /etc/postquay/server.toml --set <set> --deletions <log>`
as root, then `chown -R postquay:postquay` on the `data_dir`. People, computers,
keys, passwords and passkeys return as they were when the backup was made: list
those removed since then and remove them again before you let anybody else reach
the server. Keep the replacement host's public routes closed as described in
steps 1 and 5–7. Every computer used after the backup has to be connected again,
and work that was not sent yet waits in `postquay queue`. Start the unit on
loopback, run `--check-config`, verify `/livez` and
`/readyz`, then a synthetic sign-in, the message and attachment digests, the
refused revoked device and disabled membership, and `recovery_ms` from the
restore output. Run `deploy/pilot-check.sh --restore-host` and record the
recovery time, the data gap and the restored schema and build. Fence the old
instance before moving DNS or the reserved IP. The live drill is operator-run
and is an external gap in the sprint review, not a defect (S5-O1).

## Failure and recovery

- If the unit does not start, read `journalctl -u postquay.service` and run the
  diagnostic before changing anything else. A `data_dir_locked` failure means
  another process still holds `server.lock`; stop it rather than deleting the
  lock file.
- If the restored database is newer than the binary, restore the matching
  backup instead of forcing the version.
- If a blob is missing, restore it from the backup manifest; never re-create a
  reference to bytes that do not exist.
- The firewall is unchanged by a rollback. If SSH was lost after applying
  `firewall.nft`, use the DigitalOcean console recovery and correct the
  `admin_v4` set before reconnecting.
