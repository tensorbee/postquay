#!/usr/bin/env python3
"""F-052 five-host compatibility pilot harness (operator runbook support).

The harness prepares a disposable project, installs the bundled skill for one
host through F-050, records the host binary's version, prints the exact
`session launch` command and the six runbook steps, and writes a content-free
results file into the operator-named project directory.

It never launches a coding host and never spends model credits (S9-O1): the
only host invocation is `<binary> --version`, and there is no flag that would
send a prompt or a message. It never starts or stops the local service. All
host, message and wake values are synthetic and disposable; the results file
carries outcomes, versions, project-relative paths, digests and timestamps
only (S9-R8).

Usage:
    python3 scripts/host_pilot.py --project DIR [--host HOST] [--record FILE]
                                  [--outcome STEP=OUTCOME]... [--profile NAME]
                                  [--channel NAME] [--agent NAME] [--home DIR]
                                  [--json]

`--record` defaults to `DIR/host-pilot-results.json` and must resolve inside
`DIR` (S9-R2). A missing host binary records every step `blocked` and exits 0;
an explicit outcome for a missing binary is refused. The harness never starts
or stops the service and never launches a coding host (S9-O1).

The module is importable without side effects.
"""

from __future__ import annotations

import argparse
import datetime
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

RESULTS_NAME = "host-pilot-results.json"
RESULTS_VERSION = 1
GENERATED_AT_FORMAT = "%Y-%m-%dT%H:%M:%SZ"

# The fixed label-to-binary map from docs/agents.md. A host profile is a label
# plus a project root; the automated path never needs the host binary.
HOSTS = (
    ("codex", "codex"),
    ("claude-code", "claude"),
    ("antigravity", "antigravity"),
    ("opencode", "opencode"),
    ("omp", "omp"),
)
HOST_BINARIES = dict(HOSTS)
HOST_LABELS = tuple(label for label, _ in HOSTS)

STEPS = ("context", "triage", "question", "reply", "handover", "refusal")
OUTCOMES = ("pass", "fail", "blocked", "not_run")
WAKE_MODES = ("local_notification", "host_automation_verified", "unsupported")

DEFAULT_PROFILE = "pilot"
DEFAULT_CHANNEL = "pilot"
DEFAULT_AGENT = "requester"
DEFAULT_SECOND_AGENT = "handler"

MAX_VERSION_CHARS = 120
POSTQUAY_TIMEOUT_SECONDS = 60
HOST_VERSION_TIMEOUT_SECONDS = 10

# The six runbook steps, in order. Each prompt names the exact command surface
# the operator asks the host to use and the envelope keys to check.
STEP_PROMPTS = {
    "context": (
        "Ask the host to load the postquay skill and report context only: "
        "`agent context --json`. Record `protocol.major`, `protocol.minor`, "
        "`commands`, `limits` and `features`."
    ),
    "triage": (
        "Ask the host to triage: `agent inbox --open --limit 20 --json`, then "
        "`agent thread THREAD_ID --json`. Record the addressed summaries only."
    ),
    "question": (
        "Ask the host to send one synthetic question with structured stdin: "
        '`agent send --stdin --json` carrying {"operation_id","to","kind":'
        '"question","subject","body"}. Record `operation_id`, `message_id` and '
        "`state`."
    ),
    "reply": (
        "Ask the host to reply with an answer: `agent reply --stdin --json` "
        'carrying {"operation_id","parent_id","kind":"answer","body"}. Record '
        "`message_id` and `state`."
    ),
    "handover": (
        "Ask the host to commit a standalone `status` message as the handover "
        "reference, then `agent transition-preview --stdin --json` and "
        "`agent transition --stdin --json` (action `offer`); the second agent "
        "previews and accepts (action `accept`) and commits. Record "
        '`state:"committed"`, the new work revision, `handover_ref` and the '
        "single `work_transferred` event."
    ),
    "refusal": (
        "Run the refusal checks inside the session: an unknown verb "
        "(`agent unknown-verb --json`) answers `unsupported_command` at exit 2; "
        "a raw IPC request with `version: 2` answers `unsupported_protocol` at "
        "exit 2 before dispatch; an operator command (`channel stop`) answers "
        "`operator_forbidden` at exit 5; `history preview` answers "
        "`operator_forbidden` at exit 5. Then record the wake mode."
    ),
}


class PilotError(Exception):
    """A refusal the operator must resolve before a run can record results."""


def host_binary(host: str) -> str:
    """The fixed label-to-binary map. An unknown label is a refusal."""
    try:
        return HOST_BINARIES[host]
    except KeyError:
        raise PilotError(
            "unknown host label %r; expected one of %s"
            % (host, ", ".join(HOST_LABELS))
        ) from None


