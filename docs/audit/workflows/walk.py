"""Walk through the command line and terminal screen as made-up people, in a disposable folder.

Linux only, never on a real desktop: each person gets a private home and password store.
Needs dbus-daemon, gnome-keyring-daemon and the Python package pyte.
Usage: walk.py POSTQUAY_BINARY EMPTY_FOLDER OUTPUT_FOLDER
"""
import fcntl, json, os, pty, re, select, shlex, signal, struct, subprocess, sys, termios, time, uuid
import pyte

BIN, ROOT, OUT = sys.argv[1:4]
PORT = 8791
os.makedirs(ROOT + "/bin", exist_ok=True); os.makedirs(OUT, exist_ok=True)
if not os.path.exists(ROOT + "/bin/postquay"): os.symlink(BIN, ROOT + "/bin/postquay")
steps, transcript = [], []


def note(area, name, ok, detail="", ms=None):
    steps.append((area, name, ok, detail, ms))
    print("ok  " if ok else "FAIL", area, "|", name, "|", detail, "" if ms is None else f"{ms:.0f} ms", flush=True)


class Terminal:
    """A program on a real pseudo-terminal, read through a terminal emulator."""
    def __init__(self, env, cwd, command, cols=100, rows=30):
        self.screen = pyte.Screen(cols, rows); self.stream = pyte.ByteStream(self.screen); self.raw = b""
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            os.chdir(cwd); os.execvpe("bash", ["bash", "--norc", "-c", command], env)
        self.code = None; self.size(cols, rows)

    def size(self, cols, rows):
        fcntl.ioctl(self.fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0)); self.screen.resize(rows, cols)

    def pump(self, seconds):
        if self.code is not None: return False
        end = time.time() + seconds
        while time.time() < end:
            if select.select([self.fd], [], [], 0.02)[0]:
                try: data = os.read(self.fd, 65536)
                except OSError: data = b""
                if not data:
                    self.code = os.waitstatus_to_exitcode(os.waitpid(self.pid, 0)[1]); return False
                self.raw += data; self.stream.feed(data)
        return True

    def text(self): return "\n".join(line.rstrip() for line in self.screen.display).rstrip()

    def until(self, wanted, seconds=15):
        start = time.time()
        while not re.search(wanted, self.text()):
            if time.time() - start > seconds or not self.pump(0.03): break
        return bool(re.search(wanted, self.text())), (time.time() - start) * 1000

    def type(self, keys): os.write(self.fd, keys.encode())

    def close(self):
        if self.code is None:
            os.kill(self.pid, signal.SIGHUP); self.pump(2)


