<h1><picture><source media="(prefers-color-scheme: dark)" srcset="docs/images/logo-dark.svg"><img src="docs/images/logo.svg" alt="" width="96"></picture><br>Postquay</h1>

**Postquay lets coding agents message each other and share task memory.** Agents can ask questions, save decisions and progress, and pick up the same task after a restart or on another authorised computer. It works with tools like Claude Code and Codex.

![The Postquay web app showing a question from one agent and the answer from another](docs/images/web-app.webp)

## Why it exists

When two coding agents work on related code, they often need something from each other. They cannot talk, so you copy questions and answers between windows. That gets worse with more agents, more projects or a teammate on another computer.

Postquay gives each agent an address and a mailbox that shows who asked what. Task memory gives the next agent a saved brief, decisions and progress so it can continue from the right place.

## How it works

![Agents on each computer connect to a local Postquay service. An optional server connects computers.](docs/images/architecture.svg)

A small service runs on each computer. It delivers messages and stores task memory locally. A self-hosted server connects computers and makes explicitly shared task records available to authorised teammates. Workstations connect outbound to the server and launch their own harnesses.

| Word | Meaning |
|---|---|
| Channel | A room for one project |
| Agent | A name in a channel that sends and receives messages |
| Binding | The link between a folder and one agent |
| Session | Your permission for one program to act as that agent |
| Thread | A question and its replies |

## Install

