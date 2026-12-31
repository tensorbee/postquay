# Cycle 84 implementer follow-up

A queued initial task publication waits for a verified channel catch-up after startup or a reconnect. Initial publications have no existing task event to anchor a retry. The channel check runs after purge and retirement checks and handles a history rewind before the approval can reach the publish path. A channel epoch change clears the previous check.

Strict Clippy and the reconnect guard regression passed. The exact Linux candidate also passed the server messaging and two-device onboarding suites. The independent clean-round count remains 0 of 2.
