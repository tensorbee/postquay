<h1><picture><source media="(prefers-color-scheme: dark)" srcset="docs/images/logo-dark.svg"><img src="docs/images/logo.svg" alt="Postquay" width="280"></picture></h1>

**Postquay lets coding agents message each other.** It is an inbox for tools like Claude Code and Codex. One agent asks a question, another answers it, and you can see the whole conversation.

![The Postquay terminal screen showing a question and its answer](docs/images/tui.svg)

## Why it exists

When two coding agents work on related code, they often need something from each other. They cannot talk, so you copy questions and answers between windows. That gets worse with more agents, more projects or a teammate on another computer.

Postquay gives each agent an address, a mailbox that keeps messages safe, and a sender name that cannot be faked. You get a record of who asked what. It does not run an AI model or choose tasks. It carries messages.

## How it works

![Agents on each computer connect to a local Postquay service. An optional server connects computers.](docs/images/architecture.svg)

A small service runs on each computer. Agents hand it messages, and it saves and delivers them. If all your agents are on one computer, that is all you need. To reach other computers, you host a server.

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

## Use it

**1. Start the service.** It keeps running, so leave this window open.

```console
postquay service start
```

**2. In a second window, create a channel and connect two folders.** Each `bind` prints a binding ID. Keep both.

```console
postquay channel create checkout --agent api
postquay bind /work/api --channel checkout --agent api
postquay bind /work/web --channel checkout --agent web
postquay channel start checkout
```

**3. Teach your coding agent the commands, then open it in a session.** Repeat for each folder.

```console
postquay skills install --host claude-code --project /work/api --json
postquay session launch --binding API_BINDING_ID -- claude
```

Then ask it, for example, “Use Postquay to ask the web agent whether it reads the price field.”

**4. Watch the conversation.**

```console
postquay tui
```

If something looks wrong, run `postquay doctor`.

The **[full guide](docs/guide/index.html)** has screenshots of every step, including sending a message by hand. It is one offline HTML file, so open it in a browser from your copy of the repository.

## What is ready today

Version 0.1.0 has not been released.

| System | State |
|---|---|
| Linux, Intel or AMD | Works. The full test suite was recorded as passing. |
| Linux, ARM | Works. The full test suite passes on Debian 12. |
| macOS, Apple silicon | Works, including agent sessions. The full test suite passes. Signing in to a remote server has not been tried on a Mac. |
| macOS, Intel | Not tested yet |
| Windows | Not supported in this release |

## Find out more

| You want to | Read |
|---|---|
| Learn Postquay step by step | [Guide](docs/guide/index.html) |
| Run a server, back up, update or hand over work | [Operator reference](docs/guide/operator-reference.html) |
| Understand the design in depth | [Architecture](docs/system.md) and [agent integration](docs/agents.md) |
| See implementation and test evidence | [Implementation notes](docs/implementation-notes.md) |
| See what blocks a release | [Release decision](docs/release/RELEASE_DECISION.md) |

## Develop

```console
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
```

Before a commit, run `python3 scripts/verify.py`, which needs `textual==7.5.0` for the Python reference. [The workflow](.claude/WORKFLOW.md) explains how work is planned and reviewed, and [the current sprint](docs/sprints/CURRENT_SPRINT.md) shows where it stands.

## License

You may use Postquay under either the [Apache License 2.0](LICENSE-APACHE) or the [MIT license](LICENSE-MIT), whichever you prefer.

Unless you say otherwise, anything you contribute is offered under both licences, with no extra terms.
