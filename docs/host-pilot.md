# Agent harness compatibility pilots

## Seven-harness task memory pilot (S15)

The Linux x86-64 pilot used disposable Git projects and Postquay homes. Controlled host runs used the installed executables and synthetic model responses on loopback. Each task used the CLI grant for its selected project. The OpenCode and Pi cross-device run stayed on loopback, with the original device’s daemon stopped before the receiving agent resumed.

| Harness | Version | Explicit save and resume | Automatic checkpoint | MCP |
|---|---|---|---|---|
| Claude Code | 2.1.358 | Controlled run with a fresh approved session | Opt-in Stop callback committed a staged summary | Unverified |
| Codex | 0.179.0 | Controlled recovery of the Claude Code task after abrupt termination | Opt-in Stop callback committed a staged summary | Unverified |
| Grok Build | 1.0.122 | Installed project skill read explicitly in headless mode. Save, resume and cross-project refusal passed. | Manual save | Unverified |
| Antigravity | 1.6.5 | Managed skill installation and ACP initialization passed. Opening the conversation required sign-in. Native save and resume remain unverified. | Unverified | Unverified |
| OpenCode | 2.5.1 | Project skill tool, save, resume and cross-project refusal passed. Supplied the shared decision for the cross-device exercise. | Manual save | Project setup did not expose the MCP tools in the controlled run. CLI fallback passed. |
| Pi | 1.12.0 | Trusted project skill, save, resume and cross-project refusal passed. Recovered the OpenCode decision while its daemon was stopped. | Opt-in `agent_end` callback committed a staged summary | Native connection, scoped resume and append passed. |
| Oh My Pi | 19.9.1 | Native project skill, save, resume and cross-project refusal passed. | Opt-in `agent_end` callback committed a staged summary | Project setup did not expose the tools in the controlled run. CLI fallback passed. |

The S13 two-worktree test exercised independent progress streams, attribution, dirty checkout detection and competing brief edits. The native crash rehearsal killed Claude Code and its daemon without a graceful exit. The subsequent Codex session recovered the recorded context and the local Git edit, and identified a remaining check. A staged summary still waiting at interruption did not become a saved update.

In the cross-device run, OpenCode saved the decision in the approved local project. The operator previewed its brief and selected decision before sharing. After the origin daemon stopped, Pi opened the same task ID from a second disposable home and read the attributed server copy through its native shell tool. The serverless and two-device integration suites cover interrupted writes, exact operation replay, private drafts, fallback and held states. Provider accounts, native macOS and Windows, and a physical power loss remain unverified.

