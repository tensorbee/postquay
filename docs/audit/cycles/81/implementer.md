# Cycle 81 implementer follow-up

A detected channel regression now holds unconfirmed task publications and updates in the same journal transaction that quarantines queued messages. A purge also holds pending task work for the affected channel under the same transaction. A late publication receipt cannot change a held publication to synced.

The regression scenario covers a queued publication, an uncertain update and a late receipt. A restore that produces no observable regression remains a separate case. Strict Clippy and all six quarantine unit tests passed. With the new regression hold removed from a scratch build, the regression failed because the publication stayed pending. The combined Linux verification gate passed with 1,787 Rust unit tests, all 77 integration targets and 94 web tests. The independent clean-round count is 0 of 2.
