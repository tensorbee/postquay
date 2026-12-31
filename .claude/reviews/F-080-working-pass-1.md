# F-080 working review, pass 1

Reviewed the fixed revision request design and working tree against S16 base `f563da6`. Scoped read and write operations resolve the binding, use stable reviewer identities, and preserve separate local and server-side authorisation. The same IDs survive retries in both modes. The ordinary inbox exposes the review ID and its selected pass links back to the same thread.

The disposable local CLI fixture verified branch movement leaves the base and head fixed, an unrelated project cannot read the review, a missing commit leaves the target unavailable, and an edit to an explicitly included untracked file invalidates the working-tree fingerprint. The loopback two-home fixture verified a shared request and retry, one visible thread, working-tree refusal on shared channels and an unavailable revision on the receiving machine. Calls that record findings and verdicts arrive with F-081.

Strict Clippy, eight backup and restore tests, eight onboarding tests, six task and review tests, six guide tests and the ledger check passed. Linux x86-64 was exercised with synthetic data and a disposable D-Bus keyring.

Verdict: clean