def postquay_binary() -> str:
    binary = shutil.which("postquay")
    if not binary:
        raise PilotError(
            "postquay is not on PATH; run the harness from a checkout with the "
            "built binary on PATH"
        )
    return binary


def run_command(argv, *, timeout=POSTQUAY_TIMEOUT_SECONDS, env=None):
    """Run one bounded command and return (exit code, stdout, stderr)."""
    try:
        completed = subprocess.run(
            argv,
            capture_output=True,
            text=True,
            timeout=timeout,
            env=env,
        )
    except FileNotFoundError:
        raise PilotError("command not found: %s" % (argv[0],)) from None
    except subprocess.TimeoutExpired:
        raise PilotError("command timed out: %s" % (argv[0],)) from None
    return completed.returncode, completed.stdout, completed.stderr


def postquay_json(args, *, home=None):
    """Run `postquay ARGS --json` and return the parsed envelope."""
    binary = postquay_binary()
    env = dict(os.environ)
    if home:
        env["POSTQUAY_HOME"] = str(home)
    exit_code, stdout, stderr = run_command([binary] + list(args) + ["--json"], env=env)
    try:
        envelope = json.loads(stdout.strip() or "{}")
    except json.JSONDecodeError:
        raise PilotError(
            "postquay %s returned invalid JSON (exit %d)" % (" ".join(args), exit_code)
        ) from None
    if not isinstance(envelope, dict):
        raise PilotError("postquay %s returned a non-object envelope" % (" ".join(args),))
    return exit_code, envelope, stderr


def require_ok(args, *, home=None):
    exit_code, envelope, stderr = postquay_json(args, home=home)
    if envelope.get("ok") is not True:
        code = (envelope.get("error") or {}).get("code") or "unknown"
        raise PilotError(
            "postquay %s refused with %s (exit %d)" % (" ".join(args), code, exit_code)
        )
    data = envelope.get("data")
    return data if isinstance(data, dict) else {}


def prepare_project(project, *, profile, channel, agent, home):
    """Create the disposable workspace and its binding, or refuse clearly."""
    project = project.expanduser()
    if project.exists() and not project.is_dir():
        raise PilotError("project %s is not a directory" % (project,))
    project.mkdir(parents=True, exist_ok=True)
    try:
        os.chmod(project, 0o700)
    except OSError:
        pass

    profiles = require_ok(["profile", "list"], home=home).get("profiles") or []
    signed_in = [
        entry
        for entry in profiles
        if entry.get("name") == profile and entry.get("desired_state") == "signed_in"
    ]
    if not signed_in:
        raise PilotError(
            "no signed-in profile %r; run `postquay login --profile %s --origin URL` "
            "against the disposable server first" % (profile, profile)
        )
    if signed_in[0].get("observed_state") in ("reauth_required", "locked", "logged_out"):
        raise PilotError(
            "profile %r is %s; sign in again before the pilot"
            % (profile, signed_in[0].get("observed_state"))
        )

    channels = require_ok(["channel", "list", "--all"], home=home).get("channels") or []
    matching = [
        entry
        for entry in channels
        if entry.get("name") == channel and entry.get("profile") == profile
    ]
    if not matching:
        raise PilotError(
            "channel %r is not registered for profile %r; create it with "
            "`postquay channel create %s --profile %s --agent %s`"
            % (channel, profile, channel, profile, agent)
        )
    if matching[0].get("desired") != "running":
        raise PilotError(
            "channel %r is stopped; run `postquay channel start %s --profile %s`"
            % (channel, channel, profile)
        )

    # A remote pilot channel answers with the server roster under `agents`; a
    # local channel answers with `memberships`. Both shapes carry one entry per
    # member, and `bind` below proves the requested agent is a local membership.
    roster = require_ok(
        ["roster", "--profile", profile, "--channel", channel], home=home
    )
    members = roster.get("agents") or roster.get("memberships") or []
    if len(members) < 2:
        raise PilotError(
            "channel %r has one agent; the pilot needs a second agent; invite and "
            "join it before the run" % (channel,)
        )
    if not any(entry.get("name") == agent for entry in members):
        raise PilotError(
            "agent %r is not a member of channel %r" % (agent, channel)
        )

    data = require_ok(
        [
            "bind",
            str(project),
            "--channel",
            channel,
            "--agent",
            agent,
            "--profile",
            profile,
        ],
        home=home,
    )
    binding = data.get("binding")
    if not isinstance(binding, str) or not binding:
        raise PilotError("postquay bind returned no binding ID")
    return project, binding


