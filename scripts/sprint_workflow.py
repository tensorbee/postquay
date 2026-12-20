#!/usr/bin/env python3
"""Postquay's shared Markdown ledgers. Only the integrator writes these files."""
from __future__ import annotations

import argparse
import json
import re
import sys
from dataclasses import dataclass
from datetime import date
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
STATES = ("pending", "in-progress", "done")


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def read(path):
    return path.read_text(encoding="utf-8")


def put(path, content):
    if path.exists() and read(path) == content:
        return
    path.parent.mkdir(parents=True, exist_ok=True)
    temp = path.with_suffix(path.suffix + ".new")
    temp.write_text(content, encoding="utf-8", newline="\n")
    temp.replace(path)


@dataclass
class Story:
    fid: str
    title: str
    sprint: str
    size: str
    status: str
    owner: str
    needs: str

    def dependencies(self):
        return [] if self.needs == "-" else self.needs.split(", ")

    def row(self):
        return "| " + " | ".join(vars(self).values()) + " |"


class Ledger:
    def __init__(self, root=ROOT):
        self.root = root
        self.folder = root / "docs/sprints"
        self.backlog = self.folder / "BACKLOG.md"
        self.current = self.folder / "CURRENT_SPRINT.md"
        self.active = read(self.current).splitlines()[0].removeprefix("# Current Sprint, ")
        self.rows = {}
        self.lines = read(self.backlog).splitlines()
        self.indices = {}
        for i, line in enumerate(self.lines):
            if not line.startswith("| F-") or line.startswith("| F-ID "):
                continue
            cells = [cell.strip() for cell in line.strip("|").split("|")]
            require(len(cells) == 7, f"Backlog row {i+1} has the wrong width")
            item = Story(*cells)
            fid = item.fid
            require(re.fullmatch(r"F-\d{3,}", fid) and fid not in self.rows, f"Bad or duplicate ID {fid}")
            require(item.status in STATES and item.size in ("S","M","L"), f"Bad status or size for {fid}")
            require((item.status == "in-progress") == (item.owner != "-"), f"Check owner for {fid}")
            self.rows[fid] = item
            self.indices[fid] = i
        self.plan = {}
        scope = []
        for section in re.split(r"(?m)^## (?=S\d+, )",read(self.folder / "SPRINT_PLAN.md"))[1:]:
            sid = section.split(", ", 1)[0]
            require(sid not in self.plan, f"Duplicate sprint {sid}")
            self.plan[sid] = section.split("\n- F-")[0].strip()
            for fid,title,size in re.findall(r"(?m)^- (F-\d+) · (.+) \(([SML])\)$", section):
                scope.append((fid,title,sid,size))
        require(self.active in self.plan and self.rows, "Missing active sprint or stories")
        require(scope == [(s.fid,s.title,s.sprint,s.size) for s in self.rows.values()],
                "Plan and backlog differ in ID, order, sprint, title or size")
        catalogue = read(root / "docs/hld/16-development-backlog.md")
        sections = re.split(r"(?m)^### ",catalogue)[1:]
        require([s.splitlines()[0] for s in sections] == [f"{i.fid}, {i.title}" for i in self.rows.values()]
                and all("**Acceptance**" in s for s in sections), "Check acceptance catalogue")
        self.validate()

    def validate(self):
        sprints = list(self.plan)
        for item in self.rows.values():
            for dep in item.dependencies():
                require(dep in self.rows and self.indices[dep] < self.indices[item.fid],
                        f"{item.fid} dependency {dep} must exist earlier in the plan")
                if item.status != "pending":
                    require(self.rows[dep].status == "done", f"{item.fid} blocked by {dep}")
            if sprints.index(item.sprint) < sprints.index(self.active):
                require(item.status == "done", f"Unfinished prior story {item.fid}")
            if sprints.index(item.sprint) > sprints.index(self.active):
                require(item.status == "pending", f"Future story already started {item.fid}")
            if item.status == "done":
                self.evidence(item)

    def evidence(self, item):
        path = self.folder / "as-built" / item.sprint / f"{item.fid}.md"
        body = read(path)
        require(body.startswith(f"# {item.fid}, {item.title}\n"), f"Wrong evidence for {item.fid}")
        fields = re.search(r"(?m)^Completed: (\d{4}-\d{2}-\d{2})\nDays actual: ([^|\n]+)$", body)
        require(fields and re.search(r"(?m)^\*\*Evidence\*\* +\S", body)
                and re.search(r"(?m)^\*\*Verification\*\* +\S", body), f"Incomplete evidence {path}")
        date.fromisoformat(fields[1])
        return path.relative_to(self.folder).as_posix(), fields[1], fields[2]

    def stories(self):
        return [s for s in self.rows.values() if s.sprint == self.active]

    def ready(self):
        return [s.fid for s in self.stories() if s.status == "pending" and
                all(self.rows[d].status == "done" for d in s.dependencies())]

    def outputs(self):
        sid = self.active
        current = [f"# Current Sprint, {sid}", "", f"Branch: `sprint/{sid.lower()}`", "",
                   "## " + self.plan[sid], "",
                   "Generated from the [plan](SPRINT_PLAN.md) and [backlog](BACKLOG.md). "
                   "Read the [acceptance checks](../hld/16-development-backlog.md).", "",
                   "| F-ID | Design | Story | Size | Status | Owner | Depends on |",
                   "|---|---|---|---|---|---|---|"]
        tracker = ["# Sprint tracker", "", "Generated from done stories and completion records.", "",
                   "| F-ID | Title | Sprint | Size (est) | Days actual | Completed |", "|---|---|---|---|---|---|"]
        index = ["# As built", "", "Completion evidence lives in one tracked fragment per F-ID. "
                 "Keep existing records and append corrections with their reason.", ""]
        for s in self.rows.values():
            if s.sprint == sid:
                plan = f".claude/plans/{s.fid}-design.md"
                link = f"[plan](../../{plan})" if (self.root / plan).is_file() else "-"
                current.append(f"| {s.fid} | {link} | {s.title} | {s.size} | {s.status} | {s.owner} | {s.needs} |")
            if s.status == "done":
                path, stamp, days = self.evidence(s)
                tracker.append(f"| {s.fid} | {s.title} | {s.sprint} | {s.size} | {days} | {stamp} |")
                index.append(f"- {s.sprint} · [{s.fid} {s.title}]({path}) · {stamp}")
        current.extend(["", "Ready to start: " + (", ".join(self.ready()) or "none"), "",
                        "Use `/run-sprint` for the sprint or `/design F-ID` for one story. "
                        "The sprint clock starts when the first story starts."])
        return {self.folder / name: "\n".join(body)+"\n" for name,body in
                [("CURRENT_SPRINT.md",current),("SPRINT_TRACKER.md",tracker),("AS_BUILT.md",index)]}

    def sync(self, check=False):
        self.validate()
        for s in self.rows.values():
            self.lines[self.indices[s.fid]] = s.row()
        files = {self.backlog:"\n".join(self.lines)+"\n", **self.outputs()}
        for path, content in files.items():
            if check:
                require(path.is_file() and read(path) == content, f"Drift in {path.name}. Run sync and inspect the diff.")
            else:
                put(path, content)

    def transition(self, fid, owner, complete=False):
        require(re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9._-]*",owner), "Invalid owner")
        require(fid in self.rows and self.rows[fid].sprint == self.active, "Choose an active F-ID")
        s = self.rows[fid]
        if complete:
            require(s.status == "in-progress" and s.owner == owner, "Only the current owner can finish")
            self.evidence(s)
            self.review(fid)
            s.status, s.owner = "done", "-"
        else:
            require(fid in self.ready(), f"{fid} already claimed or blocked")
            plan = read(self.root / f".claude/plans/{fid}-design.md")
            require(all(re.search(rf"(?m)^## {k}\n\s*\S",plan) for k in
                        ["Scope","Design","Tests","Risks","Documentation"]), "Incomplete design")
            s.status, s.owner = "in-progress", owner
        self.sync()

    def review(self, key):
        pattern = re.compile(rf"^{key}-(?:working|sprint)-pass-(\d+)\.md$")
        reviews = [(int(m[1]),p) for p in (self.root/".claude/reviews").glob(f"{key}-*.md")
                   if (m := pattern.fullmatch(p.name))]
        latest = read(max(reviews)[1]).rstrip().splitlines() if reviews else []
        require(latest and latest[-1] == "Verdict: clean", f"Missing clean review for {key}")

    def close(self):
        self.sync(check=True)
        require(all(s.status=="done" for s in self.stories()),"Incomplete sprint")
        self.review(self.active)

    def advance(self, target):
        self.close()
        sprints = list(self.plan)
        require(target in sprints and sprints.index(target)==sprints.index(self.active)+1,"Expected the next sprint")
        self.active = target
        self.sync()

    def status(self):
        print(f"{self.active} · {len(self.stories())} stories · {len(self.rows)} total")
        for state in STATES:
            print(state, sum(s.status == state for s in self.rows.values()))
        print("Ready:", ", ".join(self.ready()) or "none")
        for s in self.stories():
            print(s.fid, s.status, s.owner, s.title)


