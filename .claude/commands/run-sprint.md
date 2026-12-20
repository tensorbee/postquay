---
description: Run the active sprint through design, delivery, verification and review.
---

# /run-sprint [--max-review-passes N]

Read `.claude/WORKFLOW.md` and the active sprint first. Substitute the actual IDs and owner in command examples.

Run `python3 scripts/sprint_workflow.py init` and `status` from the active sprint branch. Resume from the ledger, Git, plans and scratch state. Design all unfinished F-IDs first, including blocked downstream items. Consolidate questions that genuinely affect implementation. Follow the agreed design and ready queue. Use serial delivery by default. When parallel execution is authorised, reserve independent stories via /claim-feature and integrate one at a time.

Carry each ready story through start, implementation, focused review and completion. Track progress and blockers in the run record. Recompute the queue after every integration. Continue independent work while a decision is pending. Run consolidated /verify and /sprint-review. Address findings and repeat up to the requested positive review limit, default three. Stop on a clean preflight, a genuine blocker, the review limit or an operator stop. Explain unresolved work precisely. Never close, merge to main, tag or publish from this command.
