# F-017 working review, pass 1

Interim review of live action handling and service snapshots over 4cd1dff. Recheck against final PTY and guest tests.

High, src/tui.rs around 676, 860 and 1040. ActionWorker can dequeue a request immediately, allowing another mutation before the first result. An uncertain result only sets text. Overflow retains old data while connected remains true. Block mutations while one is pending, on stale or overflow and after uncertain completion until a snapshot requested after the outcome reconciles state. An old snapshot already queued cannot count as reconciliation. Keep detach and refresh responsive. Test delayed actions, uncertain results, and retry gating.

High, src/tui.rs around 620 and 640. A bind form stores a channel ID but submits a name. If the channel disappears across reconnect or the same name belongs to another ID, submitting may target the wrong project. Cancel or refuse on mismatch. Protect against accidental blind mutations while the layout is too small to display the selected channel or form. Test stale forms and resize.

Medium, src/tui.rs around 152 and 437. Trimming a workspace path can silently bind an adjacent directory whose name differs by trailing spaces. Preserve the exact path or explicitly reject ambiguous input. Avoid lossy conversion of non-UTF8 current directories. Check the displayed result and test path handling.

Verdict: changes requested