def main():
    parser=argparse.ArgumentParser(description=__doc__)
    sub=parser.add_subparsers(dest="action",required=True)
    for name in ["status","init","check","sync","close-preflight"]:
        sub.add_parser(name)
    for name in ["start","complete"]:
        p=sub.add_parser(name)
        p.add_argument("fid")
        p.add_argument("--owner",required=True)
    sub.add_parser("advance").add_argument("target")
    args=parser.parse_args()
    ledger=Ledger()
    action=args.action
    if action in ("start","complete"):
        ledger.transition(args.fid,args.owner,complete=action=="complete")
    elif action=="advance":
        ledger.advance(args.target)
    elif action=="close-preflight":
        ledger.close()
    elif action in ("check","sync"):
        ledger.sync(check=action=="check")
    elif action=="init":
        path=ROOT/f".claude/scratch/{ledger.active}-run.json"
        if not path.exists():
            put(path,json.dumps({"sprint":ledger.active,"phase":"design","max_review_passes":3,
                                 "blockers":[],"verified_head":None},indent=2)+"\n")
        require(json.loads(read(path))["sprint"]==ledger.active,"Wrong scratch state")
        print(read(path))
    ledger.status()


if __name__=="__main__":
    try:
        main()
    except (ValueError, OSError, KeyError, IndexError) as exc:
        sys.exit(f"sprint_workflow: {exc}")
