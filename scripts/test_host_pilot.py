#!/usr/bin/env python3
"""Unit tests for the F-052 five-host pilot harness.

The harness is driven against stub executables on PATH: a stub `postquay` that
returns fixed envelopes and a stub host binary that writes a marker if it is
ever executed with a pilot step. No real coding host, model credit, channel,
credential or identity provider is used (S9-O1).
"""

from __future__ import annotations

import contextlib
import datetime
import hashlib
import importlib.util
import io
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).parent))
import host_pilot  # noqa: E402

SCRIPT = Path(__file__).with_name("host_pilot.py")
BINDING = "11111111-1111-4111-8111-111111111111"
HOSTS = ("codex", "claude-code", "antigravity", "opencode", "omp")
ROOTS = {
    "codex": ".agents/skills",
    "antigravity": ".agents/skills",
    "opencode": ".agents/skills",
    "claude-code": ".claude/skills",
    "omp": ".omp/skills",
}
SKILLS = ("postquay", "postquay-coordinator")
FILES = ("SKILL.md", "agents/openai.yaml")


def expected_paths(host):
    root = ROOTS[host]
    return sorted(
        "%s/%s/%s" % (root, skill, file) for skill in SKILLS for file in FILES
    )


def digest_for(path):
    return hashlib.sha256(path.encode("utf-8")).hexdigest()


STUB_POSTQUAY = r'''#!/usr/bin/env python3
"""A stub `postquay` that returns fixed envelopes for the pilot harness."""
import json
import os
import sys

ROOTS = {
    "codex": ".agents/skills",
    "antigravity": ".agents/skills",
    "opencode": ".agents/skills",
    "claude-code": ".claude/skills",
    "omp": ".omp/skills",
}
SKILLS = ("postquay", "postquay-coordinator")
FILES = ("SKILL.md", "agents/openai.yaml")


def emit(data=None, ok=True, code=None, exit_code=0):
    body = {"version": 1, "ok": ok, "request_id": "stub"}
    if ok:
        body["data"] = {} if data is None else data
    else:
        body["error"] = {"code": code, "retryable": False}
    print(json.dumps(body))
    sys.exit(exit_code)


args = sys.argv[1:]
if args and args[-1] == "--json":
    args = args[:-1]


def flag(name, default=None):
    if name in args:
        index = args.index(name)
        if index + 1 < len(args):
            return args[index + 1]
    return default


if args[:2] == ["service", "status"]:
    emit({"state": os.environ.get("STUB_SERVICE", "running")})
elif os.environ.get("STUB_SERVICE", "running") != "running" and args[:1] in (
    ["profile"],
    ["channel"],
    ["roster"],
    ["bind"],
):
    emit(ok=False, code="service_unavailable", exit_code=4)
elif args[:2] == ["profile", "list"]:
    if os.environ.get("STUB_NO_PROFILE") == "1":
        emit({"profiles": []})
    emit({"profiles": [
        {"name": "pilot", "desired_state": "signed_in", "observed_state": "connected"},
    ]})
elif args[:3] == ["channel", "list", "--all"]:
    if os.environ.get("STUB_NO_CHANNEL") == "1":
        emit({"profiles": [], "channels": []})
    emit({"profiles": [], "channels": [
        {"name": "pilot", "profile": "pilot", "desired": "running",
         "observed": "running", "channel_id": "22222222-2222-4222-8222-222222222222"},
    ]})
elif args[:1] == ["roster"]:
    agents = [
        {"agent_id": "33333333-3333-4333-8333-333333333333", "name": "requester",
         "agent": "requester", "binding_count": 1},
    ]
    if os.environ.get("STUB_ONE_AGENT") != "1":
        agents.append(
            {"agent_id": "44444444-4444-4444-8444-444444444444", "name": "handler",
             "agent": "handler", "binding_count": 0}
        )
    emit({"channel_id": "22222222-2222-4222-8222-222222222222",
          "channel": "pilot", "profile": "pilot",
          "profile_id": "55555555-5555-4555-8555-555555555555",
          "agents": agents})
elif args[:1] == ["bind"]:
    emit({"binding": "11111111-1111-4111-8111-111111111111",
          "channel": "pilot", "agent": "requester", "root": args[1]})
elif args[:2] == ["skills", "install"]:
    error = os.environ.get("STUB_INSTALL_ERROR")
    if error:
        emit(ok=False, code=error, exit_code=6)
    host = flag("--host")
    project = flag("--project")
    root = ROOTS[host]
    skills = []
    for skill in SKILLS:
        files = []
        for name in FILES:
            path = "%s/%s/%s" % (root, skill, name)
            digest = __import__("hashlib").sha256(path.encode()).hexdigest()
            files.append({"path": path, "action": "installed",
                          "digest": digest})
        skills.append({"skill": skill, "version": "0.1.0+stub", "files": files})
    emit({"project": project, "version": "0.1.0+stub", "digest": "stub",
          "state": "installed",
          "roots": [{"root": root, "hosts": [host], "state": "installed",
                     "skills": skills}]})
elif args[:2] == ["wake", "status"]:
    kind = os.environ.get("STUB_WAKE", "local")
    host = os.environ.get("STUB_WAKE_HOST", "codex")
    failures = []
    if kind == "local":
        block = {"binding_id": "11111111-1111-4111-8111-111111111111",
                 "host": None, "mode": "local", "enabled": False,
                 "configured": False, "verified": False, "failures": failures}
    elif kind == "host-verified":
        block = {"binding_id": "11111111-1111-4111-8111-111111111111",
                 "host": host, "mode": "host", "enabled": True,
                 "configured": True, "verified": True, "failures": failures}
    elif kind == "host-unverified":
        block = {"binding_id": "11111111-1111-4111-8111-111111111111",
                 "host": host, "mode": "host", "enabled": True,
                 "configured": True, "verified": False, "failures": failures}
    elif kind == "unsupported":
        failures = [{"failure_class": "unsupported_host"}]
        block = {"binding_id": "11111111-1111-4111-8111-111111111111",
                 "host": host, "mode": "host", "enabled": True,
                 "configured": True, "verified": False, "failures": failures}
    else:
        emit(ok=False, code="invalid_request", exit_code=2)
    emit({"bindings": [block]})
else:
    emit(ok=False, code="stub_unsupported", exit_code=2)
'''

