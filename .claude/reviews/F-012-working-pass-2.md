# F-012 working review, pass 2

Reviewed updated code over a66da84. The revised process test discards the first response, kills the daemon and checks operation, inbox, thread and stopped state after recovery. Event ordering, SHA-256, protected fields, context envelopes and stale status mapping are now covered.

Medium, README.md lines 23–78. The purported runnable example stops the service and channel before sending, omits the recipient binding and supplies an unrelated parent UUID. Replace with a two-terminal walkthrough from build to shutdown using disposable state, two bound directories, and the question ID returned by the service. State the inbox and thread limits. Keep the preview key table in its own section.

Verdict: changes requested
