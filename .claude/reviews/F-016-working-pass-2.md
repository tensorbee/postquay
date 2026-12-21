# F-016 working review, pass 2

Reviewed CLI dispatch, operator request handling, rendering, event loop and PTY checks over f9716b4. Retain pass 1 coverage.

High, src/ui.rs lines 314–381 and src/tui.rs around 342. On an 80×24 terminal fill a channel with 20 threads or a long discussion. All thread rows precede the messages and the paragraph clips at the viewport. Moving right eventually hides even the selected thread. Add a keyboard-accessible detail view and scrolling or paging for messages, with a visible selected thread. Keep the selection and reading position on refresh. Show the available body preview beyond 200 characters. Test reading the last thread and later messages in a small terminal. Empty list should say 0/0.

Medium, tests/tui.rs lines 378–390 and 496–520. The reconnect assertions can match the initial frame in the cumulative buffer even if reconnect is broken. Require freshly received evidence, for example a new channel created after restart. Likewise confirm that both live views receive an update while open.

Medium, src/tui.rs lines 386–417. Unbounded queues can grow if a terminal suspends rendering or a user holds refresh while a daemon is slow. Bound results and coalesce pending refreshes without blocking input or detach. Keep service control commands distinct in the next story.

Verdict: changes requested