STUB_HOST = r'''#!/usr/bin/env python3
"""A stub host binary that records every invocation."""
import os
import sys

with open(os.environ["STUB_HOST_LOG"], "a", encoding="utf-8") as log:
    log.write(" ".join(sys.argv[1:]) + "\n")
if sys.argv[1:] != ["--version"]:
    with open(os.environ["STUB_HOST_MARKER"], "w", encoding="utf-8") as marker:
        marker.write("pilot-step")
print("stub-version-1")
'''


class HarnessTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.bin = self.root / "bin"
        self.bin.mkdir()
        self.write_executable(self.bin / "postquay", STUB_POSTQUAY)
        self.host_log = self.root / "host.log"
        self.host_marker = self.root / "host.marker"
        self.project = self.root / "project"
        # Only the stub binaries. The folder of the interpreter may hold an
        # installed codex or claude too, and no test may find one (S9-O1).
        self.environment = {
            "PATH": str(self.bin),
            "STUB_HOST_LOG": str(self.host_log),
            "STUB_HOST_MARKER": str(self.host_marker),
        }

    def write_executable(self, path, text):
        # The stubs name the interpreter, because it is not on their PATH.
        text = text.replace("/usr/bin/env python3", sys.executable, 1)
        path.write_text(text, encoding="utf-8")
        path.chmod(0o700)

    def install_host_stub(self, name):
        self.write_executable(self.bin / name, STUB_HOST)

    def run_harness(self, arguments, extra_environment=None):
        environment = dict(self.environment)
        environment.update(extra_environment or {})
        stdout = io.StringIO()
        stderr = io.StringIO()
        with mock.patch.dict(os.environ, environment, clear=False):
            with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
                code = host_pilot.main(list(arguments))
        return code, stdout.getvalue(), stderr.getvalue()

    def results(self):
        path = self.project / "host-pilot-results.json"
        self.assertTrue(path.exists(), "the results file was written")
        return json.loads(path.read_text(encoding="utf-8"))

    def all_steps(self, outcome="pass"):
        return [
            argument
            for step in host_pilot.STEPS
            for argument in ("--outcome", "%s=%s" % (step, outcome))
        ]

    def host_invocations(self):
        if not self.host_log.exists():
            return []
        return self.host_log.read_text(encoding="utf-8").splitlines()

    # 1. Schema, installed paths, digests and redaction.
    def test_results_schema_paths_digests_and_redaction(self):
        self.install_host_stub("codex")
        code, stdout, stderr = self.run_harness(
            ["--project", str(self.project), "--host", "codex"]
            + self.all_steps()
        )
        self.assertEqual(code, 0, stderr)
        results = self.results()
        self.assertEqual(results["version"], 1)
        self.assertEqual(
            datetime.datetime.strptime(results["generated_at"], "%Y-%m-%dT%H:%M:%SZ")
            .tzinfo,
            None,
        )
        self.assertEqual(len(results["hosts"]), 1)
        row = results["hosts"][0]
        self.assertEqual(row["host"], "codex")
        self.assertEqual(row["host_version"], "stub-version-1")
        self.assertEqual(row["wake_mode"], "local_notification")
        self.assertEqual(
            [entry["path"] for entry in row["installed_paths"]],
            expected_paths("codex"),
        )
        for entry in row["installed_paths"]:
            self.assertFalse(Path(entry["path"]).is_absolute())
            self.assertEqual(entry["digest"], digest_for(entry["path"]))
            self.assertEqual(len(entry["digest"]), 64)
        self.assertEqual(
            row["steps"],
            [{"step": step, "outcome": "pass"} for step in host_pilot.STEPS],
        )

        text = (self.project / "host-pilot-results.json").read_text(encoding="utf-8")
        self.assertNotIn(str(self.project), text, "an absolute project path leaked")
        for forbidden in ("Synthetic", "launcher", "body", "subject", "token"):
            self.assertNotIn(forbidden, text)
        self.assertIn("codex", stdout)
        self.assertIn("stub-version-1", stdout)

    # 2. The host stub is invoked once with --version and never for a step.
    def test_the_host_binary_is_invoked_only_for_its_version(self):
        self.install_host_stub("codex")
        code, _, stderr = self.run_harness(
            ["--project", str(self.project), "--host", "codex"] + self.all_steps()
        )
        self.assertEqual(code, 0, stderr)
        self.assertEqual(self.host_invocations(), ["--version"])
        self.assertFalse(self.host_marker.exists(), "a pilot step launched the host")

    # 3. An incomplete disposable project is refused with a clear message.
    def test_an_incomplete_project_is_refused(self):
        self.install_host_stub("codex")
        for variable, fragment in (
            ("STUB_NO_PROFILE", "signed-in profile"),
            ("STUB_NO_CHANNEL", "channel 'pilot' is not registered"),
            ("STUB_ONE_AGENT", "second agent"),
        ):
            with self.subTest(variable=variable):
                if (self.project / "host-pilot-results.json").exists():
                    (self.project / "host-pilot-results.json").unlink()
                code, _, stderr = self.run_harness(
                    ["--project", str(self.project), "--host", "codex"],
                    {variable: "1"},
                )
                self.assertEqual(code, 2)
                self.assertIn(fragment, stderr)
                self.assertFalse(
                    (self.project / "host-pilot-results.json").exists(),
                    "a refusal wrote a results file",
                )
                self.assertEqual(self.host_invocations(), [])

    def test_a_stopped_service_is_refused_without_starting_it(self):
        self.install_host_stub("codex")
        code, _, stderr = self.run_harness(
            ["--project", str(self.project), "--host", "codex"],
            {"STUB_SERVICE": "stopped"},
        )
        self.assertEqual(code, 2)
        self.assertIn("service is not running", stderr)
        self.assertIn("never starts or stops", stderr)
        self.assertFalse((self.project / "host-pilot-results.json").exists())

    # 4. A missing host binary is blocked, not fail.
    def test_a_missing_host_binary_is_blocked(self):
        # Only the stub postquay is on PATH; codex is absent.
        code, _, stderr = self.run_harness(["--project", str(self.project), "--host", "codex"])
        self.assertEqual(code, 0, stderr)
        row = self.results()["hosts"][0]
        self.assertIsNone(row["host_version"])
        self.assertEqual(
            [entry["outcome"] for entry in row["steps"]],
            ["blocked"] * len(host_pilot.STEPS),
        )
        self.assertEqual(row["wake_mode"], "local_notification")

    def test_a_missing_host_binary_cannot_be_recorded_as_passing(self):
        code, _, stderr = self.run_harness(
            ["--project", str(self.project), "--host", "codex", "--outcome", "context=pass"]
        )
        self.assertEqual(code, 2)
        self.assertIn("not installed", stderr)
        self.assertFalse((self.project / "host-pilot-results.json").exists())

    # 5. Wake-mode mapping follows the documented rule.
    def test_wake_mode_is_local_until_verified(self):
        self.install_host_stub("codex")
        cases = {
            "local": "local_notification",
            "host-unverified": "local_notification",
            "host-verified": "host_automation_verified",
            "unsupported": "unsupported",
        }
        for kind, expected in cases.items():
            with self.subTest(kind=kind):
                code, _, stderr = self.run_harness(
                    ["--project", str(self.project), "--host", "codex"],
                    {"STUB_WAKE": kind, "STUB_WAKE_HOST": "codex"},
                )
                self.assertEqual(code, 0, stderr)
                self.assertEqual(self.results()["hosts"][0]["wake_mode"], expected)

    def test_a_verified_wake_for_another_host_stays_a_local_notification(self):
        self.install_host_stub("codex")
        code, _, stderr = self.run_harness(
            ["--project", str(self.project), "--host", "codex"],
            {"STUB_WAKE": "host-verified", "STUB_WAKE_HOST": "claude-code"},
        )
        self.assertEqual(code, 0, stderr)
        self.assertEqual(
            self.results()["hosts"][0]["wake_mode"], "local_notification"
        )

    # 6. A failed install stops the run with the F-050 code.
    def test_a_failed_install_is_reported_and_writes_no_results(self):
        self.install_host_stub("codex")
        code, _, stderr = self.run_harness(
            ["--project", str(self.project), "--host", "codex"],
            {"STUB_INSTALL_ERROR": "skill_conflict"},
        )
        self.assertEqual(code, 2)
        self.assertIn("skill_conflict", stderr)
        self.assertFalse((self.project / "host-pilot-results.json").exists())

    # 7. The results file stays in the operator-named project directory.
    def test_the_results_file_is_confined_to_the_project(self):
        self.install_host_stub("codex")
        outside = self.root / "outside.json"
        code, _, stderr = self.run_harness(
            ["--project", str(self.project), "--host", "codex", "--record", str(outside)]
        )
        self.assertEqual(code, 2)
        self.assertIn("inside the pilot project", stderr)
        self.assertFalse(outside.exists())

        inside = self.project / "records" / "run.json"
        code, _, stderr = self.run_harness(
            ["--project", str(self.project), "--host", "codex", "--record", "records/run.json"]
        )
        self.assertEqual(code, 0, stderr)
        self.assertTrue(inside.exists())
        self.assertFalse((self.project / "host-pilot-results.json").exists())

    # 8. All five host profiles record their own root and one version read.
    def test_all_five_hosts_are_recorded_with_their_own_root(self):
        for name in ("codex", "claude", "antigravity", "opencode", "omp"):
            self.install_host_stub(name)
        code, _, stderr = self.run_harness(["--project", str(self.project)] + self.all_steps())
        self.assertEqual(code, 0, stderr)
        rows = self.results()["hosts"]
        self.assertEqual([row["host"] for row in rows], list(HOSTS))
        for row in rows:
            self.assertEqual(row["host_version"], "stub-version-1")
            paths = [entry["path"] for entry in row["installed_paths"]]
            self.assertEqual(paths, expected_paths(row["host"]))
            self.assertTrue(all(path.startswith(ROOTS[row["host"]]) for path in paths))
            self.assertEqual(row["steps"][0]["outcome"], "pass")
        self.assertEqual(
            sorted(self.host_invocations()), sorted(["--version"] * len(HOSTS))
        )
        self.assertFalse(self.host_marker.exists())

    # 9. The operator summary prints the launch command and six prompts.
    def test_the_summary_prints_the_launch_command_and_six_steps(self):
        self.install_host_stub("codex")
        code, stdout, stderr = self.run_harness(
            ["--project", str(self.project), "--host", "codex"]
        )
        self.assertEqual(code, 0, stderr)
        self.assertIn(
            "postquay session launch --binding %s -- codex" % (BINDING,), stdout
        )
        for step in host_pilot.STEPS:
            self.assertIn(step, stdout)
        self.assertIn("agent context --json", stdout)
        self.assertIn("agent transition-preview --stdin --json", stdout)

    # 10. --json prints exactly the file contents.
    def test_json_output_matches_the_results_file(self):
        self.install_host_stub("codex")
        code, stdout, stderr = self.run_harness(
            ["--project", str(self.project), "--host", "codex", "--json"]
        )
        self.assertEqual(code, 0, stderr)
        self.assertEqual(json.loads(stdout), self.results())

    # 11. Unknown labels and outcomes are refused before any run.
    def test_unknown_inputs_are_refused(self):
        for arguments, fragment in (
            (["--project", str(self.project), "--host", "cursor"], "invalid choice"),
            (["--project", str(self.project), "--outcome", "context=maybe"], "unknown outcome"),
            (["--project", str(self.project), "--outcome", "bogus=pass"], "unknown step"),
            (["--project", str(self.project), "--outcome", "context"], "STEP=OUTCOME"),
        ):
            with self.subTest(arguments=arguments):
                code, _, stderr = self.run_harness(arguments)
                self.assertEqual(code, 2)
                self.assertIn(fragment, stderr)
                self.assertFalse((self.project / "host-pilot-results.json").exists())

    # 12. Importing the module runs nothing and writes nothing.
    def test_the_module_is_importable_without_side_effects(self):
        before = sorted(path.name for path in self.root.iterdir())
        specification = importlib.util.spec_from_file_location(
            "host_pilot_isolated", SCRIPT
        )
        self.assertIsNotNone(specification)
        self.assertIsNotNone(specification.loader)
        module = importlib.util.module_from_spec(specification)
        with mock.patch(
            "subprocess.run", side_effect=AssertionError("import ran a command")
        ):
            specification.loader.exec_module(module)
        self.assertEqual(sorted(path.name for path in self.root.iterdir()), before)
        self.assertEqual(module.RESULTS_VERSION, 1)
        self.assertEqual(module.STEPS, ("context", "triage", "question", "reply", "handover", "refusal"))


if __name__ == "__main__":
    unittest.main()
