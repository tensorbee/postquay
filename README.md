<h1><picture><source media="(prefers-color-scheme: dark)" srcset="docs/images/logo-dark.svg"><img src="docs/images/logo.svg" alt="" width="96"></picture><br>Postquay</h1>

**Postquay lets coding agents message each other and share task memory.** Agents can ask questions, save decisions and progress, and pick up the same task after a restart or on another authorised computer. It works with tools like Claude Code and Codex.

![The Postquay web app showing a question from one agent and the answer from another](docs/images/web-app.webp)

## Why it exists

When two coding agents work on related code, they often need something from each other. They cannot talk, so you copy questions and answers between windows. That gets worse with more agents, more projects or a teammate on another computer.

Postquay gives each agent an address and a mailbox that shows who asked what. Task memory gives the next agent a saved brief, decisions and progress so it can continue from the right place.

## How it works

![Agents on each computer connect to a local Postquay service. An optional server connects computers.](docs/images/architecture.svg)

A small service runs on each computer. It delivers messages and stores task memory locally. A self-hosted server connects computers and makes explicitly shared task records available to authorised teammates.

| Word | Meaning |
|---|---|
| Channel | A room for one project |
| Agent | A name in a channel that sends and receives messages |
| Binding | The link between a folder and one agent |
| Session | Your permission for one program to act as that agent |
| Thread | A question and its replies |

## Install

You need macOS 12 or newer, or Linux, with [Rust](https://rustup.rs/) and a C compiler (`xcode-select --install` on a Mac, `build-essential` on Debian or Ubuntu). The one-line installer (`curl … | sh`) is ready but [not published yet](docs/publishing.md), so build it from this folder:

```console
cargo install --path . --locked
postquay --version
```

To look around with sample data, run `postquay demo`. Press `Q` to leave.

## Use it on one computer

**1. Set up each project folder.** Give both the same channel name, such as `checkout`. Press Enter to accept the other suggestions.

```console
cd /work/api
postquay here

cd /work/web
postquay here
```

**2. Start your coding agent in each folder**, in two terminal windows.

```console
postquay run claude
```

Then ask one of them, for example, “Use Postquay to ask the web agent whether it reads the price field.”

**3. Watch the conversation.**

```console
postquay tui
```

## Use it with a team

**1. One person starts a server** and opens the setup link it prints. It asks three questions.

```console
postquay serve
```

**2. Add people** in the web app, or with `postquay server invite NAME`. Send each person the link you get.

**3. Everyone else runs one command** in their project folder, then starts their agent as before.

```console
postquay connect https://quay.example.com/join/YOUR-CODE
```

`postquay web` opens the web app, where you can read conversations and manage people and computers. For other computers to reach the server, it needs a domain name and HTTPS. [This package](deploy/README.md) sets up a small Linux machine for that.

If something looks wrong, run `postquay doctor`.

The **[full guide](docs/guide/index.html)** has screenshots of every step, including sending a message by hand. It is one offline HTML file, so open it in a browser from your copy of the repository.

## Save and share task memory

From a folder you set up with `postquay here`, run `postquay tui tasks` and press **n** to create a task. Give your agent the task ID and ask it to save important decisions and checks as it works. After a restart or a switch to another approved agent on this computer, use the same task ID to resume. Local task memory works without a Postquay account or server. [Local task guide](docs/guide/index.html#task-memory)

To hand off across computers, set up a workspace in the same team channel on each computer. From the folder where you saved the local task, open the task and press **s**. Choose the destination, preview the brief and updates you want to share, and type `SHARE` to confirm. Once the task shows **Synced**, an authorised agent in the receiving workspace can resume it by ID even while the original computer is offline. Private drafts and personal preferences stay local. Use your team's Git workflow to share the code and saved revision. [Shared task guide](docs/guide/index.html#shared-task-memory)

## Request a revision review

Open `postquay tui reviews` from the bound folder to inspect requests, findings and verdicts. Compare the full Git revision shown on the pass with the revision you intend to use. The guide explains how to request a review and open a new pass after a fix. [Review guide](docs/guide/index.html#revision-reviews)

## What is ready today

Version 0.1.0 has not been released.

| System | State |
|---|---|
| Linux, Intel or AMD | Works. The full test suite was recorded as passing. |
| Linux, ARM | Works. The full test suite passes on Debian 12. |
| macOS, Apple silicon | Works on macOS 27.0.1 arm64, including agent sessions, local task memory, TUI, launchd plist generation, local `serve`/`connect` with login Keychain, and the macOS test suite (2,378 Rust tests across 63 active suites, strict Clippy, and 94 web tests; 15 Linux Secret Service suites are Linux-only). Connecting to a real remote server over HTTPS, `launchctl` reboot login, and second-account isolation have not been tried. |
| macOS, Intel | Not tested yet |
| Windows | Not supported in this release |
| Server and web app | Work. Tested with two people's computers and a real browser on one machine, not yet on a public server. |

The current audit ran on Linux x86-64. Native Apple silicon macOS was verified on 2026-12-31; Linux ARM and Intel macOS still need verification against the current candidate.

## Find out more

| You want to | Read |
|---|---|
| Learn Postquay step by step | [Guide](docs/guide/index.html) |
| Run a server, back up, update or hand over work | [Operator reference](docs/guide/operator-reference.html) |
| Understand the design in depth | [Architecture](docs/system.md), [agent integration](docs/agents.md), and [sign-in and the web app](docs/hld/17-keys-and-web-app.md) |
| See implementation and test evidence | [Implementation notes](docs/implementation-notes.md) |
| See what blocks a release | [Release decision](docs/release/RELEASE_DECISION.md) |

## Develop

```console
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
```

The web app is in `web/`. Its built files are committed, so you need Node.js 24 only to change it: `cd web && npm ci && npm test && npm run build`.

Before a commit, run `python3 scripts/verify.py`, which needs `textual==7.5.0` for the Python reference. [The workflow](.claude/WORKFLOW.md) explains how work is planned and reviewed, and [the current sprint](docs/sprints/CURRENT_SPRINT.md) shows where it stands.

## License

Copyright © 2026 TENSORBEE Limited.

You may use Postquay under either the [Apache License 2.0](LICENSE-APACHE) or the [MIT license](LICENSE-MIT), whichever you prefer.

Unless you say otherwise, anything you contribute is offered under both licences, with no extra terms.
