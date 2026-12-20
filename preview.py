# /// script
# requires-python = ">=3.10"
# dependencies = ["textual==7.5.0"]
# ///
"""Postquay interactive design prototype. All data lives in memory."""
from dataclasses import dataclass, field
import re
from uuid import uuid4

from textual import on
from textual.app import App, ComposeResult
from textual.containers import Horizontal, Vertical, VerticalScroll
from textual.screen import ModalScreen
from textual.widgets import Button, Input, Static

MINT = "#64e5be"
BLUE = "#91bcff"
GOLD = "#ffce85"
RED = "#ff9299"
DIM = "#9aaec5"
SLUG = re.compile(r"[a-z][a-z0-9-]{0,30}[a-z0-9]|[a-z]")


@dataclass
class Channel:
    name: str
    agent: str
    peers: list[str] = field(default_factory=list)
    running: bool = True
    admin: bool = True
    remote: str = "open"
    key: str = field(default_factory=lambda: uuid4().hex[:8])
    mail: list = field(default_factory=list)
    pending: int = 0
    local: bool = True


def samples():
    return [
        Channel("cleanroom", "infra", ["owner", "validator"], key="53ba072c", mail=[
            ("owner", "Review the release plan", "Question", "Can we stage the migration on Friday? Please check the rollback window before replying.", "release-plan.md   8 KB"),
            ("validator", "Render checks complete", "Answer", "The three sample configurations rendered successfully. The report is ready for review.", "report.json   42 KB"),
            ("owner", "Scope for the next sprint", "Status", "I moved the packaging task to the next sprint. No action needed.", "")]),
        Channel("payroll", "owner", ["reviewer"], key="741ea09a", mail=[
            ("reviewer", "Confirm rounding rules", "Question", "Which rounding rule applies to the sample invoice?", "")]),
        Channel("atlas", "reviewer", ["owner", "builder"], running=False,
                admin=False, key="ac521b3d", pending=1),
        Channel("studio", "builder", ["designer"], admin=False, key="2390ac6c"),
        Channel("field-notes", "editor", ["owner"], admin=False, key="7dc2a502", local=False),
    ]


class Form(ModalScreen):
    def __init__(self, title, description, fields, action, danger=False):
        super().__init__()
        self.title_text, self.note, self.fields = title, description, fields
        self.label, self.danger = action, danger

    def compose(self) -> ComposeResult:
        with VerticalScroll(id="dialog"):
            yield Static(self.title_text, id="title")
            yield Static(self.note, id="note")
            for i, prompt in enumerate(self.fields):
                yield Input(placeholder=prompt, id=f"f{i}", max_length=60)
            yield Static("", id="error")
            with Horizontal(id="buttons"):
                yield Button("Cancel", id="cancel")
                yield Button(self.label, id="submit", variant="error" if self.danger else "primary")

    def on_mount(self):
        self.query_one(Input if self.fields else "#cancel").focus()

    def on_key(self, event):
        if event.key == "escape":
            self.dismiss(None)

    @on(Input.Submitted)
    def advance(self, event):
        if event.input.id == f"f{len(self.fields)-1}":
            self.query_one("#submit").focus()
        else:
            self.focus_next()

    @on(Button.Pressed)
    def choose(self, event):
        if event.button.id == "cancel":
            self.dismiss(None)
            return
        values = [x.value.strip() for x in self.query(Input)]
        if not all(values):
            self.query_one("#error").update("Fill in each field first.")
        else:
            self.dismiss(values)


