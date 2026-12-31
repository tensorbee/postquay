# Cycle 93 implementer follow-up

The shared-task update replay could accept a write after a backup restore if the task still contained the event the device originally read. A write committed after the backup could therefore be applied again on retry when the original response and the server receipt were both unavailable.

The daemon records the server's authenticated restore marker in the saved intent before submitting the update. The server checks retirement, visibility and any surviving matching receipt. It refuses a new write using an earlier marker. A surviving receipt can still settle the original operation. The main guide and operator reference explain how to read the held state and compare the saved update with shared history.

The public README now links directly to the task memory and revision review instructions, and the contributor entry point describes the Rust product and Python preview accurately.

The focused backup test used a real restored server and checked both receipt recovery and refusal to write again when the task's earlier event survived. The exact local unit test kept the original marker after a conflicting replacement attempt. The onboarding, server messaging and local trim integration targets passed. Both HTML guides passed offline keyboard and accessibility checks at mobile and desktop widths.

The pinned Linux build passed all 57 walkthrough steps, the shared review queue browser checks, a networkless guest reboot and the attachment timing suite. The Windows GNU target passed strict cross-Clippy. With 2,048 interrupted external effects in a disposable journal, the daemon reached readiness in 52 ms with 2,032 still awaiting promotion. The status request took 8.7 ms and recovery finished in 3.70 seconds. These measurements are from one synthetic Linux run.

The independent clean-round count remains 0 of 2.
