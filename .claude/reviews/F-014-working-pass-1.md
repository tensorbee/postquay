# F-014 working review, pass 1

Reviewed the new preference file, systemd registration, CLI routing, tests and updated docs over ae16c5d. Manual stop and global pause persist separately. The unit uses the correct login entry. Installation tests use an isolated configuration.

High, src/service.rs around lines 630–755. After service pause the send and reply dispatchers still publish immediately. Enforce pause before writes and return retryable service_paused with exit 4. Keep management, context and existing receipts accessible. Verify no message is delivered until resume, across restart.

Medium, src/supervisor.rs around line 370. Registration ignores the selected state path. Under a nondefault POSTQUAY_HOME the login command opens a different journal, losing the manual stop guard. Pin the absolute path in the unit with correct systemd escaping. Validate the installed unit with systemd-analyze --user verify using isolated directories. Check a failed explicit start leaves manual stop intact.

Medium, src/lifecycle.rs line 164 and src/supervisor.rs line 340. Clean up the temporary file on write or sync failures. Ensure stop durability by syncing the containing directory on Linux. Test rollback of conflicting wants link.

Verdict: changes requested
