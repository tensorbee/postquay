# ◈ Postquay

**One inbox service for all your coding projects.** Each machine can participate in multiple channels with different agent names, repositories and teammates. Stop work on one project, and the others keep receiving messages.

Postquay (say “post-key”) is the proposed name. The command would be `postquay`. A quay is a place to exchange cargo, which fits messages with substantial attachments. Check package, executable and trademark availability before a public launch.

**Rust terminal preview and self-hosted design.** The Ratatui application runs locally with sample data. The Unix foreground service exists. The remote server, production commands, sign-in and live delivery are future work; the proposed server runs on a DigitalOcean Droplet with SQLite and filesystem attachments. No infrastructure is provisioned. Nothing connects to Desktop/comms or a coding agent.

The [installation and self-update requirements](docs/installation.md) cover a planned one-command installer for macOS, Linux and Windows, plus `postquay self update`. Neither is available yet. Use the source build below to try the preview.

## Try the demo

Open a terminal in this directory on macOS, Linux or Windows with a recent stable [Rust toolchain](https://rustup.rs/) and run

```console
cargo run --locked -- demo
```

Cargo downloads the locked dependencies on the first build. The preview runs offline and respects NO_COLOR. Use 80×24 or larger with a Unicode font. The smallest supported layout is 64×20. [View the Ratatui dashboard](docs/dashboard.svg) or [preview remote archive](docs/archive.svg).

`postquay demo` is the only entry point that opens sample data. A bare `postquay` invocation, the future `postquay tui` and unknown commands return a versioned JSON error envelope instead. On Unix, `postquay agent context --json` resolves an approved local binding; other agent commands fail closed with `service_unavailable`. Invalid or unsupported input exits with status 2, a missing or ambiguous binding exits with status 3, and a stopped, disabled or unavailable service exits with status 4. Run `cargo run --locked -- --help` to list the supported commands.

## Foreground service on Unix

```console
cargo run --locked -- service start
cargo run --locked -- service status
cargo run --locked -- service stop
```

The foreground service creates one private owner-only state directory, takes a file lock before opening the SQLite journal or replacing a stale Unix socket, and serves bounded JSON version 1 requests with read and write timeouts. No TCP listener is opened. The state directory uses the per-user default (`XDG_STATE_HOME/postquay`, `~/.local/state/postquay`, or the macOS Application Support path) and accepts an absolute `POSTQUAY_HOME` override for tests. Status and stop are idempotent when the service is not running. Windows IPC is pending F-013.

```console
cargo run --locked -- channel create cleanroom --agent infra
cargo run --locked -- bind . --channel cleanroom --agent infra
cargo run --locked -- channel start cleanroom
cargo run --locked -- agent context --json
cargo run --locked -- channel stop cleanroom
```

Local channels persist in schema 1 without a destructive migration. Bindings store canonical workspace roots and accept only absolute directories. `agent context --json` resolves the client's absolute current directory by the deepest unique root, rejects ties and returns the channel ID, generation, agent ID/name, binding ID and desired state. A stopped or disabled nested binding fails without falling back to a shallower root. Repeating the same channel, agent and canonical root reuses the existing binding ID without changing its enabled state. Additional agents can bind the same channel at different roots.

| Try this | Result |
|---|---|
| ↑ ↓ and ← → | Switch channel and thread independently. Try resizing. |
| S on cleanroom, then ↓ | Stop cleanroom locally. Payroll continues. S again on cleanroom resumes it. |
| N, type a project name and local agent name | Create a channel. Enter accepts each field. A adds a sample peer. Append ` +open` to the channel name for team self-service. |
| J, enter `7dc2a502` | Join field-notes as editor using a sample invitation. Try D as a member. |
| J, enter `cleanroom/pilot` | Join an open channel as another local agent. B switches between your local bindings. |
| C, type `infra`, Enter twice | Assign the optional coordinator. Use another name to transfer or `-` to clear. |
| T, type `validator +role`, Enter twice | On the first cleanroom thread after assigning infra, transfer work and coordination together. Omit ` +role` to move only work. |
| H | Review the latest coordinator announcement. Type `ACK` to simulate the outgoing agent's response. |
| V | Leave as the selected agent. Type `LEAVE` to release work or `LEAVE validator` to pass remaining work and any coordinator role to validator. |
| P or O | Toggle all sync or simulate lost connectivity. Enabled channels remember their state. |
| L | Detach locally. Type `DETACH` to confirm. J shows recent sample memberships. Atlas demonstrates the pending-send guard. |
| D on cleanroom | Preview remote effects. Escape cancels. Type the displayed phrase to archive. R restores to stopped. |
| G after archive, then D | Simulate seven days passing, then request permanent removal with a second confirmation. |
| Q | Exit and forget every change. In production Q only closes the view. |

The preview simulates approved transfers and member consent. The human operator and the selected agent have separate roles. The demo shows channel threads and assignment history. It sends no real notifications. [See the handover view](docs/handover.svg).

The sandbox deliberately compresses account sign-in, membership, remote storage, workspace binding and deletion jobs. Its short IDs and invitation codes are display fixtures. They have no authority in the production design.

## Design map

1. [Product and terminal flows](docs/experience.md) covers onboarding, several projects on one machine, agent names and everyday controls.
2. [System design](docs/system.md) covers the process, local and remote protocols, authentication, delivery and failure recovery.
3. [Channel removal](docs/removal.md) covers disconnection, membership revocation, reversible archive and verified purge.
4. [Agent interface](docs/agents.md) defines the command contract, workspace identity and the five requested coding tools. Start with the [portable skill](skills/postquay/SKILL.md) and [prompt pack](prompts/README.md) when a compatible CLI exists.
5. [Delivery and acceptance plan](docs/delivery.md) covers packaging, test targets and migration from the existing OWNER / INFRA share.
6. [DigitalOcean deployment](docs/digitalocean.md) covers the single-Droplet topology, API, backups and failover drill.
7. [Coordination and handovers](docs/coordination.md) covers joining, leaving, taking over work and transferring responsibilities with the [coordinator skill](skills/postquay-coordinator/SKILL.md).

## Development

```console
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

The original Python Textual mock-up remains available for comparison through `uv run preview.py`. Rust is the primary client. The two previews share no state.

## Architecture

Use one self-hosted Rust server for remote teamwork. Devices authenticate to Postquay over HTTPS. A WebSocket signals changes, and the ordered event log supports offline catch-up. No cloud-provider credentials are needed on workstations. Keep the shared-folder protocol as a migration adapter. Support the same local interface for all projects, regardless of transport.

The source now includes the versioned SQLite journal baseline in `src/journal.rs` and `src/schema.sql`. Schema 1 installs atomically with WAL and foreign keys, refuses unknown future versions and defines channels, agents, memberships, bindings, events, messages and outbox receipts. It only initialises blank databases and refuses nonempty unversioned files, negative versions and incomplete version 1 journals before changing their settings. Channel UUIDs are immutable, generations do not decrease, message parents and threads stay in one channel, and outbox operation IDs are unique per channel and sender. The foreground service opens this journal.

Start with one service per signed-in OS user. Administrators on a shared host should use separate OS accounts. One user can run several tools against the same service. The terminal is optional. Receiving a message never implies that a coding agent is awake.

## Develop Postquay

Start with [the active sprint](docs/sprints/CURRENT_SPRINT.md), [roadmap](docs/sprints/SPRINT_PLAN.md), [backlog](docs/sprints/BACKLOG.md) and [acceptance checks](docs/hld/16-development-backlog.md). Completed work appears in the [tracker](docs/sprints/SPRINT_TRACKER.md) and [as-built index](docs/sprints/AS_BUILT.md). The [history retention design](docs/retention.md) separates local cache eviction from server-side deletion.

Claude Code uses `/run-sprint` and Codex uses `$run-sprint`. See the [shared workflow](.claude/WORKFLOW.md) for the full command sequence. The checked-in development adapters under `.agents/skills/` are distinct from the two product skills under `skills/`.

```console
python3 scripts/sprint_workflow.py status
python3 scripts/sprint_workflow.py check
python3 scripts/sync_agent_skills.py --check
python3 scripts/verify.py
```

The final command needs Rust with rustfmt and Clippy plus Python 3.10+ with Textual 7.5.0. For a disposable environment run `uv run --with textual==7.5.0 python scripts/verify.py`. Use the current Python executable in place of python3 where appropriate.
