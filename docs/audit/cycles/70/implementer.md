# Cycle 70 implementer follow-up

Remediation started from `5ed02f2`. The independent clean-round count is 0 of 2.

- Local journal schema 30 records the confirmed prefix of each selected shared task feed. An offline reader stops at an unconfirmed interval and receives a restart position. Both HTML guides explain what the device can recover while offline.
- The same schema records a startup claim recovery epoch. The daemon takes indexed pages after readiness, rotating across channels and leaving work for a saturated profile in the journal. Work recorded during the current boot is excluded. The epoch stays in the writer connection until a lease or effect uses it, so an idle restart preserves the rollback fingerprint. The earlier startup expiry scan remains synchronous.
- The browser review queue seeks by its authorised participant roles and merges their bounded pages. A browser with two participants sees one row per review. Continued terminal pages seek past their cursor. Sparse terminal pages can still scan unrelated rows after that cursor.
- A deterministic browser-session unit fixture captures the authenticated session, then tests the writer's rechecks after the proof ages or the session is revoked. The timed loopback cases remain smoke checks for the routes.

The first full gate found a rollback regression when idle startup wrote the recovery epoch. The S11 installer and rollback scenario passed after the correction. The first run also found migration fixtures with the previous table count and snapshot fixtures that still requested the now-current schema. The migration assertions account for the new table, and the snapshot tests derive a greater schema from the disposable journal.

The corrected Linux gate exited successfully. It covered 1,777 Rust unit tests, all 77 integration targets, including the operational drill and all 33 self-update tests, 94 web tests and embedded asset parity. One uncertain-send fixture timed out in the parallel lane and passed on an isolated retry. The gate skipped the optional reboot test, which then passed separately in a networkless QEMU guest. Windows cross-Clippy and all 57 CLI and terminal walkthrough steps passed. Chromium and axe passed both full HTML guides at desktop and mobile widths. The shared queue passed keyboard refresh and paging. Native macOS and Windows runs and live deployment remain unverified.
