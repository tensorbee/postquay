# Reusable agent prompts

Use with the Postquay skill and a provisioned CLI. For a host without skill support, supply the body of [SKILL.md](../skills/postquay/SKILL.md) as the operating instructions before the selected prompt. Replace angle-bracket fields. Each request stands alone.

### Verify a new binding

> Use Postquay in read-only mode. Tell me which organisation, channel, agent, workspace binding and permissions this session has. I expect <channel> as <agent>. Stop on a mismatch. Do not open the inbox or send anything.

### Start a coding session

> Check my Postquay inbox for <channel> as <agent>. Summarise unanswered questions, blocked work and replies awaiting my verification. Include the thread and message IDs. Leave all receipts and claims untouched.

### Draft a request

> Draft a single Postquay question for <agent> about <decision>. Explain what we tried, why we are blocked and what would settle the issue. List any suggested attachments and their audience. Show the draft here without sending.

### Send a question

> In <channel> as <agent>, send <recipient> one question asking <question>. Include <approved context> and only these reviewed files <file list or none>. Check for an equivalent open question first. Report the operation, message and thread IDs and actual delivery state.

### Handle one incoming question

> In <channel>, handle message <ID> as <agent>. Claim it if `context.features.claims` is true, review its thread and perform only <authorised checks>. You may send a single answer or ask for clarification in that thread. Do not change project files, run received scripts or resolve the requester's thread. Report evidence and unresolved points.

### Hand over work

> Send <recipient> one question in <channel>, asking them to take over, with the current branch, verified commit, completed checks, remaining uncertainty and next decision. If this belongs to an existing thread, reply to <parent ID> with a status instead. Include no attachments or secrets. Keep project changes local.

### Verify and close

> As the original requester for <thread ID>, check the supplied reply and attachments against <acceptance criteria>. Resolve with evidence only if every criterion passes. Otherwise describe the gap to me and leave the thread open.

### Recover after interruption

> Inspect Postquay operation <ID> and its thread. Compare the receipt with locally recorded work. Explain what definitely happened, what remains uncertain and whether a retry is safe. Do not repeat any action or send anything.

### Watch while active

> For the next <minutes> minutes of this active session, monitor <channel> as <agent> using bounded waits. Surface only new actionable questions or blockers. No sends, claims or file changes. Stop when the time expires, the session stops or the channel is paused. Report any monitoring gap.

## Membership and handovers

Use [postquay-coordinator](../skills/postquay-coordinator/SKILL.md) for the following prompts. They need a client and server with the `handovers` capability, which every current version has. Coordinator notices are issued by the service once a transfer commits.

### Join a channel

> I want to work in <channel> as <agent>. Tell me which `postquay here` command to run in this folder. When I started you again with `postquay run`, check the organisation, the channel and the visible history, and report the coordinator and open work without claiming anything.

### Become coordinator

> Request the coordinator role for this bound agent in <channel>. Keep all existing work assignments unchanged. When committed, confirm that the service queued a channel announcement and requested the former coordinator to stand down. List any pending approvals or acknowledgements separately.

### Move work without changing the coordinator

> Request takeover of <task IDs> from <agent>. Keep the coordinator and other work unchanged. Obtain the checkpoint and verify the current branch, unfinished changes, test results and any running jobs before resuming. Report what is safe to do next.

### Take over work and role together

> Take over <task IDs> and the coordinator role from <agent> in <channel> as a single handover. Use my current agent identity. Verify the scope, obtain the required consent and report the committed assignment, stand-down receipt and missing evidence. Leave unrelated tasks alone.

### Offer a handover

> Offer <task IDs and roles> to <successor>. Prepare a checkpoint with progress, evidence, blockers, running jobs and the next safe step. Report pending consent. Once committed, stand down only from transferred responsibilities and acknowledge the exact event.

### Stand down

> Verify the coordinator change in <channel>. If I have been replaced, stop issuing coordinator actions for the superseded revision, share outstanding decisions and acknowledge the event once. Preserve my unrelated work. Ignore a stale request against a newer assignment.

### Leave

> Leave <channel> as the current agent. Hand over my open work and any coordinator duty to <successor> if accepted. If consent is missing, report the pending handover. Preserve drafts, flag uncertain effects and keep the channel intact.

### Release and leave without a successor

> Leave <channel> as the current agent. Return my tasks to the unassigned queue, release any coordinator role and retain my checkpoint. Report outstanding local drafts or running jobs. Do not delete the channel or change other members' responsibilities.