def require_service(home):
    """The harness never starts or stops the service; it only checks it."""
    data = require_ok(["service", "status"], home=home)
    if data.get("state") != "running":
        raise PilotError(
            "the local service is not running (%s); run `postquay service start` "
            "before the pilot; the harness never starts or stops it"
            % (data.get("state") or "unknown",)
        )


def install_skills(project, host, *, home):
    """Install the bundled skill for one host and record project-relative paths."""
    data = require_ok(
        ["skills", "install", "--host", host, "--project", str(project)],
        home=home,
    )
    installed = []
    for root in data.get("roots") or []:
        for skill in root.get("skills") or []:
            for entry in skill.get("files") or []:
                path = entry.get("path")
                digest = entry.get("digest")
                if not isinstance(path, str) or not isinstance(digest, str):
                    raise PilotError("skills install returned an incomplete file entry")
                relative = Path(path)
                if relative.is_absolute() or ".." in relative.parts:
                    raise PilotError(
                        "skills install returned a non-relative path %r" % (path,)
                    )
                installed.append({"path": path, "digest": digest})
    if not installed:
        raise PilotError("skills install returned no installed files for %r" % (host,))
    installed.sort(key=lambda item: item["path"])
    return installed


def redact_version(text: str) -> str:
    """One bounded, control-free version line from the host binary."""
    line = (text or "").splitlines()[0] if (text or "").splitlines() else ""
    line = re.sub(r"[\x00-\x1f\x7f]", " ", line).strip()
    return line[:MAX_VERSION_CHARS]


def host_version(host):
    """Resolve the host binary and record `<binary> --version` only.

    The host binary is never invoked for a pilot step. A missing binary is
    `blocked`, never `fail` (S9-O1).
    """
    binary = host_binary(host)
    path = shutil.which(binary)
    if not path:
        return None, False
    try:
        exit_code, stdout, stderr = run_command(
            [path, "--version"], timeout=HOST_VERSION_TIMEOUT_SECONDS
        )
    except PilotError:
        return None, True
    if exit_code != 0:
        return None, True
    version = redact_version(stdout or stderr)
    return (version or None), True


def wake_mode(host, binding, *, home):
    """Map `wake status` to the documented content-free wake mode."""
    data = require_ok(["wake", "status", "--binding", binding], home=home)
    bindings = data.get("bindings") or []
    if not bindings:
        raise PilotError("wake status returned no binding block for %s" % (binding,))
    status = bindings[0]
    configured_host = status.get("host")
    failures = status.get("failures") or []
    unsupported = any(
        failure.get("failure_class") == "unsupported_host" for failure in failures
    )
    if configured_host == host and unsupported:
        return "unsupported"
    if (
        configured_host == host
        and status.get("mode") == "host"
        and status.get("verified") is True
    ):
        return "host_automation_verified"
    return "local_notification"


def step_outcomes(host, available, overrides):
    """Six steps with one of pass/fail/blocked/not_run and no free text."""
    if not available:
        blocked = [name for name in overrides]
        if blocked:
            raise PilotError(
                "host %r is not installed; its steps are recorded blocked and "
                "cannot be overridden (%s)"
                % (host, ", ".join(sorted(blocked)))
            )
        default = "blocked"
    else:
        default = "not_run"
    return [
        {"step": step, "outcome": overrides.get(step, default)} for step in STEPS
    ]


def parse_outcomes(values):
    overrides = {}
    for value in values or []:
        if "=" not in value:
            raise PilotError("--outcome must be STEP=OUTCOME, got %r" % (value,))
        step, outcome = value.split("=", 1)
        if step not in STEPS:
            raise PilotError(
                "unknown step %r; expected one of %s" % (step, ", ".join(STEPS))
            )
        if outcome not in OUTCOMES:
            raise PilotError(
                "unknown outcome %r; expected one of %s"
                % (outcome, ", ".join(OUTCOMES))
            )
        overrides[step] = outcome
    return overrides


def results_path(project, record):
    """The results file lives in the operator-named project directory (S9-R2)."""
    if record is None:
        return project / RESULTS_NAME
    path = Path(record).expanduser()
    if not path.is_absolute():
        path = project / path
    resolved = path.resolve()
    if not resolved.is_relative_to(project.resolve()):
        raise PilotError(
            "--record must name a file inside the pilot project directory, never "
            "the repository or a state directory"
        )
    return resolved


