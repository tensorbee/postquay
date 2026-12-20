"""Exercise Postquay ledger operations in isolated synthetic projects."""
import shutil
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
from sprint_workflow import Ledger, put, read


class LedgerTests(unittest.TestCase):
    def setUp(self):
        root = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, root)
        self.root = root
        self.folder = root / "docs/sprints"
        put(self.folder / "CURRENT_SPRINT.md", "# Current Sprint, S01\n")
        put(self.folder / "BACKLOG.md", """# Backlog
| F-001 | One | S01 | S | pending | - | - |
| F-002 | Two | S01 | M | pending | - | F-001 |
| F-003 | Three | S02 | S | pending | - | F-002 |
""")
        put(self.folder / "SPRINT_PLAN.md", """## S01, First
- F-001 · One (S)
- F-002 · Two (M)
## S02, Second
- F-003 · Three (S)
""")
        put(root / "docs/hld/16-development-backlog.md", """### F-001, One
**Acceptance** Test one
### F-002, Two
**Acceptance** Test two
### F-003, Three
**Acceptance** Test three
""")
        for fid in ["F-001", "F-002"]:
            put(root / f".claude/plans/{fid}-design.md",
                "".join(f"## {h}\nTest scope\n" for h in ("Scope","Design","Tests","Risks","Documentation")))
        self.ledger = Ledger(root)
        self.ledger.sync()

    def finish(self, fid):
        self.ledger.transition(fid, "dev")
        title = self.ledger.rows[fid].title
        put(self.folder / f"as-built/S01/{fid}.md",
            f"# {fid}, {title}\n\nCompleted: 2026-12-20\nDays actual: not measured\n\n"
            "**Evidence**  fixture\n\n**Verification**  passed\n")
        put(self.root / f".claude/reviews/{fid}-working-pass-1.md", "Verdict: clean\n")
        self.ledger.transition(fid, "dev", complete=True)

    def test_claim_and_completion_guards(self):
        self.assertEqual(self.ledger.ready(), ["F-001"])
        with self.assertRaises(ValueError):
            self.ledger.transition("F-002","dev")
        self.ledger.transition("F-001","dev")
        with self.assertRaises(ValueError):
            self.ledger.transition("F-001","second")
        with self.assertRaises(ValueError):
            self.ledger.transition("F-001","second",complete=True)
        with self.assertRaises(FileNotFoundError):
            self.ledger.transition("F-001","dev",complete=True)
        self.assertEqual(Ledger(self.root).rows["F-001"].status,"in-progress")

    def test_rollover_requires_clean_latest_review(self):
        with self.assertRaises(ValueError):
            self.ledger.advance("S02")
        self.finish("F-001")
        self.finish("F-002")
        with self.assertRaises(ValueError):
            self.ledger.advance("S02")
        for i,verdict in [(1,"clean"),(2,"changes requested")]:
            put(self.root / f".claude/reviews/S01-sprint-pass-{i}.md",f"Verdict: {verdict}\n")
        with self.assertRaises(ValueError):
            self.ledger.close()
        put(self.root / ".claude/reviews/S01-sprint-pass-3.md","Verdict: clean\n")
        self.ledger.advance("S02")
        active=Ledger(self.root)
        active.sync(check=True)
        self.assertEqual(active.ready(),["F-003"])
        self.assertIn("F-002",read(self.folder/"SPRINT_TRACKER.md"))

    def test_derived_drift_and_repair(self):
        put(self.folder / "AS_BUILT.md","drift")
        with self.assertRaises(ValueError):
            self.ledger.sync(check=True)
        self.ledger.sync()
        self.ledger.sync(check=True)

    def test_plan_mismatch(self):
        plan=self.folder / "SPRINT_PLAN.md"
        put(plan,read(plan).replace("· One","· Wrong"))
        with self.assertRaises(ValueError):
            Ledger(self.root)

    def test_cyclic_dependency(self):
        backlog=self.folder / "BACKLOG.md"
        put(backlog, read(backlog).replace("pending | - | - |","pending | - | F-002 |"))
        with self.assertRaises(ValueError):
            Ledger(self.root)

    def test_incomplete_design(self):
        put(self.root / ".claude/plans/F-001-design.md", "## Tests\nTest")
        with self.assertRaises(ValueError):
            self.ledger.transition("F-001","dev")
