# Product usability review

[S23](../sprints/SPRINT_PLAN.md#s23-product-usability-and-accessible-interaction) improves the everyday experience after [focused briefings and coordinator chat](20-everyday-collaboration.md). It covers the embedded web app, interactive CLI, and installation and operator guides. It preserves project scope, existing authority and the distinction between an operator talking to the coordinator and authorising a project-wide action.

## Audit and task baseline

Start with the current user journeys in disposable environments. Review the existing welcome and sign-in screens, Channels and Fleet navigation, the project cockpit, people and computer management, review evidence and approval confirmations. Read the interactive setup and troubleshooting output beside the corresponding guide. The current Fleet view puts role health, messaging, approvals, decisions, locks and search in one long view. Treat discoverability of the primary actions as a hypothesis to test against the post-S22 build.

| Person | Task to observe | Success condition |
|---|---|---|
| Solo developer | Set up two agents on one computer and exchange a message | Knows which process stays local, can start both agents and sees a real reply. |
| Invited teammate | Join a project from an invite and set up a checkout | Uses the real invite URL on the right computer and can explain which server and project they joined. |
| Project operator | Ask the coordinator for status, recover an uncertain send, then preview an instruction | Finds the right conversation, understands the delivery state, avoids a duplicate send and can verify or cancel the audience. |
| Returning reviewer | Resume a task after interruption and check which commit was reviewed | Finds the current brief and verdict, recognises a stale check or unavailable commit and knows what to verify next. |
| Server operator | Set up a team server, issue an invite and recover an expired link | Understands the difference between the installer URL, server address and invite. Can retry without recreating the server or project. |

Capture first click or command, successful completion without help, active time, wrong turns, assistance, and recovery. Record prepared prerequisites and keep installation, startup and waiting times distinguishable. Each finding names the journey, screen, state, visible evidence, likely cause, severity and expected behaviour. Prioritise failures that block work, target the wrong project or make an irreversible action unclear. Use synthetic names, revisions and message content in all screenshots and notes.

## Project navigation and everyday work

Use a stable project heading and scope selector. Test opening coordinator chat as the primary project action, with work needing attention nearby. Give role health, decisions and review evidence descriptive entry points. Keep advanced actions, locks, retention and diagnostics available at the point where somebody needs them. Preserve direct links from notifications and review output. Going back from a detail view should restore the right project, filter and scroll position where meaningful.

Start design exploration from Postquay's existing typography and visual tokens. Use hierarchy and spacing to distinguish conversation, evidence and controls. Make attention states recognisable in text and shape as well as colour. Use realistic synthetic records to test long project names, concurrent review passes, offline roles and long messages. Capture wide and narrow screens before and after. Compare layout variants on the defined tasks before committing to a new navigation pattern.

In chat, show who sent the message, the addressed project and coordinator, and whether the request is saved, waiting, acknowledged or answered. After a handover, distinguish the current coordinator from previous authors. For review evidence, show the exact Git target and outcome in the same view. For project instructions and approvals, display the audience or action scope before confirmation and keep cancel easy to reach. A disabled or stale action should point to the next safe step. Test an expired session, changed audience, stale review, unreachable coordinator and a lost send response.

## Setup, help and recovery

Follow the S22 paths for one computer and a team. The CLI and web app use the same names for the project, coordinator, workstation and server. A copyable command says where to run it, what each input means and what successful output looks like. Offer more detail next to the step that needs it. Preserve the machine-readable CLI contract and keep interactive copy readable in a narrow terminal.

Check empty, loading, offline, denied and error states in the first-run path. Give a specific next action and keep data the user can safely retry. Keep diagnostics reachable from a failed step. Test the existing manual inbox fallback when a harness cannot be woken. Preserve the normal flow for local users without a server and for team users without a model API or topic subscriptions.

## Accessibility and responsive layout

Use [WCAG 2.2](https://www.w3.org/TR/WCAG22/) as the reference for applicable AA criteria on the in-scope web journeys. Review keyboard reachability and order, visible and unobscured focus, labels and names, text and non-text contrast, reflow, touch targets, error identification and status announcements. Check dialog focus entry and restoration with the [WAI-ARIA modal dialog pattern](https://www.w3.org/WAI/ARIA/apg/patterns/dialog-modal/). In chat, announce useful state changes while allowing the user to keep reading or typing.

Test a narrow, medium and wide layout, including reflow equivalent to 320 CSS pixels and browser zoom. Use keyboard-only navigation and at least one available browser and screen-reader pairing for the core journeys. Keep automated accessibility checks in the web test suite and check reading order, live announcements and focus manually. Record the actual browser and assistive technology versions. The sprint records evidence for the tested journeys.

## Retest and evidence

Retest with the same task briefs, synthetic data, prerequisites and pass criteria on the baseline and revised build. When practical, use first-time participants across the intended user roles and give them a goal without telling them which control to use. Record the sample size and any prompting. If participants are unavailable, complete the expert walkthrough and scripted retest and record the gap.

For the sprint exit, report completion, time, wrong turns and recovery by task. Confirm that users can complete the main paths and that any observed task blocker is fixed and retested or has an explicit unresolved record. Keep security and authorisation checks in the suite and ensure guides match the shipped flow. Include the exact scope and evidence behind any accessibility finding. Use the [sprint acceptance catalogue](16-development-backlog.md#s23-product-usability-and-accessible-interaction) for story-level checks.
