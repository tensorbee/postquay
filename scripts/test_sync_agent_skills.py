#!/usr/bin/env python3
"""Unit tests for the Claude-to-Codex skill generator."""

from __future__ import annotations

import importlib.util
import contextlib
import io
import sys
import tempfile
import unittest
from pathlib import Path


SCRIPT = Path(__file__).with_name("sync_agent_skills.py")
SPEC = importlib.util.spec_from_file_location("sync_agent_skills", SCRIPT)
assert SPEC is not None and SPEC.loader is not None
MODULE = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = MODULE
SPEC.loader.exec_module(MODULE)


class SyncAgentSkillsTests(unittest.TestCase):
    def make_root(self) -> Path:
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        root = Path(temporary.name)
        (root / ".claude/commands").mkdir(parents=True)
        (root / ".claude/skills").mkdir(parents=True)
        return root

    def test_loads_command_and_domain_skill(self) -> None:
        root = self.make_root()
        (root / ".claude/commands/verify.md").write_text(
            "---\ndescription: Run checks.\n---\n\n# Verify\n",
            encoding="utf-8",
        )
        (root / ".claude/skills/phi-safety.md").write_text(
            "---\nname: phi-safety\ndescription: Keep data safe.\n---\n\n# PHI\n",
            encoding="utf-8",
        )
        skills = MODULE.load_sources(root)
        self.assertEqual([skill.name for skill in skills], ["verify", "phi-safety"])
        self.assertTrue(skills[0].manual_only)
        self.assertFalse(skills[1].manual_only)

    def test_generated_skill_has_required_metadata_and_adapter(self) -> None:
        skill = MODULE.SourceSkill(
            name="verify",
            description="Run checks.",
            body="# Verify\n",
            source=".claude/commands/verify.md",
            source_sha256="abc123",
            manual_only=True,
        )
        rendered = MODULE.render_skill(skill)
        self.assertIn("name: verify", rendered)
        self.assertIn('description: "Run checks."', rendered)
        self.assertIn(MODULE.GENERATED_MARKER, rendered)
        self.assertIn("Source SHA-256: `abc123`", rendered)
        self.assertIn("read the canonical source completely", rendered)
        self.assertIn("allow_implicit_invocation: false", MODULE.render_openai_yaml(skill))

    def test_duplicate_name_fails_closed(self) -> None:
        root = self.make_root()
        content = "---\nname: duplicate\ndescription: Test.\n---\n\nBody\n"
        (root / ".claude/commands/one.md").write_text(content, encoding="utf-8")
        (root / ".claude/skills/two.md").write_text(content, encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "duplicate generated skill name"):
            MODULE.load_sources(root)

    def test_check_detects_drift(self) -> None:
        root = self.make_root()
        path = root / ".agents/skills/verify/SKILL.md"
        path.parent.mkdir(parents=True)
        path.write_text("drift\n", encoding="utf-8")
        expected = {
            path: "wanted\n",
            path.parent / "agents/openai.yaml": "interface:\n",
        }
        with contextlib.redirect_stderr(io.StringIO()):
            self.assertEqual(MODULE.check(root, expected), 1)


if __name__ == "__main__":
    unittest.main()
