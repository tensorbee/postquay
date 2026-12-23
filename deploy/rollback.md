# Postquay rollback runbook (F-031)

A rollback restores the previous binary and configuration and, if the schema was
migrated, the pre-migration database backup. The server schema is forward-only,
so an older binary refuses a newer schema; never downgrade the schema in place.

## Before an upgrade

1. Record the current binary version, the server `user_version` (the readiness
   line or `postquay serve --config /etc/postquay/server.toml --check-config`
   reports it) and the last successful backup timestamp.
2. Take a consistent backup as described in the backup runbook (F-032): the
   SQLite online backup plus every referenced blob, with the schema version and
   application build in the manifest. Hold the maintenance lease while copying.
3. Keep the previous binary and the previous `/etc/postquay/server.toml`
   outside the Droplet or in a versioned directory on it.

## Rollback sequence

1. Stop the unit and confirm it exited after draining:
   `systemctl stop postquay.service`
   `systemctl is-active --quiet postquay.service || true`
   `journalctl -u postquay.service -n 50 --no-pager`
2. Keep `/var/lib/postquay` untouched. Do not delete `server.lock`, the
   database, `files/`, `stage/` or `maintenance/`.
3. Restore the previous binary to `/usr/local/bin/postquay` and the previous
   `/etc/postquay/server.toml`. Keep the configuration owner `root` and group
   `postquay`, mode `0640`.
4. If the schema was migrated, restore the pre-migration `server.sqlite3` and
   the matching blob set from the backup manifest. An older binary refuses a
   newer schema with `unsupported_schema`; restoring the database backup is the
   only correct downgrade. Never run a migration down.
5. Start the unit:
   `systemctl start postquay.service`
6. Validate the restored state:
   `runuser -u postquay -- /usr/local/bin/postquay serve --config /etc/postquay/server.toml --check-config`
   `curl --fail --silent http://127.0.0.1:8787/livez`
   `curl --fail --silent http://127.0.0.1:8787/readyz`
   Then verify a synthetic sign-in, a channel read and a synthetic message from
   a workstation. Do not claim the rollback complete until all three succeed.
7. Record the rollback reason, the restored schema version, the restored
   binary version and the data gap (messages accepted after the backup
   watermark) in the as-built and the operator log.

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