class Postquay(App):
    CSS = """
    Screen { background: #0b1320; color: #e0ebf7; }
    #bar { height: 3; padding: 1 2; background: #172740; }
    #stats { height: 3; padding: 1 2; }
    #panes { height: 1fr; margin: 0 1; }
    #rail, #detail { background: #111e30; padding: 1 2; scrollbar-size: 1 1; }
    #rail { width: 31; margin-right: 1; }
    #detail { width: 1fr; }
    #notice { height: 2; padding: 1 2 0 2; color: #ffce85; }
    #keys { height: auto; padding: 1 2; color: #b6c9df; }
    Screen.narrow #panes { layout: vertical; }
    Screen.narrow #rail { width: 100%; height: 4; padding: 0 1; margin-bottom: 1; }
    Screen.narrow #detail { height: 1fr; width: 100%; padding: 0 1; }
    Screen.narrow #stats { display: none; }
    Screen.narrow #bar, Screen.narrow #notice { height: auto; padding: 0 1; }
    Screen.narrow #keys { padding: 0 1; }
    Form { align: center middle; background: #050a14 76%; }
    #dialog { width: 66; max-width: 96%; height: auto; max-height: 96%;
              background: #16263c; padding: 1 2; border: round #64e5be; }
    #title { color: #64e5be; text-style: bold; margin-bottom: 1; }
    #note { margin-bottom: 1; }
    #error { height: auto; color: #ff9299; }
    #buttons { height: 3; margin-top: 1; align-horizontal: right; }
    Button { margin-left: 1; min-width: 10; }
    Input { background: #0b1320; }
    """
    BINDINGS = [("q", "quit", "Quit")]

    def __init__(self):
        super().__init__()
        self.channels = samples()
        self.index = self.thread = 0
        self.online = True
        self.service = True
        self.notice = "Preview only. All changes reset on exit."
        self.compact = False

    @property
    def visible(self):
        return [c for c in self.channels if c.local]

    @property
    def current(self):
        return self.visible[self.index] if self.visible else None

    def compose(self):
        yield Static(id="bar")
        yield Static(id="stats")
        with Horizontal(id="panes"):
            with VerticalScroll(id="rail"):
                yield Static(id="list")
            with VerticalScroll(id="detail"):
                yield Static(id="content")
        yield Static(id="notice", markup=False)
        yield Static(id="keys")

    def on_mount(self):
        self.paint()

    def on_resize(self, event):
        self.compact = event.size.width < 86 or event.size.height < 27
        if self.is_mounted and not isinstance(self.screen, Form):
            self.screen.set_class(self.compact, "narrow")
            self.paint()

    def state(self, c):
        if c.remote != "open":
            return RED, c.remote
        if not c.running:
            return GOLD, "stopped"
        if not self.service:
            return GOLD, "paused"
        if not self.online:
            return GOLD, "offline"
        return MINT, "running"

    def paint(self, note=None):
        if note is not None:
            self.notice = note
        self.screen.set_class(self.compact, "narrow")
        v, c = self.visible, self.current
        n = sum(self.state(x)[1] == "running" for x in v)
        net = f"[{MINT}]● online" if self.online else f"[{GOLD}]○ offline"
        if not self.service:
            net = f"[{GOLD}]○ paused"
        self.query_one("#bar").update(f"[bold {MINT}]◈  POSTQUAY[/]   [{BLUE}]SANDBOX[/]     {net}[/]   [{DIM}]1 service[/]")
        self.query_one("#stats").update(f"[bold]{len(v)}[/] channels      [{MINT}]{n}[/] running      [{BLUE}]{sum(len(x.mail) for x in v)}[/] threads      [{GOLD}]{sum(x.pending for x in v)}[/] queued")
        rows = [f"[bold {DIM}]CHANNELS[/]"]
        for x in v:
            color, status = self.state(x)
            marker = f"[bold {MINT}]› " if x is c else f"[{DIM}]  "
            rows.append(f"{marker}{x.name}[/]\n  [{color}]● {status}[/]  [{DIM}]@{x.agent}[/]")
        if self.compact and c:
            rows = [f"[{DIM}]CHANNEL {self.index+1}/{len(v)}[/]", rows[self.index+1]]
        self.query_one("#list").update("\n\n".join(rows))
        if not self.compact:
            self.call_after_refresh(self.query_one("#rail").scroll_to, y=max(0, self.index*3-3), animate=False)
        else:
            self.query_one("#rail").scroll_home(animate=False)
        if c:
            color, status = self.state(c)
            lines = [f"[bold]# {c.name}[/]    [{color}]{status}[/]   [{DIM}]{c.key}[/]",
                     f"[{BLUE}]@{c.agent}[/]  ·  {'admin' if c.admin else 'member'}   [{DIM}]on this machine[/]",
                     f"[{DIM}]Peers    {', '.join('@'+a for a in c.peers) or 'none yet'}[/]", ""]
            if c.remote != "open":
                lines += [f"[{RED}]Remote channel {c.remote}.[/]", "Writes frozen. Cached history is hidden.",
                          "Press R to restore." if c.remote == "archived" else "Demo grace period elapsed. Press D to purge or R to restore."]
            elif c.mail:
                lines.append(f"[bold {DIM}]INBOX    {self.thread+1} / {len(c.mail)}[/]")
                for i, (sender, subject, *_) in enumerate(c.mail):
                    lines.append(f"[bold {MINT}]› {subject}[/]" if i == self.thread else f"  [{DIM}]{subject}[/]")
                sender, subject, kind, body, file = c.mail[self.thread]
                lines += ["", f"[{BLUE}]@{sender}[/]   [{GOLD}]{kind}[/]", body]
                if file:
                    lines += ["", f"[{DIM}]Attachment    {file}[/]"]
            else:
                lines += [f"[{DIM}]Inbox is empty. Press A to add an agent name.[/]"]
            if c.pending:
                lines += ["", f"[{GOLD}]{c.pending} queued locally[/]"]
        else:
            lines = ["[bold]No local channels[/]", "Press N to create or J to join."]
        self.query_one("#content").update("\n".join(lines))
        self.query_one("#notice").update(self.notice)
        self.query_one("#keys").update(
            f"[{MINT}]↑↓[/] channel   [{MINT}]←→[/] thread   [bold]S[/] start/stop   [bold]N[/] new   [bold]J[/] join   [bold]A[/] agent   [bold]O[/] offline\n"
            "[bold]L[/] detach   [bold]D[/] remote removal   [bold]R[/] restore   [bold]G[/] +7 days   [bold]P[/] pause all   [bold]Q[/] quit")

    def on_key(self, event):
        if isinstance(self.screen, Form):
            return
        k, c = event.key, self.current
        if k in ("up", "down") and c:
            self.index = (self.index + (1 if k == "down" else -1)) % len(self.visible)
            self.thread = 0
            self.query_one("#detail").scroll_home(animate=False)
            self.paint("Selection affects this view only.")
            event.stop()
        elif k in ("left", "right") and c and c.mail:
            self.thread = (self.thread + (1 if k == "right" else -1)) % len(c.mail)
            self.paint()
            event.stop()
        elif k == "p":
            self.service = not self.service
            self.paint("Resumed enabled channels." if self.service else "Sync paused for all channels. Press P to resume.")
        elif k == "o" and self.service:
            self.online = not self.online
            self.paint("Connection restored. Revalidate before sending." if self.online else "Offline. Remote changes are disabled.")
        elif k == "s" and c and c.remote == "open":
            c.running = not c.running
            self.paint("Enabled locally." if c.running else "Stopped here. Other channels and devices keep running.")
        elif k in ("n", "j", "a", "d", "r", "g", "l"):
            self.manage(k, c)

    def manage(self, k, c):
        if k != "l" and not (self.online and self.service):
            return self.paint("Reconnect before changing the remote.")
        if k == "n":
            return self.push_screen(Form("Create channel", "Choose a project and your first agent. Use lowercase letters, numbers and hyphens. Start with a letter, up to 32 characters.",
                                         ["Channel name", "Local agent name"], "Create"), self.create)
        if k == "j":
            available = [x for x in self.channels if not x.local and x.remote == "open"]
            if not available:
                return self.paint("No more sample memberships to join.")
            note = "Simulated invitation codes\n" + "\n".join(f"{x.key}    #{x.name} as @{x.agent}" for x in available)
            return self.push_screen(Form("Join channel", note, ["Enter a sample code"], "Join"), self.join)
        if not c:
            return
        if k == "l":
            if c.pending or c.remote != "open":
                return self.paint("Resolve queued items or restore this channel before detaching in the demo.")
            return self.push_screen(Form("Detach locally", f"Remove #{c.name} from this device? The remote remains available.", [], "Detach"), self.detach)
        if not c.admin:
            return self.paint("Channel administrator required. No change.")
        if k == "a" and c.remote == "open":
            return self.push_screen(Form("Register agent", f"Reserve a unique agent name in #{c.name}. No invitation will be sent.", ["Agent name"], "Register"), self.add)
        if k == "d":
            action = "Archive" if c.remote == "open" else "Purge"
            if c.remote == "archived":
                return self.paint("Seven-day grace period. Press G to simulate expiry or R to restore.")
            if c.pending:
                return self.paint("Inspect queued messages before proceeding.")
            warning = ("Freeze writes for all devices. Restore during the next seven days." if action == "Archive" else
                       "Permanently remove remote history and attachments. Local copies may remain.")
            return self.push_screen(Form(action + " remote channel", f"{warning}\n#{c.name} · {1+len(c.peers)} agents · {len(c.mail)} sample threads\nType {action.upper()} {c.name} {c.key}",
                                         ["Confirmation"], action, True), self.remove_remote)
        if k == "g" and c.remote == "archived":
            c.remote = "eligible"
            return self.paint("Seven days elapsed in this preview. No automatic purge.")
        if k == "r" and c.remote != "open":
            c.remote = "open"
            return self.paint("Restored remotely. Press S to resume locally.")
        self.paint("Action unavailable in the current state.")

    def create(self, values):
        if values is None:
            return
        if not all(SLUG.fullmatch(v) for v in values) or any(x.name == values[0] for x in self.channels):
            return self.paint("Invalid name or channel already exists. Press N to retry.")
        self.channels.append(Channel(*values))
        self.index, self.thread = len(self.visible)-1, 0
        self.paint("Channel created. Press A to register a teammate.")

    def join(self, values):
        if values is None:
            return
        for x in self.channels:
            if x.key == values[0] and not x.local and x.remote == "open":
                x.local = x.running = True
                self.index, self.thread = self.visible.index(x), 0
                return self.paint("Joined as @" + x.agent)
        self.paint("Invalid or already used sample code.")

    def add(self, values):
        if values is None:
            return
        c = self.current
        if not SLUG.fullmatch(values[0]) or values[0] in [c.agent, *c.peers]:
            return self.paint("Invalid or duplicate agent name.")
        c.peers.append(values[0])
        self.paint("Registered @" + values[0])

    def detach(self, values):
        if values is not None:
            self.current.local = False
            self.index = self.thread = 0
            self.paint("Detached locally. Press J to rejoin.")

    def remove_remote(self, values):
        if values is None:
            return
        c = self.current
        archive = c.remote == "open"
        if values[0] != f"{'ARCHIVE' if archive else 'PURGE'} {c.name} {c.key}":
            return self.paint("Confirmation did not match. Nothing changed.")
        if archive:
            c.remote, c.running = "archived", False
            self.paint("Remote archived. Press R to restore or G to advance time.")
        else:
            self.channels.remove(c)
            self.index = self.thread = 0
            self.paint("Simulated remote purge complete. No real files were touched.")


if __name__ == "__main__":
    Postquay().run()
