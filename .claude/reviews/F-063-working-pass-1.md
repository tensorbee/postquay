# F-063 working review

Reviewed the Ratatui model, rendering, identity fixtures and keyboard handling against the F-063 acceptance checks. The selected agent and other bindings use a channel-scoped directory. Message origin remains a separate send-time value. The roster displays fictional data without reading the host. The transfer preview displays both parties.

The 14 Rust tests passed locally on macOS, including the two new attribution tests covering small and colour-free layouts, identity changes, paging and handover. Inspected the 104×30 dashboard capture. Live attribution and the three-OS integration matrix remain pending under F-064. No migration.

Verdict: clean
