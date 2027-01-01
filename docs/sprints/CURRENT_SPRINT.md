# Current Sprint, S22

Branch: `sprint/s22`

## S22, First-run setup and coordinator conversation

Milestone: Everyday collaboration

Goal: Help users send their first message with a guided setup. Give each fleet project a coordinator conversation for operators, route communication between project agents through that coordinator, and let an authorised operator explicitly distribute an instruction to selected roles or the whole project.

Exit: From a fresh workstation setup, send a first message. On a shared project, ask for status in the web app, recover the unanswered request after a coordinator handover, and broker a request and reply between two project agents through the coordinator. Preview and send a project instruction with an inspectable receipt. Complete the flow without topic subscriptions or a Postquay model API.

Design: [First-run setup and coordinator conversation](../hld/20-everyday-collaboration.md#coordinator-conversation)

Generated from the [plan](SPRINT_PLAN.md) and [backlog](BACKLOG.md). Read the [acceptance checks](../hld/16-development-backlog.md).

| F-ID | Design | Story | Size | Status | Owner | Depends on |
|---|---|---|---|---|---|---|
| F-105 | - | Guided first message and setup diagnostics | M | pending | - | F-085, F-088 |
| F-106 | - | Durable coordinator conversation and handover | L | pending | - | F-087, F-089, F-098 |
| F-107 | - | Chat with coordinator and request project status | M | pending | - | F-106 |
| F-108 | - | Preview and send project instructions | M | pending | - | F-106, F-107 |
| F-110 | - | Route fleet agent communication through the coordinator | L | pending | - | F-087, F-088, F-106 |
| F-109 | - | First-run and coordinator conversation pilot | M | pending | - | F-104, F-105, F-107, F-108, F-110 |

Ready to start: F-105, F-106

Use `/run-sprint` for the sprint or `/design F-ID` for one story. The sprint clock starts when the first story starts.