def write_results(path, results):
    """Write the results atomically at owner-only mode on Unix."""
    path.parent.mkdir(parents=True, exist_ok=True)
    text = json.dumps(results, indent=2, sort_keys=False) + "\n"
    handle, temporary = tempfile.mkstemp(
        prefix=".host-pilot-", suffix=".json", dir=str(path.parent)
    )
    try:
        with os.fdopen(handle, "w", encoding="utf-8") as stream:
            stream.write(text)
            stream.flush()
            os.fsync(stream.fileno())
        try:
            os.chmod(temporary, 0o600)
        except OSError:
            pass
        os.replace(temporary, path)
    except BaseException:
        try:
            os.unlink(temporary)
        except OSError:
            pass
        raise


def session_launch_command(binding, host):
    return "postquay session launch --binding %s -- %s" % (
        binding,
        host_binary(host),
    )


def pilot(project, *, hosts, record, outcomes, profile, channel, agent, home):
    """Run the harness and return the results object."""
    prepared, binding = prepare_project(
        project,
        profile=profile,
        channel=channel,
        agent=agent,
        home=home,
    )
    require_service(home)

    generated_at = datetime.datetime.now(datetime.timezone.utc).strftime(
        GENERATED_AT_FORMAT
    )
    rows = []
    for host in hosts:
        installed = install_skills(prepared, host, home=home)
        version, available = host_version(host)
        mode = wake_mode(host, binding, home=home)
        rows.append(
            {
                "host": host,
                "host_version": version,
                "installed_paths": installed,
                "steps": step_outcomes(host, available, outcomes),
                "wake_mode": mode,
            }
        )

    results = {
        "version": RESULTS_VERSION,
        "generated_at": generated_at,
        "hosts": rows,
    }
    path = results_path(prepared, record)
    write_results(path, results)
    return prepared, binding, results, path


def summary(path, binding, results):
    lines = [
        "F-052 five-host pilot results: %s" % (path,),
        "generated_at: %s" % (results["generated_at"],),
        "",
    ]
    for row in results["hosts"]:
        lines.append(
            "%s · version %s · wake %s"
            % (row["host"], row["host_version"] or "blocked", row["wake_mode"])
        )
        lines.append("  launch: %s" % (session_launch_command(binding, row["host"]),))
        for step in STEPS:
            outcome = next(
                (item["outcome"] for item in row["steps"] if item["step"] == step),
                "not_run",
            )
            lines.append("  %-8s %s" % (step, outcome))
            lines.append("    %s" % (STEP_PROMPTS[step],))
        lines.append("")
    return "\n".join(lines).rstrip() + "\n"


def build_parser():
    parser = argparse.ArgumentParser(
        prog="host_pilot.py",
        description=(
            "Prepare and record a disposable five-host pilot. The harness never "
            "launches a coding host; the only host invocation is --version."
        ),
    )
    parser.add_argument(
        "--project",
        required=True,
        help="the operator-named disposable project directory",
    )
    parser.add_argument(
        "--host",
        choices=HOST_LABELS,
        help="record one host instead of all five",
    )
    parser.add_argument(
        "--record",
        help="results file inside the project (default %s)" % (RESULTS_NAME,),
    )
    parser.add_argument(
        "--outcome",
        action="append",
        default=[],
        metavar="STEP=OUTCOME",
        help="record one operator outcome: pass, fail, blocked or not_run",
    )
    parser.add_argument("--profile", default=DEFAULT_PROFILE)
    parser.add_argument("--channel", default=DEFAULT_CHANNEL)
    parser.add_argument("--agent", default=DEFAULT_AGENT)
    parser.add_argument(
        "--home",
        help="POSTQUAY_HOME for the disposable local service",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="print the results object instead of the operator summary",
    )
    return parser


def main(argv=None):
    parser = build_parser()
    try:
        arguments = parser.parse_args(argv)
    except SystemExit as exit_error:
        # argparse already printed the usage error; keep one exit contract.
        return int(exit_error.code or 0)
    try:
        hosts = (arguments.host,) if arguments.host else HOST_LABELS
        overrides = parse_outcomes(arguments.outcome)
        project, binding, results, path = pilot(
            Path(arguments.project),
            hosts=hosts,
            record=arguments.record,
            outcomes=overrides,
            profile=arguments.profile,
            channel=arguments.channel,
            agent=arguments.agent,
            home=arguments.home,
        )
    except PilotError as error:
        print("host pilot refused: %s" % (error,), file=sys.stderr)
        return 2
    if arguments.json:
        print(json.dumps(results, indent=2))
    else:
        print(summary(path, binding, results), end="")
    return 0


if __name__ == "__main__":
    sys.exit(main())
