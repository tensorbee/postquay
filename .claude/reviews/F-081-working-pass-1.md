# F-081 working review, pass 1

Reviewed findings, verification, verdicts and explicit re-review against F-080 commit `22f4d0a`. The writer stores attributed events, findings, immutable pass targets and idempotency receipts in one transaction. Re-review uses the same inbox thread and a durable notice ID. The current pass does not inherit the prior verdict. An earlier verdict names its original full head.

The local CLI fixture exercised a finding retry, a requester denied verdict authority, a missing Git object, a changed working-tree target, a changes-requested verdict, a fix, a repeated re-review, a stale competing write, a clean verdict refused while a finding remained, verification, and a clean verdict against the new revision. A separate late verdict remained on its original pass. The two-home loopback fixture exchanged the same findings, changes-requested, re-review, verification and clean verdict across independent checkouts. Its earlier pass still returned the original revision and verdict.

The focused local and shared Linux tests passed using disposable homes and synthetic Git changes. Strict Clippy and all six guide checks passed. The operator guide and project skill describe the action input, exact pass selection and retry flow.

Verdict: clean