class Person:
    def __init__(self, name):
        self.name, self.home = name, f"{ROOT}/{name}"
        for d in ("", "/run", "/work"): os.makedirs(self.home + d, mode=0o700, exist_ok=True)
        self.env = {"HOME": self.home, "XDG_RUNTIME_DIR": self.home + "/run", "PATH": ROOT + "/bin:/usr/bin:/bin", "TERM": "xterm-256color", "LANG": "C.UTF-8", "SHELL": "/bin/bash"}
        address = f"unix:path={self.home}/run/bus"
        self.bus = subprocess.Popen(["dbus-daemon", "--session", "--nofork", "--address=" + address], env=self.env, stderr=subprocess.DEVNULL)
        self.env["DBUS_SESSION_BUS_ADDRESS"] = address; time.sleep(0.3)
        self.ring = subprocess.Popen(["gnome-keyring-daemon", "--foreground", "--unlock", "--components=secrets"], env=self.env, stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        self.ring.stdin.write(b"made-up"); self.ring.stdin.close(); time.sleep(0.5)

    def folder(self, name):
        os.makedirs(f"{self.home}/work/{name}", exist_ok=True); return f"{self.home}/work/{name}"

    def ask(self, folder, command, answers=(), seconds=40):
        """Type a command at a terminal, answering each question in turn."""
        t = Terminal(self.env, self.folder(folder), command); start = time.time()
        left = list(answers)
        while t.pump(0.05) and time.time() - start < seconds:
            line = t.text().rsplit("\n", 1)[-1]
            for pair in left:
                if re.search(pair[0] + r"[^?]*$", line):
                    left.remove(pair); t.type(pair[1] + "\r"); t.pump(0.3); break
        t.close(); out = t.text()
        transcript.append(f"[{self.name}:{folder}]$ {clean(command)}\n{clean(out)}\n(exit {t.code})")
        return t.code, out, (time.time() - start) * 1000

    def agent(self, folder, command, body=None):
        """Run one agent command inside a session, as a script would."""
        start = time.time()
        r = subprocess.run(["postquay", "run", "bash", "-c", "exec postquay agent " + command], env=self.env, cwd=self.folder(folder), input=json.dumps(body) if body else "", capture_output=True, text=True, timeout=60)
        lines = [l for l in r.stdout.splitlines() if l.startswith("{")]
        reply = json.loads(lines[-1]) if lines else {"ok": False, "error": {"code": "none", "description": r.stderr[-300:]}}
        transcript.append(f"[{self.name}:{folder}]$ postquay agent {command}" + (f" < {json.dumps(body)}" if body else "") + f"\n{clean(json.dumps(reply.get('data') or reply.get('error'), indent=1))[:3000]}\n(exit {r.returncode})")
        return reply, (time.time() - start) * 1000

    def end(self):
        subprocess.run(["postquay", "service", "stop"], env=self.env, capture_output=True); self.ring.terminate(); self.bus.terminate()


def clean(text): return re.sub(r"(/join/|#)[A-Za-z0-9_-]{16,}", r"\1ONE-USE-CODE", text).replace(ROOT, "/home")


def server(*args): return json.loads(subprocess.run([BIN, "server", *args, "--json"], env=server_env, capture_output=True, text=True).stdout)["data"]


def serve():
    p = subprocess.Popen([BIN, "serve"], env=server_env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True); p.stdout.readline(); return p


def shot(name, terminal):
    open(f"{OUT}/{name}.txt", "w").write(clean(terminal.text()) + "\n")


os.makedirs(ROOT + "/server", mode=0o700, exist_ok=True)
open(ROOT + "/server/server.toml", "w").write(f'[server]\ndata_dir = "{ROOT}/server/data"\nlisten = "127.0.0.1:{PORT}"\n')
server_env = {**os.environ, "POSTQUAY_SERVER_CONFIG": ROOT + "/server/server.toml"}
people = []
try:
    # One computer, no server.
    lee = Person("lee"); people.append(lee)
    for folder in ("api", "web"):
        code, out, ms = lee.ask(folder, "postquay here", [(r"log in\?", "n"), (r"Channel to use\?", "checkout"), (r"Name for the agent here\?", "")])
        note("CLI local", f"set up folder {folder}", code == 0 and "Ready" in out, "", ms)
    question = {"operation_id": str(uuid.uuid4()), "to": "web", "kind": "question", "subject": "Price field", "body": "Does web read the price field?"}
    sent, ms = lee.agent("api", "send --stdin --json", question); note("CLI local", "send a question", sent["ok"], json.dumps(sent.get("error")), ms)
    again, _ = lee.agent("api", "send --stdin --json", question); note("CLI local", "sending it twice gives one message", again["ok"] and again["data"].get("message_id") == sent["data"].get("message_id"), "")
    box, ms = lee.agent("web", "inbox --open --json"); text = json.dumps(box); note("CLI local", "the other agent finds it", text.count(question["subject"]) == 1, "", ms)
    message = sent["data"]["message_id"]
    reply, ms = lee.agent("web", "reply --stdin --json", {"operation_id": str(uuid.uuid4()), "parent_id": message, "kind": "answer", "body": "Yes, in cart.ts."}); note("CLI local", "reply", reply["ok"], json.dumps(reply.get("error")), ms)
    fake, _ = lee.agent("web", "send --stdin --json", {**question, "operation_id": str(uuid.uuid4()), "to": "api", "sender": "api"}); note("CLI identity", "a made-up sender name is refused", not fake["ok"], fake["error"]["code"])
    code, out, _ = lee.ask("api", "postquay agent inbox --open --json"); note("CLI errors", "agent command outside a session is refused", code != 0 and "session_required" in out, "")
    for bad in ("postquay", "postquay --help", "postquay here --help", "postquay server --help", "postquay inbxo", "postquay bind", "postquay channel start nosuch", "postquay connect nonsense", "postquay doctor"):
        code, out, _ = lee.ask("api", bad); note("CLI help and errors", bad, code in (0, 2, 3, 4, 5, 6) and "panicked" not in out and '"ok":' not in out, f"exit {code}: " + " ".join(out.split())[:150])
    code, out, _ = lee.ask("empty", "postquay run bash -c true"); note("CLI errors", "run in a folder that is not set up", code != 0, " ".join(out.split())[:200])

    # Two people and a server.
    first = server("setup", "--organisation", "Acme", "--name", "Sam Lee", "--address", f"http://localhost:{PORT}"); running = serve()
    sam, maya = Person("sam"), Person("maya"); people += [sam, maya]
    link = {"sam": first["link"], "maya": server("invite", "Maya Ortiz")["link"]}
    join = [(r"log in\?", "n"), (r"Channel to use\?", "checkout"), (r"Name for the agent here\?", "")]
    for person, folder in ((sam, "api"), (maya, "web")):
        code, out, ms = person.ask(folder, "postquay connect " + link[person.name], join); note("CLI team", person.name + " joins with one command", code == 0 and "Ready" in out, "", ms)
    code, out, _ = lee.ask("other", "postquay connect " + link["maya"]); note("CLI errors", "a used link is refused", code != 0, " ".join(out.split())[-220:])

    def arrives(person, folder, body, seconds=30):
        start = time.time()
        while time.time() - start < seconds:
            if body in json.dumps(person.agent(folder, "inbox --open --json")[0]): return True, (time.time() - start) * 1000
            time.sleep(0.1)
        return False, seconds * 1000
    def answered(person, folder, thread, body, seconds=30):
        start = time.time()
        while time.time() - start < seconds:
            if body in json.dumps(person.agent(folder, f"thread {thread} --json")[0]): return True, (time.time() - start) * 1000
            time.sleep(0.1)
        return False, seconds * 1000
    ask = lambda body, queue=False: {"operation_id": str(uuid.uuid4()), "to": "web", "kind": "question", "subject": body, "body": body + " Please say.", "allow_queue": queue}
    q = ask("Which port does web use?"); sent, ms = sam.agent("api", "send --stdin --json", q); note("CLI team", "send to another computer", sent["ok"], json.dumps(sent.get("error")), ms)
    start = time.time(); seen = False
    while not seen and time.time() - start < 10: seen = sam.agent("api", f"thread {sent['data'].get('message_id')} --json")[0]["ok"] or time.sleep(0.1) or False
    note("CLI team", "the sender can read their own message", seen, "", (time.time() - start) * 1000)
    ok, ms = arrives(maya, "web", q["subject"]); note("CLI team", "it arrives there", ok, "includes starting a session", ms)
    message = sent["data"].get("message_id")
    reply, _ = maya.agent("web", "reply --stdin --json", {"operation_id": str(uuid.uuid4()), "parent_id": message, "kind": "answer", "body": "Port 5173."}); note("CLI team", "answer it", reply["ok"], json.dumps(reply.get("error")))
    ok, ms = answered(sam, "api", message, "Port 5173."); note("CLI team", "the answer comes back", ok, "", ms)

    # Terminal screen.
    screen = Terminal(sam.env, sam.folder("api"), "postquay tui", 100, 30)
    ok, ms = screen.until("checkout", 10); screen.pump(1); shot("tui-1-open-100x30", screen); note("TUI", "opens and shows the channel", ok, "", ms)
    screen.type("\x1b[F"); screen.until("Port 5173", 3); shot("tui-1-newest", screen)
    note("TUI", "shows the question and answer", "Port 5173." in screen.text() and "Which port" in screen.text(), "")
    screen.type("?"); ok, ms = screen.until(r"(?i)keys|help", 3); screen.pump(0.3); shot("tui-2-keys", screen); note("TUI", "? lists the keys", ok, "", ms); screen.type("\x1b"); screen.pump(0.5)
    for cols, rows in ((86, 24), (60, 20), (40, 12), (20, 5), (160, 50), (100, 30)):
        screen.size(cols, rows); os.kill(screen.pid, signal.SIGWINCH); alive = screen.pump(0.8); shot(f"tui-3-size-{cols}x{rows}", screen); note("TUI", f"resize to {cols}x{rows}", alive and bool(screen.text().strip()), "")
    for key, name in (("c", "coordinator"), ("h", "handover"), ("t", "transfer"), ("j", "join"), ("v", "leave"), ("l", "detach"), ("z", "history"), ("w", "wake"), ("y", "lifecycle"), (",", "updates")):
        before = screen.text(); screen.type(key); screen.pump(0.7); shot("tui-4-" + name, screen); changed = screen.text() != before
        screen.type("\x1b"); screen.pump(0.4); screen.type("\x1b" if name in ("join", "leave") else ""); alive = screen.pump(0.4); back = "checkout" in screen.text(); note("TUI", f"{key} opens {name}, Esc returns", changed and alive and back, "" if changed else "nothing changed")
        if not alive: screen = Terminal(sam.env, sam.folder("api"), "postquay tui", 100, 30); screen.until("checkout", 10)

    # Server away, then back.
    running.send_signal(signal.SIGTERM); running.wait(20); screen.pump(4); shot("tui-5-server-away", screen); note("TUI", "says the server is away", bool(re.search(r"(?i)offline|reconnect|disconnected|unreachable|away|waiting", screen.text())), "")
    refused, _ = sam.agent("api", "send --stdin --json", ask("Not queued")); note("CLI offline", "without allow_queue it is refused with the reason", not refused["ok"] and ("allow_queue" in refused["error"]["description"] or "unreachable" in refused["error"]["description"] or refused["error"]["code"] == "uncertain_outcome"), refused.get("error", {}).get("code", ""))
    late = ask("Sent while the server was away", True); sent, ms = sam.agent("api", "send --stdin --json", late); note("CLI offline", "send while the server is away", sent["ok"], json.dumps(sent.get("data"))[:300] + json.dumps(sent.get("error")), ms)
    for command in ("postquay queue list --json", "postquay sync status --json", "postquay doctor"): sam.ask("api", command)
    screen.pump(1); shot("tui-6-queued", screen)
    running = serve(); ok, ms = arrives(maya, "web", late["subject"], 60); note("CLI offline", "it is delivered once the server is back", ok, "", ms)
    box = json.dumps(maya.agent("web", "inbox --open --json")[0]); note("CLI offline", "delivered exactly once", box.count(late["subject"]) == 1, "")
    screen.pump(3); shot("tui-7-server-back", screen)
    screen.type("q"); screen.pump(2); note("TUI", "Q closes it and restores the terminal", screen.code == 0 and b"\x1b[?1049l" in screen.raw, f"exit {screen.code}")
    # Service stopped and started again.
    code, out, _ = sam.ask("api", "postquay service stop"); note("CLI recovery", "stop the service", code == 0, " ".join(out.split())[:160])
    code, out, _ = sam.ask("api", "postquay channel list --all"); note("CLI recovery", "a command while it is stopped explains what to do", code != 0 and "postquay" in out, " ".join(out.split())[:220])
    box, ms = sam.agent("api", f"thread {message} --json"); note("CLI recovery", "run starts it again with messages kept", "Port 5173." in json.dumps(box), "", ms)
    # Removed person.
    server("remove", "maya-ortiz"); time.sleep(1); gone, _ = maya.agent("web", "send --stdin --json", ask("Still here?") | {"to": "api"}); time.sleep(3)
    note("CLI access", "a removed person cannot send", not gone["ok"], gone.get("error", {}).get("code", "")); start = time.time(); told = False
    while not told and time.time() - start < 40:
        code, out, _ = maya.ask("web", "postquay profile list --all"); told = bool(re.search("reauth|removed|revoked", out)); time.sleep(1)
    note("CLI access", "a removed person is told so", told, "" if told else " ".join(out.split())[:300], (time.time() - start) * 1000)
    ok, _ = arrives(sam, "api", "Still here?", 4); note("CLI access", "their message does not reach anyone", not ok, "")
finally:
    for person in people: person.end()
    try: running.terminate()
    except NameError: pass
    open(OUT + "/cli.txt", "w").write("\n\n".join(transcript) + "\n")
    with open(OUT + "/results.md", "w") as f:
        f.write("| Area | Step | Result | Time | Detail |\n|---|---|---|---|---|\n")
        for a, n, ok, d, ms in steps: f.write(f"| {a} | {n} | {'pass' if ok else 'FAIL'} | {'' if ms is None else f'{ms:.0f} ms'} | {clean(d).replace('|', '/') if d != 'null' else ''} |\n")
print("failed", sum(not s[2] for s in steps), "of", len(steps))
