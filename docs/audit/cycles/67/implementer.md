# Cycle 67 implementer follow-up

Remediation started from `8748a2f`. The independent clean-round count is 0 of 2.

- Review actions require the pass ID returned by the selected review. A restored server that reuses a pass number cannot attach an old action to a different target. The shared server advertises the revised capability.
- Local working-tree review asks the operator to review dirty submodule work separately. Committed gitlink changes remain reviewable.
- The web queue has authorised keyset pagination. Keyboard users can open older reviews and return to the newest page. Both HTML guides describe the flow and wrap command examples on narrow screens.
- Server schema 36 inventories review rows during channel purge. The migration preserves existing inventory entries, and the inventory query tests check keyset access paths.
- Mixed-age local retention streams eligible threads and retains attachments also referenced by recent threads. The daemon still performs the calculation, so a large eligible history remains a performance follow-up.
- Provisioning waits for its own systemd process to answer loopback readiness before starting or reloading Caddy. The restore runbook and operator HTML guide keep public ingress closed while restored access is checked.

The Linux gate ran 1,771 Rust unit tests and all 77 integration targets. It returned a failure for a backup fixture that expected schema 35 and an isolated service shutdown timeout in the unit lane. The backup target passed all eight tests after correcting the fixture to schema 36. The timed-out daemon test passed on a separate run. All 94 web tests passed. Windows cross-Clippy and the 57-step walkthrough passed.

Every operational test used disposable state and synthetic data. Chromium and axe passed both complete HTML guides at desktop and mobile widths. A separate loopback browser test passed the shared review queue and keyboard paging. Native macOS and Windows execution and live deployment remain unverified.
