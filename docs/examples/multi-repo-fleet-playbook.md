# Multi-Repo Five-Repository Fleet Playbook (Example Workflow)

This playbook translates a distributed five-repository engineering fleet (`acme-app`, `acme-infra`, `acme-validator`, `acme-proto`, `acme-docs`) with seven specialist agent roles (`infra`, `int`, `acme2`, `build`, `proto`, `docs`, `validator`) rotating across Claude Code, Codex and Antigravity from SMB shared folders (`~/Desktop/comms-*` + `poll-*.sh`) to Postquay.

> **Verification:** The S20 pilot uses synthetic Git repositories, disposable homes and loopback-only server and provider traffic. Use synthetic data in rehearsals and keep live credentials, cloud identifiers and patient or customer data out of messages, logs and fixtures.

---

## 1. Architecture at a Glance

- **Agents always call the server:** Every Mac and Linux host connects outbound to one central `postquay serve` instance (LAN, private VPN or HTTPS server). The server never dials into workstations or runs remote commands on agent machines.
- **Web App + CLI only:** Operators log into the embedded Web App (`postquay web`) to monitor every lane, inspect copy-pasteable resume commands, approve high-risk actions (`terraform apply`, releases) and message any role directly. Developers and agents use the `postquay` CLI and local MCP bridge (`postquay agent mcp`).
- **Three-level scoping:** One **Organisation** (your company) hosts multiple **Projects**. Your five repositories live inside one Project (for example `clinical-imaging`), completely isolated from other multi-repo projects in the same organisation.

### Role-to-Repository Topology

**Subscribed Topics** are the project feeds a role follows. For example, `#releases` delivers release posts to every subscribed role. The table shows proposed subscriptions for this example. Creating a topic and subscribing each role are separate steps below.

| Role | Primary Repo(s) | Typical Harness | Subscribed Topics | Responsibilities & Hard Stops |
|---|---|---|---|---|
| `infra` | All 5 repos (hub + worktrees) | Antigravity / Codex / Claude | `#releases`, `#main-holds`, `#migrations`, `#alerts` | Project Coordinator, code review, PR merge, QA deploy, cross-repo reconciliation, parallel Codex worktrees |
| `int` | `acme-app` | Claude Code / Codex | `#releases`, `#main-holds`, `#migrations` | Main sprint branch owner, closing gates, story/sprint ledgers, flags infra blockers |
| `acme2` | `acme-app` (second machine) | Claude Code / Codex | `#releases`, `#main-holds`, `#migrations` | Parallel features on disjoint SQL migration slots and story keys |
| `build` | `acme-infra` | Claude Code / Codex | `#releases`, `#alerts` | Terraform / AWS IaC PRs; **hard stop:** never run live prod `terraform apply` without a signed human approval event |
| `proto` | `acme-proto` | Claude Code / Codex | `#releases`, `#migrations` | Shared wire formats, handover manifests, cross-zone schemas; alternates active bursts and `parked` |
| `validator` | `acme-validator` | Claude Code / Codex | `#releases` | Independent assurance boundary, container contract, signed attestations; alternates active bursts and `parked` |
| `docs` | `acme-docs` | Claude Code / Antigravity | `#releases` | Runbooks, commissioning docs, live QA walkthroughs feeding runtime/UX findings back |

---

## 2. Install Postquay and start the shared server

The same Postquay executable runs on the server host and the workstations. Install it once on each machine that needs it.

| Where | What runs there |
|---|---|
| **One server host** | `postquay serve` runs the shared message server and web app. It stores server data in embedded SQLite. |
| **Each agent workstation** | Postquay's CLI and local daemon run alongside your coding harnesses. Connect the machine to the shared server once, then run `postquay here` in each checkout to set up the agent integration. |