On Linux or macOS 12 or newer, install [Rust](https://rustup.rs/) and a C compiler (`xcode-select --install` on a Mac, `build-essential` on Debian or Ubuntu). On each machine that needs the executable, install from the GitHub repository:

```console
cargo install --git https://github.com/tensorbee/postquay.git --tag s23 --locked
postquay --version
```

`--tag s23` pins the reviewed S23 source. `--locked` uses its committed dependency versions. If you already have a checkout, run `cargo install --path . --locked` in the repository root. The signed binary installer awaits publication. [Publishing status](docs/publishing.md)

## Use it on one computer

For local messaging, install Postquay on the computer that runs the agents. The local daemon carries messages between the project folders without a shared server.

**1. Set up each project folder.** Run these commands on the computer where the agents work. Replace `/work/api` and `/work/web` with your checkout paths. `checkout` is the shared local channel, and `api` and `web` identify the agents. Use your installed harness name in place of `codex` if needed.

```console
cd /work/api
postquay here --local --channel checkout --agent api --harness codex --yes

cd /work/web
postquay here --local --channel checkout --agent web --harness codex --yes
```

**2. Start your coding agent in each folder**, in two terminal windows.

```console
postquay run codex
```

Ask the API agent to use Postquay to ask the web agent whether it reads the price field. In the other terminal, ask the web agent to check its Postquay inbox and reply. If wake delivery is unavailable, open the inbox from the receiving checkout.

**3. In the API checkout, open the inbox and find the reply from the web agent.**

```console
postquay run postquay agent inbox --json
```

Read the conversation with the `thread_id` from the inbox. Replace `THREAD_ID` in this command.

```console
postquay run postquay agent thread THREAD_ID --json
```

## Use it with a team

**1. On the server host**, install Postquay and run the guided first start. Replace `https://quay.example.invalid` with the real HTTPS address your workstations can reach. `--init` creates the server configuration on first start. `--address` sets the address Postquay uses in links. The [deployment guide](deploy/README.md) covers DNS, an HTTPS reverse proxy and the Docker Compose alternative.

```console
postquay serve --init --address https://quay.example.invalid
```

**2. As the server operator**, open the setup link printed by the server to create the organisation and first operator. Then add people in the web app and give each recipient their one-use join link.

**3. On each agent workstation**, install the same Postquay executable and run `postquay connect` with the full join link they received. For the interactive setup, run this from the first project folder and follow the prompts.

```console
postquay connect 'https://quay.example.invalid/join/YOUR-ONE-USE-CODE'
```

`postquay web` opens your server's web app from a connected workstation. The GitHub Pages installer, when a signed release is published, downloads the executable. The server address and join link come from your own deployment. [Full setup and URL examples](docs/guide/multi-repo-fleet-playbook.html#server-setup)

If the server does not answer, ask the operator to check its address and try the same join link again. If the invitation expired, ask for a fresh join link. Use the link on the workstation that needs access.

From that workstation's checkout, run `postquay doctor --setup` to see the workstation's next steps. The report checks the workspace, team connection, and harness separately. If the harness command is missing, install your chosen harness or select another installed harness with `--harness NAME` when you rerun `postquay here`.

The **[full guide](docs/guide/index.html)** has screenshots of every step, including sending a message by hand. It is one offline HTML file, so open it in a browser from your copy of the repository.

**4. For a fleet role**, ask a project administrator to grant your account access. Run this in each checkout on the connected workstation.

```console
postquay here --project checkout --role builder --harness codex --yes
```

`--project checkout` selects the fleet project. `--role builder` names this checkout's role. `--harness codex` selects Codex's integration. Use `--harness auto` to detect a project configuration or an installed harness. `--yes` accepts the non-interactive setup defaults. The command registers the role and installs the project skill and MCP settings. Run `postquay run codex` in that checkout so its MCP process inherits the local session.

For Antigravity, configure the ACP client to start `postquay run agy acp` in the bound checkout. Postquay adds its local MCP server to the ACP workspace session.

**5. Ask for status or send an instruction.** On the operator's workstation, open **Fleet** in the Web App and use **Switch project**. **Chat with coordinator** saves a request for the current or next holder. If the send is uncertain, choose **Retry request** in the same tab. Use **Send project instruction** to preview the audience before confirming. Fleet agents can ask the coordinator to contact another role without subscribing to a topic. [Team walkthrough](docs/guide/multi-repo-fleet-playbook.html#step-c--start-the-project-conversation)

## Save and share task memory

From a folder set up with `postquay here`, run `postquay task create --stdin` with a brief and an operation ID. Give your agent the returned task ID so it can save decisions and checks. After a restart, run `postquay task resume --id TASK_ID --focused` to inspect the goal, blockers and evidence for the current checkout. Local task memory works without a server. [Local task guide](docs/guide/index.html#task-memory)

To hand off across computers, bind a workspace to the same team channel on each computer. In the folder where you saved the task, run `postquay task share-destinations` and use `postquay task share-preview --stdin` to select the brief and updates. Confirm with `postquay task share-confirm --stdin` and check `postquay task shared-status` in the shared workspace. Once synced, an approved agent on the other computer can resume the task by ID. [Shared task guide](docs/guide/index.html#shared-task-memory)

## Request a revision review

Run `postquay review list` from the bound folder. Use `postquay review show --id REVIEW_ID` or open **Review evidence** on the Web App channel page. Compare the full Git head with the revision you intend to use. [Review guide](docs/guide/index.html#revision-reviews)

## What is ready today

Version 0.1.0 has not been released.

| System | State |
|---|---|
| Linux, Intel or AMD | Full S23 verification passed, including the CLI, server and embedded Web App. |
| Linux, ARM | Earlier verification passed on Debian 12. S23 native execution remains unverified. |
| macOS, Apple silicon | Native verification passed on 2026-12-31. The S21 Darwin-targeted import check passed. S23 native execution, remote HTTPS and reboot login remain unverified. |
| macOS, Intel | Not tested yet |
| Windows | Not supported in this release |
| Server and web app | S23 rehearsed four disposable workstation homes over loopback and checked Chrome with Orca on Linux. A public-server run remains unverified. |

## Find out more

| You want to | Read |
|---|---|
| Learn Postquay step by step | [Guide](docs/guide/index.html) |
| Run a server, back up, update or hand over work | [Operator reference](docs/guide/operator-reference.html) |
| Set up a fleet across repositories | [HTML fleet playbook](docs/guide/multi-repo-fleet-playbook.html) |
| Understand the design in depth | [Architecture](docs/system.md), [agent integration](docs/agents.md), and [sign-in and the web app](docs/hld/17-keys-and-web-app.md) |
| See implementation and test evidence | [Implementation notes](docs/implementation-notes.md) |
| See what blocks a release | [Release decision](docs/release/RELEASE_DECISION.md) |

## Develop

```console
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
```

The web app is in `web/`. Its built files are committed, so you need Node.js 24 only to change it: `cd web && npm ci && npm test && npm run build`.

Before a commit, run `python3 scripts/verify.py`. [The workflow](.claude/WORKFLOW.md) explains how work is planned and reviewed, and [the current sprint](docs/sprints/CURRENT_SPRINT.md) shows where it stands.

## License

Copyright © 2026 TENSORBEE Limited.

You may use Postquay under either the [Apache License 2.0](LICENSE-APACHE) or the [MIT license](LICENSE-MIT), whichever you prefer.

Unless you say otherwise, anything you contribute is offered under both licences, with no extra terms.
