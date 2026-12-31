# Cycle 77 implementer follow-up

An incremental shared-task read now sends the last cached event number and ID when the server advertises the history-anchor capability. The server checks the anchor in the same authorised read transaction as the page. When the server has replaced the event, the device discards that cached view and directs the developer to reopen the task. Pending updates retain their own original anchors.

The pinned Linux build passed all ten server messaging tests and all eight onboarding tests with disposable data. This is a remediation cycle. The independent clean-round count is 0 of 2.
