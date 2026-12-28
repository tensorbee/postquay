"""Checks of the Python files themselves."""

import ast
import subprocess
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def unnamed_encodings(source: str) -> list:
    """Lines that read or write text in whatever encoding the computer prefers."""
    lines = []
    for call in ast.walk(ast.parse(source)):
        if not isinstance(call, ast.Call) or any(k.arg == "encoding" for k in call.keywords):
            continue
        name = getattr(call.func, "attr", getattr(call.func, "id", None))
        if name in ("read_text", "write_text"):
            lines.append(call.lineno)
        elif isinstance(call.func, ast.Name) and name == "open":
            modes = [a.value for a in call.args[1:2] if isinstance(a, ast.Constant)]
            modes += [k.value.value for k in call.keywords if k.arg == "mode"]
            if not any("b" in str(mode) for mode in modes):
                lines.append(call.lineno)
    return lines


class PortableTests(unittest.TestCase):
    def test_every_text_file_is_read_as_utf_8(self) -> None:
        """Windows would take another encoding and fail on our documents."""
        self.assertEqual(unnamed_encodings("a.read_text()\nopen(b, 'w')\nopen(b, 'rb')"), [1, 2])
        files = subprocess.run(
            ["git", "ls-files", "scripts/*.py", "tests/*.py", "*.py"],
            cwd=ROOT,
            capture_output=True,
            check=True,
        ).stdout.decode()
        names = [name for name in set(files.split()) if not name.startswith("docs/audit/")]
        self.assertGreater(len(names), 5)
        for name in sorted(names):
            with self.subTest(name=name):
                source = (ROOT / name).read_text(encoding="utf-8")
                self.assertEqual(unnamed_encodings(source), [])


if __name__ == "__main__":
    unittest.main()
