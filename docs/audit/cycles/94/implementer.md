# Cycle 94 implementer follow-up

Opening or managing a shared task's cleanup panel previously waited on the terminal's keyboard thread for a deferred server response. The IPC budget for that request is 80 seconds. During the wait the terminal could neither render the pending state nor handle Escape.

The panel now polls one asynchronous request at a time. Escape returns to the same task in the list while the request continues. Opening that task again shows the same request or its result. A second task cannot start a cleanup request while the first is running. Archive, eviction and retirement still use their existing server and device checks. The two HTML guides explain the pending state and how to check an unconfirmed change.

In a 64 × 20 pseudo-terminal with a synthetic service holding the management response, the previous build did not draw a pending state. The updated build returned to the selected task in 52 ms, refused a second task request, reopened the original request and displayed the archived state after the reply was released. The focused terminal unit test passed. Whole-page and topic checks of both HTML guides passed in offline Chromium at mobile and desktop widths.

The full Linux gate passed with 1,794 Rust unit tests, all 77 Rust integration targets and all 94 web tests. The web build matched the embedded assets.

The independent clean-round count remains 0 of 2.