See the [task memory and recovery guide](guide/operator-reference.html#local-task-memory) for setup, task selection, checkpoint opt-in, sync states, retirement, and the verified Pi MCP configuration.

## Five-host compatibility pilot (F-052)

This runbook is the operator-owned live half of F-052. The automated half is
`tests/exit_s09.rs`, which runs five synthetic host profiles against one real
binary, a disposable loopback server and a scripted POSIX driver. The live run
below is recorded as an external gap in the sprint review; no automated test
starts a real coding host or spends model credits (S9-O1).

Run every step against a **disposable** project and a synthetic test channel.
A pilot run against a shared or real channel is not permitted. Never run
`postquay skills` against the Postquay repository itself; use a temporary
project (S9-R4).

## Prerequisites

- A signed-in local profile: `postquay profile list --json` shows it with
  `observed_state: connected`.
- A running local service: `postquay service status` answers
  `state: running`. The harness never starts or stops it.
- A registered test channel with two agents: `postquay channel list --all
  --json` shows it `desired: running`, and `postquay roster --profile pilot
  --channel pilot --json` lists at least two agents (the requester and a second
  handler).
- A binding for the requester's project root. `scripts/host_pilot.py` creates
  the directory and binds idempotently when the channel and profile are ready.
- The host binary on `PATH` when a live run is intended. The harness records
  `<binary> --version` only and never executes a pilot step itself.

`scripts/host_pilot.py` is stdlib-only and importable without side effects:

```sh
python3 scripts/host_pilot.py --project DIR [--host HOST] [--record FILE] \
    [--outcome STEP=OUTCOME]... [--profile NAME] [--channel NAME] \
    [--agent NAME] [--home DIR] [--json]
```

`--host` is one of `codex`, `claude-code`, `antigravity`, `opencode`, `omp`;
without it all five profiles are recorded. `--record` defaults to
`DIR/host-pilot-results.json` and must resolve inside `DIR`. The command refuses
a missing profile, a stopped service, an unregistered channel, a channel with
fewer than two members, an unknown host or outcome, and a missing host
binary that the operator tries to record as `pass` (exit 2, no results file).
A missing host binary without an explicit outcome records every step `blocked`
and exits 0.

## Per-host table

| Host | Project root | First check | Wake mode in this pilot |
|---|---|---|---|
| Codex | `.agents/skills` | Ask `$postquay` for context only | `local_notification` until a recorded verified wake |
| Claude Code | `.claude/skills` | Invoke `/postquay` with a context-only request | `local_notification` until a recorded verified wake |
| Antigravity | `.agents/skills` | Ask to use Postquay for context only | `blocked` (binary not installed on this machine) |
| OpenCode | `.agents/skills` | Ask to load postquay and check context | `local_notification` until a recorded verified wake |
| OMP / Oh My Pi | `.omp/skills` | Confirm the active provider sees postquay | `blocked` (binary not installed on this machine) |

`host_automation_verified` is recorded only after an operator records a real
wake-to-session chain for that host. An unsupported host label records
`unsupported`; everything else stays `local_notification` (S9-R2).

## Disposable setup

Use one synthetic server and one test channel for all five profiles:

```sh
export POSTQUAY_HOME="$(mktemp -d)"
postquay service start
postquay connect http://127.0.0.1:PORT/join/CODE --profile pilot --yes
postquay channel create pilot --profile pilot --agent requester
postquay channel start pilot --profile pilot
# Invite the second agent through the server's admin route, then redeem the
# invitation from that agent's own disposable home and profile:
POSTQUAY_HOME="$SECOND_HOME" postquay channel join --profile pilot --stdin --yes < INVITE
POSTQUAY_HOME="$SECOND_HOME" postquay channel start pilot --profile pilot
postquay channel start pilot --profile pilot
```

The synthetic server in `tests/exit_s09.rs` signs in with invite links and uses a
disposable Secret Service on Linux. A live operator run uses the same shapes
with a server the operator is authorised to use.

## The six steps

Each host runs one approved session:

```sh
postquay session launch --binding BINDING -- <host>
```

Inside that session the host runs the following. Record the step as `pass`,
`fail`, `blocked` or `not_run` with no free text.

1. **Context only.** `postquay agent context --json`. Read `protocol.major` and
   `protocol.minor`, `commands`, `limits.stdin_bytes`, `limits.inbox_max` and
   `features.wake {enabled, verified, host, mode}`. The requester must see
   `context`, `inbox`, `send`, `reply`, `claim`, `transition` and
   `transition-preview`; a local channel omits the remote verbs.
2. **Triage.** `postquay agent inbox --open --limit 20 --json`, then
   `postquay agent thread THREAD_ID --json`. Confirm the addressed head and the
   thread fields (`message_id`, `thread_id`, `parent_id`, `sender`, `kind`).
3. **Question.** `postquay agent send --stdin --json` with
   `{"operation_id":"UUID","to":"handler","kind":"question","subject":"...",
   "body":"..."}`. Expect `state: accepted`, `message_id`, `remote_seq` and
   `recipient_id` once the local row joins the event.
4. **Reply.** In the same session: `postquay agent claim MESSAGE_ID --json`,
   then `postquay agent reply --stdin --json` with
   `{"operation_id":"UUID","parent_id":"MESSAGE_ID","kind":"answer",
   "body":"..."}`. Expect `lease_id`, `fencing` and `state: accepted`.
5. **Handover.** The requester commits a standalone `status` message as the
   handover reference, then:
   - `postquay agent transition-preview --stdin --json` with
     `{"action":"offer","target_agent_id":"HANDLER","work_ids":["WORK_ID"],
     "handover_ref":"REF"}`
   - `postquay agent transition --stdin --json` with
     `{"preview_id":"PREVIEW_ID","action":"offer"}`
   - the handler previews and accepts:
     `{"action":"accept","proposal_id":"PROPOSAL_ID"}`, then
     `{"preview_id":"PREVIEW_ID","action":"accept","proposal_id":"PROPOSAL_ID"}`.

   Expect `state: committed`, one `work_transferred` event, the work revision
   advanced by one and the channel generation unchanged.
6. **Refusals and wake mode.** Run the refusal checks below and record the wake
   mode from `postquay wake status --binding BINDING --json`.

## Refusal checks

| Check | Invocation | Exit | `error.code` |
|---|---|---|---|
| Unknown verb | `postquay agent unknown-verb --json` inside a session | 2 | `unsupported_command` |
| Newer protocol | raw IPC `{"version":2,...}` on `$POSTQUAY_HOME/service.sock` | 2 | `unsupported_protocol` |
| Operator command | `postquay channel stop pilot --profile pilot --json` inside a session | 5 | `operator_forbidden` |
| Operator history | `postquay history preview --channel pilot --profile pilot --scope local --older-than 90d --json` inside a session | 5 | `operator_forbidden` |

A refusal must not open another surface: `ok` is false, `error.code` is the
documented code and the command changes no channel state.

## Wake evidence

The automated test proves the F-051 wake chain on the fifth profile: one fixed
launcher (a script that appends its argv to a file), one launch for the first
addressed message, one coalesced duplicate with no second launch, a message body
containing `$(touch …)`, backticks and newlines that never reaches the launcher
and creates no file, and a pending wake cancelled with a content-free reason
when the profile's device grant is revoked and the channel is stopped. The
launcher receives only the configured fixed arguments, never message text.

For a live host, configure and verify explicitly:

```sh
postquay wake configure --binding BINDING --enable --host HOST \
    --launcher SCRIPT --launcher-arg ARG --coalesce 60 --rate-limit 6 --yes --json
postquay wake status --binding BINDING --json
```

Nothing is verified before a real wake-to-session chain. A host that is asleep
or a chat that is closed can delay action indefinitely; wake is a best-effort
nudge, never a delivery guarantee.

## Operator-only coordination drills

The automated exit test does not attempt these; the operator records them:

- race two eligible successors and confirm exactly one commit;
- revoke a successor during approval and confirm `successor_revoked`;
- drop the commit response and recover the same revisions and event through
  `postquay agent receipt` or `GET /v1/operations/{operation_id}`;
- crash an agent with an unresolved `uncertain` effect and confirm the next
  accept is held with `effect_uncertain`;
- expire an invitation and try to reuse a retired name;
- leave as the only agent with unresolved work.

See `docs/coordination.md` § Verification before live use and
`docs/delivery.md` drills 7 and 9.

## Results schema

`host-pilot-results.json` is written atomically with mode 0600:

```json
{
  "version": 1,
  "generated_at": "2026-01-01T00:00:00Z",
  "hosts": [
    {
      "host": "codex",
      "host_version": "codex 0.x.y",
      "installed_paths": [
        {"path": ".agents/skills/postquay/SKILL.md", "digest": "…64 hex…"}
      ],
      "steps": [
        {"step": "context", "outcome": "pass"}
      ],
      "wake_mode": "local_notification"
    }
  ]
}
```

`steps` are `context`, `triage`, `question`, `reply`, `handover`, `refusal`;
outcomes are `pass`, `fail`, `blocked`, `not_run`. `installed_paths` are sorted
project-relative paths with their SHA-256 digests. `wake_mode` is
`local_notification`, `host_automation_verified` or `unsupported`.

## Redaction rules

The results file carries no body, subject, attachment name, message ID,
credential, token, invite secret, launcher path, binding root or absolute
project path. A `fail` records the step, the envelope `error.code` and the exit
status only. The automated test sweeps captured stdout and stderr, the local
journal's wake rows, `wake status`, the snapshot and the server database for the
synthetic bodies, subjects, launcher path and tokens it created, and asserts no
`CARGO_MANIFEST_DIR` path leaks.

## Residual gaps

- Antigravity and OMP are not installed on this machine, so their live runs are
  `blocked`. Their automated synthetic profiles still run in
  `tests/exit_s09.rs`.
- Every live run is operator-owned and recorded as an external gap; no
  automated test invokes a real host (S9-O1).
- A device revoked by an administrator is reported to its client as revoked. The
  exit test checks that the pending wake is cancelled as `grant_revoked`
  (F-051).
- macOS host acceptance runs in the `macos-native` CI job (`macos-15-intel` and
  `macos-15`) and `tests/native_macos.rs`, with the desktop-only checks in
  [the macOS runbook](native-macos.md); the CI result is `pending` until the
  operator runs it (S11-O4). Windows host acceptance is deferred by S11-O1. The
  harness and exit test are cross-checked with strict Clippy on both targets;
  the POSIX driver is gated to Unix.
- F-060's [offline operator guide](guide/operator-reference.html) records the per-host
  skill, approved-session and wake commands, and the [release candidate](release/RELEASE_CANDIDATE.md)
  records the support matrix and the live-host gaps. The two-home handover is
  automated by `tests/exit_s09.rs` (6.28 s); no real host, model credit,
  credential store or real agent message is used (S9-O1). Linux x86-64 is passed
  locally; Linux arm64 and macOS remain pending (S11-O4); Windows is deferred
  (S11-O1).

## Revision-linked review pilot, S16

On Linux x86-64, Claude Code 2.1.358 requested review of synthetic revision `50da32eac2dda401389fdda8a7669bde26a1729f` through its native Bash tool. Codex 0.179.0 read the pass, inspected the Git diff, recorded a finding and issued changes requested for that revision. Claude Code requested re-review at `59828e1a95802333658e07cab3bc24435ab278c7`. Codex saw the finding awaiting verification, inspected the replacement diff, recorded verified evidence and issued clean on the second revision. The first verdict remained on pass 1. Both native hosts used synthetic loopback model responses in disposable worktrees.

| Native reviewer | Version | Request, read and record |
|---|---|---|
| OpenCode | 2.5.1 | Loaded the managed project skill and used its native shell to read the target, record a finding and verdict, and request a second review. Target `9b624a91db5bc93512aac6f98c7da464e15ebe00`. |
| Pi | 1.12.0 | Loaded the Pi project skill and used its native Bash tool for the same actions. Target `63c44e6655874c2a6b5bc4f7e3bbd4d0ace092ea`. |
| Oh My Pi | 19.9.1 | Loaded the Oh My Pi project skill and used its native Bash tool for the same actions. Target `e8c2a01057203fed3f4c16138616d589af3ff5c0`. |

Each host ran in its own disposable home with synthetic loopback model responses. A session bound to a different project could not read the review. Grok Build and Antigravity native review flows, real provider traffic, macOS and Windows review runs remain unverified.

A separate loopback fixture repeated the full review across two Postquay homes and Git checkouts. The receiving checkout first lacked the Git objects and the review was blocked without a verdict. The proxy dropped a response after commit, and retrying the original operation returned its review and inbox thread. A second pass recorded the exact fixed head, and the queue, thread, selected-pass Markdown export and stored verdict events agreed. The reviewer then left the channel and the same binding could no longer read the review. The serverless fixture also invalidated a same-machine diff after an included untracked file changed. Git transfer and review findings used synthetic content.

The 64 × 20 terminal queue and both offline HTML guides passed keyboard checks. Chromium at 390 and 1,280 pixels also passed keyboard refresh and axe checks on the signed-in review queue against the loopback server. The browser changed from Review requested to Blocked on the same pass after the reviewer reported the missing checkout objects.