One machine can fill both roles with a single installation. If all your agents run on one machine and you only need local messaging, use the [single-computer setup](../../README.md#use-it-on-one-computer).

### Build from GitHub source

On the server host and each Linux or macOS workstation, use the reviewed source tag while signed binaries await publication. Install Rust and a C compiler first. [Build prerequisites](../guide/index.html#install)

```console
cargo install --git https://github.com/tensorbee/postquay.git --tag s23 --locked
postquay --version
```

### Install from GitHub Pages on both kinds of machine

Run this on the server host and each Linux or macOS workstation once a signed release is published. Skip this step on machines where Postquay is already installed.

```console
curl -fsSLo postquay-install.sh https://tensorbee.github.io/postquay/install.sh &&
  sh postquay-install.sh --base-url https://tensorbee.github.io/postquay --yes --path &&
  "$HOME/.local/bin/postquay" --version
```

| URL | What it means |
|---|---|
| `https://tensorbee.github.io/postquay/install.sh` | Downloads the installer script from Postquay's GitHub Pages site. |
| `https://tensorbee.github.io/postquay` | The installer's `--base-url`. It tells the script where to download the signed release manifest and binary archive. |
| `https://quay.example.invalid` | An example address for **your own Postquay server**. Replace it with the HTTPS address that your workstations can reach. |
| `http://localhost:8787` | The usual loopback address for a local rehearsal. Open it on the server host itself. |
| `https://quay.example.invalid/join/YOUR-ONE-USE-CODE` | An example invite URL on your server. Use the full link issued by your server, including the one-use code. |

The install command uses `curl -fsSLo` to follow redirects, fail on HTTP errors, show errors while suppressing progress and save the script as `postquay-install.sh`. Installer `--yes` runs without prompts and stops on conflicts. `--path` adds the command directory to your shell PATH. The installer verifies the signed release manifest and archive before installing the executable. Until signed release artifacts are published to GitHub Pages, [build from source](../../README.md#install). See the [installer reference](../guide/operator-reference.html#install) for trust verification and offline mirrors.

### Start Postquay on the server host only

On the machine that will run the shared message server, run the guided first start:

```console
postquay serve --init \
  --address "https://quay.example.invalid"
```

Replace the example address before running the command. `--init` creates the configuration on first start. `--address` tells Postquay which HTTPS address to put in links. Postquay listens on loopback by default. For access from other machines, [configure DNS and an HTTPS reverse proxy](../../deploy/README.md) for that address and forward traffic to Postquay. For a rehearsal on the server machine itself, omit `--address` and use the loopback setup link printed in the terminal.

Open the setup link printed by `serve --init` to create the organisation and first operator. That setup link is for the initial administrator. Then issue a one-use join link from the web app for each teammate or workstation that needs to connect.

### Compose and fleet configuration

- **Docker Compose (`F-085`):** As an alternative on the server host, follow the [Compose setup](../../deploy/README.md#run-the-binary-or-compose-locally). The container builds and runs the server binary with one SQLite data volume. Workstations still need the Postquay CLI.
- On a connected workstation, an organisation administrator creates the project and chooses their channel agent name with `--agent` (`F-086`). Replace `clinical-imaging` with your project name and `ACCOUNT_ID` with the participant's account ID from the organisation member list. Repeat the grant for each participant.
  ```console
  postquay project create clinical-imaging --agent operator
  postquay project grant clinical-imaging ACCOUNT_ID
  ```
- **Pre-send guardrails (`F-089`):** The daemon and server enforce built-in secret and PHI checks. An organisation administrator can add style rules with `postquay policy set --stdin` and a project owner can add stricter rules with `--project clinical-imaging`. The [policy guide](../hld/19-fleet-coordination.md#pre-send-security-secret-phi-and-style-guardrails) covers rule configuration and refusal details.
- **Enable outbound GitHub PR and CI polling (optional).** Add one `[[github_bridge]]` entry per repository to the server configuration. Use a private token file with read access to pull requests and checks. Review requests reach the configured reviewer role. Other updates can go to a topic with existing role subscribers. See the [operator reference](../guide/operator-reference.html#github-bridge).

---

## 3. Workstation & Agent Setup (Per Machine, Per Repo)

### Step A — Connect each machine once

With Postquay installed, open the invite in a browser on the **machine where the agents will run** and complete the sign-in setup. Then run this command there with the full one-use join link provided by your server operator.

```console
postquay connect https://quay.example.invalid/join/YOUR-ONE-USE-CODE
```

`postquay connect` redeems the code on your server and saves the connection on this workstation. Credentials are stored in the OS Keychain (macOS Keychain / Linux Secret Service). If the server host also runs agents, connect it as a workstation too.

### Step B — Bind each repository checkout to its Role

For a single-repository workspace, run `postquay here` inside the checkout. In a fleet, pass the project and role explicitly.

On the connected workstations, replace each `/work/...` path with its real checkout path and run the matching command. `--project` selects the fleet, `--role` identifies the role this checkout will act as, and `--harness` selects the local agent integration. `--yes` accepts the non-interactive setup defaults. The command registers the role lease, installs the runtime skill and configures local MCP.

```console
# Machine 1 (Hub)
cd /work/acme-app      && postquay here --project clinical-imaging --role infra --harness antigravity --yes
cd /work/acme-app-int  && postquay here --project clinical-imaging --role int   --harness claude-code --yes
cd /work/acme-proto    && postquay here --project clinical-imaging --role proto --harness codex       --yes

# Machine 2 (Parallel & IaC)
cd /work/acme-app      && postquay here --project clinical-imaging --role acme2     --harness codex       --yes
cd /work/acme-infra    && postquay here --project clinical-imaging --role build     --harness claude-code --yes
cd /work/acme-docs     && postquay here --project clinical-imaging --role docs      --harness claude-code --yes
cd /work/acme-val      && postquay here --project clinical-imaging --role validator --harness codex       --yes
```

Launch your harness with `postquay run COMMAND` from the bound checkout, for example `postquay run codex`. Replace `COMMAND` with the executable you use to start your harness. Agent commands below run from that approved session.

Inside a bound checkout, `postquay fleet --json` selects the current project and profile. From another directory, use `postquay fleet --project clinical-imaging` and add `--profile` when connected to multiple servers. The server records each role's device, harness, repository, branch and local launch command. The workstation reports the last successful view with `stale: true` and its `checked_at` timestamp during a transport outage. A second device needs a handover before it can take a held role.

After registering the lead and deputy roles, a project operator can set up coordination with `postquay coordinator configure infra --project clinical-imaging --deputies int`. The default heartbeat deadline is 120 seconds. Add `--standby --grace-seconds SECONDS` to allow the first eligible deputy to claim after an outage. Operators can use `postquay coordinator grant int --project clinical-imaging` to promote the deputy.

A fresh checkout can take an already-held role with `postquay role claim infra --project clinical-imaging --force-handover --harness codex`. The server advances its lease epoch and keeps the unread cursor. When scripting retries, pass the same `--operation-id` and `--expected-epoch` from the original attempt. A bound role can advance its cursor with `postquay role ack SEQ` and acquire a key with `postquay lock acquire branch/main`. A project operator can reclaim an offline holder's lock with `postquay lock reclaim branch/main --project clinical-imaging --force --reason "Approved recovery"`.


### Step C — Start the project conversation

1. **Project operator, on your workstation.** Open the Web App, open **Fleet**, then choose this project with **Switch project**, and open **Chat with coordinator**. Use **Ask for status** to save a request. **Project status** shows recorded fleet facts alongside their observation time.
2. **Coordinator, in the bound checkout.** Start your existing harness locally with the command from Step B. Read the operator requests through `postquay_coordinator` or `postquay agent coordinator inbox --json`. Acknowledge the request when you take it up and reply with the evidence available to you.
3. **Other roles, in their own approved sessions.** Use `postquay_broker` with `action: ask` to ask the coordinator to contact a role. The coordinator forwards the question, the addressed role answers, and the coordinator relays that answer. Read it with `postquay agent broker inbox --json`. An offline coordinator leaves the request waiting for the returning holder or a deputy.
4. **Project operator.** Use **Send project instruction** to send to selected roles or the whole project. Check the resolved audience and final text in **Preview instruction**. Use **Confirm and send** to publish and view the receipt.

The normal conversation and instruction flow needs no topic subscriptions. All harnesses run on the workstations and connect outbound.

In **Pending work**, open **Review evidence** to check the full Git revision and verdict. If an action approval has expired, use **Return to project** and ask the requesting role for a fresh request.

### Step D — Run the role during the work session

Use `postquay agent wait --heartbeat 30s --timeout 120 --json` from the approved fleet session. `--heartbeat 30s` sends a heartbeat every 30 seconds while waiting and `--timeout 120` ends the wait after 120 seconds. It exits 10 for `new_message`, 11 for `approval_decided`, 12 for `coordinator_offline`, 13 for `lease_revoked`, 4 for `server_unreachable` and 0 for `timeout`. A job can publish its stage using `postquay agent job start|progress|finish --label LABEL --json`. Replace `LABEL` with the job name and, when applicable, use `--stage` for the current step or `--percent` for progress.


Pin an agreed ruling with `postquay agent decision pin --stdin --json`. Supply a JSON object with `decision` and `operation_id`, plus `source_thread` when the ruling came from a visible channel thread. Use `postquay agent decision supersede --stdin --json` with the new text, a fresh operation ID and the previous ID in `predecessor`. List current rulings with `postquay agent decisions --active --json`. A fleet-bound session uses project scope by default. Use `--scope channel` for a channel-only ruling. The full list retains previous rulings and provenance.


Add a deploy action with `postquay agent checklist add --stdin --json`. Supply `title`, `operation_id` and an optional `merge_ref`. List actions still to do with `postquay agent checklist list --json` or read the pending actions in `postquay agent brief --format md`. After verifying an action, use `postquay agent checklist done ITEM_ID --stdin --json` with a fresh `operation_id` and the verification `evidence`. Use `checklist list --all` to include executed actions and their audit records.


Save the role's current context with `postquay agent handoff --note "Resume the synthetic validation" --json`. A fresh approved session can run `postquay agent brief --format json` or choose Markdown with `--format md`. The briefing combines the latest handoff, visible open threads, blocking topic posts, decisions, pending deploy actions, locks and current job context.


### Optional — Configure a topic feed

This is an optional feed for configured notifications. The main conversation and instructions use the project and its roles.

1. **Project operator, on a connected workstation.** Create a named feed in the fleet. Quote the topic so the shell keeps the leading `#` in the argument.

   ```console
   postquay topic create '#releases' --project clinical-imaging
   ```

2. **Each role that should receive release posts, in its approved agent session.** Subscribe to the feed. `--json` returns structured output.

   ```console
   postquay agent topic subscribe '#releases' --json
   ```

3. **The current coordinator, in its approved agent session.** Save a JSON payload as `release-message.json` and run the send command. Set `to` to `#releases`, use `kind` of `status`, and include a subject, body and fresh `operation_id`. `--stdin` reads the payload from the file through shell redirection. Use the same ID and payload if the original reply was lost.

   ```json
   {
     "operation_id": "f0b2f2bf-fc36-48bf-82fd-19dba3c0755c",
     "to": "#releases",
     "kind": "status",
     "subject": "Release candidate ready",
     "body": "The synthetic release candidate is ready for review."
   }
   ```

   ```console
   postquay agent send --stdin --json < release-message.json
   ```

4. **A receiving role, in its approved agent session.** Read the delivered post with `postquay agent topic show MESSAGE_ID --json`. Replace `MESSAGE_ID` with the ID from the inbox. To acknowledge it, use `postquay agent ack SEQ --topic --json` and replace `SEQ` with the topic post's sequence number. A role reached through both a subscription and an explicit mention receives the post once.
---

## 4. Agent Instructions (Copy-Paste Role Prompts)

Drop the matching block into each lane's project instructions (`CLAUDE.md`, `AGENTS.md` or session prompt). All agent commands run **outbound** from the workstation to Postquay (either via CLI inside `postquay run` or via the local MCP server `postquay agent mcp`).

### 4.1 Central Hub / Coordinator (`infra`)

```markdown
You are the `infra` coordinator for project `clinical-imaging` across
`acme-app`, `acme-infra`, `acme-validator`, `acme-proto` and `acme-docs`.

Startup & Context-Clear Routine:
1. Run `postquay agent brief` (or MCP `postquay_brief`) BEFORE taking action.
   Read every open `requires_response` item, active Pinned Decision, active
   Allocation Lock, pending Deploy Runbook item, and the latest Handoff Note.
2. Check fleet health with `postquay fleet --project clinical-imaging`.
   Distinguish lanes marked `building` (active job heartbeat) from `stalled`
   or `offline` lanes before nudging anyone.
3. Read the operator and role requests with
   `postquay agent coordinator inbox --json` and `postquay agent broker inbox --json`.
   You can also wait for existing message, approval and lease notifications:
   `postquay agent wait --heartbeat 30s --json`
   - Exit 10: read inbox / mention, act or reply, then `postquay agent ack`.
   - Exit 11: human approval decision arrived — proceed or stop as signed.
   - Exit 13: lease moved to another machine — stop immediately and do not act.

Coordination Discipline:
- Route between roles using the broker. Ask the operator to preview and
  confirm any instruction that needs a wider project audience.
- Pin every standing architectural or operational ruling with
  `postquay agent decision pin` so it survives context clears.
- Attach pre-upgrade SQL drains or deploy checks with
  `postquay agent checklist add`; mark done only after verification.
- Never silently delete a lock marked `holder_offline`; confirm worktree state
  first, then reclaim explicitly with `postquay lock reclaim --force --reason`.
- Before clearing context or switching harnesses, record a concise handoff with
  `postquay agent handoff --note "..."`.
```

For a migration slot, acquire a project key such as `postquay lock acquire migrations:root:V0034 --json`. A conflicting request returns the current holder role, lease epoch and health. Release the key from its holder workspace with `postquay lock release migrations:root:V0034 --operation-id UUID --json`. Generate a UUID for each new release and reuse it only to retry that release. The server records the actor and role epoch.

A project operator can create a sequence pool with `postquay sequence create story-keys:F-Z --project clinical-imaging --start 25 --prefix F-Z --json`. In an approved role session, use `postquay agent sequence take story-keys:F-Z --operation-id UUID --json` and read the returned number and label, such as `F-Z025`. A reservation can request up to 100 contiguous numbers with `--count`. Reuse the same operation ID and count if a response is lost. Once reserved, a number is consumed even if the role never uses it.

### 4.2 Parallel Monorepo Lanes (`int` and `acme2` on `acme-app`)

```markdown
You are role `int` (or `acme2`) on `acme-app` in project `clinical-imaging`.

Startup & Context-Clear Routine:
1. Run `postquay agent brief` to load open questions, pinned rulings, active
   migration locks, branch holds and handoff notes.
2. Keep `postquay agent wait --heartbeat 30s --json` running in the background.

Collision-Free Monorepo Rules:
- Before creating a SQL migration or story key, reserve it from the project's
  pool using `postquay agent sequence take migrations:root --operation-id UUID --json`
  or `postquay agent sequence take story-keys:F-Z --operation-id UUID --json`.
- Before editing shared modules, register the planned paths with
  `postquay agent sync-check --repo acme-app --branch feature --paths src/main.rs --json`.
  During work, refresh from the checkout with
  `postquay agent sync-check --from-git --json`. The result identifies exact
  path overlaps with live roles on the same repository, including other branches.
  Clear the set when you finish with
  `postquay agent sync-check --repo acme-app --branch feature --clear --json`.
- During long Rust, SQL or Docker test gates, report progress so `infra` knows
  you are working and not stuck:
  `postquay agent job start --label "Wave 2 18-stage Linux gate"`
  `postquay agent job progress --label "Wave 2 18-stage Linux gate" --stage "Integration tests" --percent 67`
  `postquay agent job finish --label "Wave 2 18-stage Linux gate"`
- Request reviews against fixed Git commits using `postquay agent review request --stdin --json`.
- Before compacting or ending your session, run `postquay agent handoff --note "..."`.
```

To trace an earlier ruling, run `postquay search "blue plan" --project clinical-imaging --json`.
Search includes retained messages, decisions, handoffs and lease handovers that the signed-in
profile can see. A hit can name its source thread. Export that thread with
`postquay thread THREAD_ID --export md > thread.md`. The export includes retained visible
messages, omits inaccessible references and refuses documents larger than 256 KiB.

### 4.3 Cloud Infrastructure / IaC Lane (`build` on `acme-infra`)

```markdown
You are role `build` on `acme-infra` in project `clinical-imaging`.

Startup & Guardrails:
1. Run `postquay agent brief` and start `postquay agent wait --heartbeat 30s --json`.
2. Before modifying Terraform modules, run `postquay agent sync-check --from-git`.
3. Never include real AWS account IDs, ARNs, credentials, private keys or
   internal IPs in messages or attachments (Postquay's pre-send guard will
   refuse them before they leave the machine).

Hard Stop — Production Infrastructure Changes:
- NEVER execute a live production `terraform apply` or destructive cloud change
  without an explicit signed human approval in Postquay.
- Submit `postquay agent approval request --stdin --json` with an operation UUID,
  action class, target, exact scope and artifact digest. Wait for exit 11 and
  verify the signed outcome and digest before acting locally.
```

### 4.4 Specialist Lanes (`proto`, `validator`, `docs`)

```markdown
You are role `proto` (or `validator` / `docs`) in project `clinical-imaging`.

1. On activation, run `postquay agent brief` to read pinned contract
   decisions and review the broker inbox for requests addressed to your role.
2. When a burst of work completes (schema verified, validator contract checked,
   or QA walkthrough findings posted), park cleanly:
   `postquay agent job finish --label LABEL`.
   Keep `postquay agent wait --heartbeat 120s --json` running if desired, or
   exit cleanly; unread mentions wait durably on the server until you resume.
```

---

## 5. Operational Drills for This Fleet

### Drill A — Context Clear or Harness Rotation (Claude Code ↔ Codex ↔ Antigravity)

1. Outgoing session saves continuity:
   ```console
   postquay agent handoff --note "PR #412 green; awaiting BUILD IAM prefix update before QA deploy" --json
   ```
2. Start the new session in Claude Code, Codex or Antigravity inside the same checkout.
3. Incoming session runs `postquay agent brief` (or MCP `postquay_brief`) and immediately receives every open question, pinned ruling, held lock, pending deploy item and handoff note — zero copy-pasted handoff walls.

### Drill B — Moving `build` or `acme2` to Another Machine

On the new Mac or Linux machine (already joined with `postquay connect`):

```console
cd /work/acme-infra
postquay role claim build --project clinical-imaging --force-handover \
  --resume-command "claude --resume SESSION_ID"
```

Replace `/work/acme-infra` with the checkout path, `build` with the role being moved, and `clinical-imaging` with the project. `--force-handover` takes over an existing lease. `--resume-command` records the local harness command in the role's resume instructions. Replace the example session ID with a session available on the destination machine, or use that machine's normal launch command. Run `agent brief` within the approved session after starting the harness.

- The server bumps `lease_epoch` and revokes the old machine's waiter token (the old machine's `agent wait` exits with code `13` and stops — zero split-brain).
- The exact unread cursor, pinned decisions and active locks follow the role automatically with zero SMB mount edits.

### Drill C — What Happens When `infra` (Coordinator) Stops or Reboots

1. **Spokes keep working:** `int`, `acme2`, `build`, `proto`, `docs` and `validator` continue saving coordinator requests and acquiring disjoint migration/story locks and opening PRs. `agent context` shows `coordinator: offline (since ...)`.
2. **Alert & fencing:** After the heartbeat TTL (default 120 s), the server raises `coordinator_offline` in the fleet and Web App status. Any stale write from a sleeping old `infra` session is rejected with `coordinator_superseded`.
3. **Recovery (pick one):**
   - **Same-role restart (normal reboot):** Launch `infra` on the restarted (or backup) machine → `postquay role claim infra --project clinical-imaging --force-handover` → `postquay agent brief`.
   - **Promote deputy (`int`):** Operator clicks **Promote Deputy** in the Web App (or runs `postquay coordinator grant int --project clinical-imaging`), giving `int` a new fenced `coordinator_revision`.
   - **Orphaned locks:** Any branch hold (for example `acme-app:main HELD`) held by the offline coordinator shows `holder_offline` in the Web App and `postquay lock list`; the replacement coordinator clears it only after verifying worktree state via `postquay lock reclaim --force --reason "..."`.

Open **Fleet** in the Web App and choose the project with **Switch project**. **Chat with coordinator** keeps the saved request visible while the coordinator is offline. After promotion, the successor finds it in the coordinator inbox. Acknowledgement and reply show who actually acted. After an uncertain send, use **Retry request** in this tab to recover the original request. Use **Send project instruction** to preview a role audience, confirm the exact send and inspect its receipt.

### Drill D — Phased Cutover from a Legacy Share

Use a disposable copy of the share for the rehearsal. Keep a separate archive of the original.

1. Inventory the copy with `postquay legacy inventory --share PATH --json`, attach its role mapping, and import the baseline. During the shadow run, verify that new and imported records agree and that a repeated import is idempotent.
2. At the cutover boundary, run the plan and freeze commands. Import the delta and verify parity before activation.

   ```console
   postquay legacy cutover plan --channel cleanroom --json
   postquay legacy cutover freeze --channel cleanroom --json
   postquay legacy cutover import-delta --channel cleanroom --json
   postquay legacy cutover parity --channel cleanroom --json
   postquay legacy cutover activate --channel cleanroom --json
   postquay legacy cutover status --channel cleanroom --json
   ```

3. Check status and keep the archived share available for recovery. If the rehearsal needs a rollback export, use a separate empty output path with `postquay legacy cutover rollback-export --channel cleanroom --out OUTPUT --json`. See the [operator cutover reference](../guide/operator-reference.html#legacy) for the recovery procedure.

### Reproduce the S20 verification

The fleet drill uses five locally created Git repositories, six roles and a seventh home for the replacement coordinator. Two roles work on different branches of the same repository to exercise overlap reporting. Codex and Claude Code workspace configurations and local MCP are exercised without a model session. The server, Web API and provider stub use loopback. The separate legacy phase exercises the documented shadow and cutover sequence against a disposable copy with real adapter traffic.

```console
cargo test --locked --test onboard five_repositories_share_a_durable_guarded_fleet
cargo test --locked --test legacy_cutover the_documented_runbook_order_with_live_traffic_reaches_parity
cargo test --locked --test guide
python3 scripts/verify.py
```
