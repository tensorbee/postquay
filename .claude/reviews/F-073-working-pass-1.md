# F-073 working review, pass 1

Reviewed the working changes on the S13 branch. Local schema 25 adds archive revisions, content-free task removal evidence and personal preferences. A selected task is bound to its project in the operator view. A task with a staged checkpoint cannot archive until the operator saves or pauses it. The archive is reversible, and the remove operation checks the displayed archive revision and the typed confirmation in the same transaction that deletes the task payload. Retired operation IDs prevent a delayed replay from recreating a removed task. A different project gets the ordinary unavailable response.

Personal preferences are operator-scoped local-user records with stable IDs and revision checks for edits, pins and removal. Agent task output and diagnostics exclude the preference values. The regression covers privilege separation, an active task, incorrect confirmation, stale preview, delayed replay, and the difference between a removed task and an unrelated task ID. The snapshot test used the normal local snapshot command and restored a coherent copy into an empty offline state directory. It recovered the captured task and preference; a snapshot predating removal still contains that content.

The compact terminal walkthrough at 64 × 20 created a task, added, edited, pinned and removed a preference, cancelled a task removal, reopened the preview, confirmed removal, resized the terminal and restored the terminal on exit. The updated guide sections passed offline keyboard navigation and axe checks in Chrome at 390 and 1,280 CSS pixels. Both guides describe setup, explicit save, optional capture, archive and removal, and the snapshot recovery boundary.

The integrated Linux x86-64 verification gate exited zero. It ran all 78 Rust targets, 1,751 unit tests, 33 updater tests, four task memory integration cases and all 91 web tests with build parity. Workflow, skill drift, Python, formatting, Clippy, build and diff checks passed. Four Python cases skipped for unavailable ShellCheck and Caddy. No physical power-loss or native macOS coverage is claimed.

Verdict: clean
