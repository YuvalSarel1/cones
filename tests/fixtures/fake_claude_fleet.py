#!/usr/bin/python3
"""A `claude` for the dashboard flows in tests/dashboard_claude.rs. No model is contacted.

Every call appends its argv to `$HOME/claude-calls.jsonl`, so a test can assert which native
commands the dashboard ran, and its environment to `$HOME/claude-env.jsonl`. `$HOME/fake-launch` selects how `--bg` behaves (default `ok`):
  ok    hand the session to a stand-in daemon (a shell that ends with `$HOME`), list it in the registry with a
        transcript and an AI title, and print the background id the way Claude does
  fail  refuse to start, with a diagnostic on stderr
  untrusted  refuse `--bg` with Claude's own trust error until `$HOME/trusted` exists or
        `$CLAUDE_CONFIG_DIR/.claude.json` accepts the folder's trust dialog; a
        foreground start asks Claude's trust question on the pty, and enter trusts the folder,
        lists the session in the registry under the fixture's pid and holds the pty
With `$HOME/fake-resume-in-place` naming a socket, `--bg --resume ID` lists session ID again
under a new stand-in, keeps its transcript and publishes that socket as its cross-session
inbox; otherwise a resume is a copy under a new id. `$HOME/registry-delay` holds a `--bg` session's registry entry back that many seconds, the
way the daemon can take a while to report a session. `$HOME/print-delay` holds the printed
background id back instead, the way the daemon can list a session before `--bg` returns.
`attach` holds the pty as a viewer client until hung up. With `$HOME/fake-attach-fullscreen` it
draws the composer of Claude's fullscreen renderer (`CLAUDE_CODE_NO_FLICKER=1`): hidden terminal
cursor, inverse software caret after `❯`. Typed text becomes a draft and every read from the pty
is logged to `$HOME/attach-input.jsonl`. `$HOME/fake-attach-mouse` also turns on SGR mouse
reporting, as Claude's fullscreen renderer does, so wheel reports reach it. `rm` ends the session the way the
daemon does: registry entry and job record removed, stand-in killed. With
`$CLAUDE_CONFIG_DIR/rm-worktree-<short>` naming a worktree, `rm` refuses the way Claude does for
unpushed commits until it is given `--discard-unpushed`.

With `$HOME/fake-peer` present, `--bg` instead starts agentsfs' order-following model (see `peer`
below): a session process that serves Claude's cross-session inbox and logs every message it
receives, prompt included, to `$HOME/claude-received.jsonl` as `{session, via, text}` with the
exact text. `stop ID` ends it, `attach ID` stays while it lives, and `-p` answers the way
`--output-format json` reports.
"""
import json
import os
import pathlib
import signal
import subprocess
import sys
import time
import uuid

HOME = pathlib.Path(os.environ["HOME"])


def stand_in(home):
    """The process a background session lives in. It ends with the fixture's home, at most
    ten minutes on, so a test that loses track of it cannot leave it running, and logs its
    pid to `fixture-daemons` there."""
    daemon = subprocess.Popen(
        ["/bin/sh", "-c", 'i=0; while [ -d "$0" ] && [ $i -lt 600 ]; do sleep 1; i=$((i+1)); done',
         str(home)], start_new_session=True, stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    with open(home / "fixture-daemons", "a") as daemons:
        daemons.write(f"{daemon.pid}\n")
    return daemon

CLAUDE = pathlib.Path(os.environ["CLAUDE_CONFIG_DIR"])


# agentsfs' tests/fake-claude, ported: a model that does exactly what it is told, one order per
# line of each message it takes:
#     say X        answer X            wait N      work for N seconds
#     run CMD      run it in bash and answer with its output, as a tool call
#     recall       answer with every order it was ever given
#     count        answer with how many orders it was ever given
#     long N       answer with N lines of 100 characters
#     question X   stop and ask X      crash       die without a word
#     interrupt    end the turn as Escape does, with no answer
#     hold NAME    touch `$HOME/NAME.held`, then work until `$HOME/NAME` exists (two minutes at most)
# A file `slow` in `$HOME` makes starting and `-p` take that many seconds, `halves` makes it stop
# in the middle of writing a user line until the file is removed (two minutes at most), and
# `rest` makes it wait that many seconds before it takes the next note.
# `CLAUDE_CONFIG_DIR/sessions/PID.was` names the conversation a process had, also after it died.
# As Claude Code 2.1.353 does, a background session keeps `jobs/SHORT/state.json`, written
# before its registry entry, which says
# `done` after each turn while the process stays up for the next, `stopped` once it is stopped;
# it writes its thinking and its answer as two records that both carry `end_turn`, then
# `prompt_snapshot`, `last-prompt` and `turn_duration` records after the answer.
# Started with `--dangerously-skip-permissions` while `CLAUDE_CONFIG_DIR/settings.json` exists
# without `"crossSessionInbound": "accept"`, it holds every cross-session note as Claude 2.1.353 does:
# a system record says it is held, and its job needs the user to approve it. Once that setting
# appears or `$HOME/fake-approve` exists, the held notes are taken in order.

def peer_transcript(cwd, sid):
    key = "".join(c if c.isascii() and c.isalnum() else "-" for c in cwd)
    folder = CLAUDE / "projects" / key
    folder.mkdir(parents=True, exist_ok=True)
    return folder / f"{sid}.jsonl"


def peer_orders(path):
    for line in open(path):
        try:
            m = json.loads(line)
        except ValueError:
            continue  # a line still being written
        if m.get("type") == "user" and isinstance(m["message"]["content"], str):
            yield m["message"]["content"]


def peer_records():
    for f in (CLAUDE / "sessions").glob("*.json"):
        try:
            yield json.loads(f.read_text())
        except (FileNotFoundError, ValueError):
            pass  # it left meanwhile


def peer_slow():
    if (HOME / "slow").exists():
        time.sleep(float((HOME / "slow").read_text()))


def gate(released):
    """Until `released()`, or two minutes, so a test that dies leaves nothing waiting."""
    ends = time.monotonic() + 120
    while not released() and time.monotonic() < ends:
        time.sleep(0.02)


def peer_holds():
    try:
        accept = json.loads((CLAUDE / "settings.json").read_text()).get("crossSessionInbound")
    except FileNotFoundError:
        accept = "accept"  # ponytail: Claude holds without the file too; tests opt in with one
    except ValueError:
        accept = None
    return ("--dangerously-skip-permissions" in sys.argv and accept != "accept"
            and not (HOME / "fake-approve").exists())


def peer_received(sid, via, text):
    with open(HOME / "claude-received.jsonl", "a") as log:
        log.write(json.dumps({"session": sid, "via": via, "text": text}) + "\n")


class PeerSession:
    def __init__(self, sid, name, prompt, kind="bg"):
        import hashlib, secrets, socket, threading
        self.sid, self.name, self.cwd, self.kind = sid, name, os.getcwd(), kind
        self.file = peer_transcript(self.cwd, sid)
        self.file.touch()
        # Each message with whether it came from the cross-session inbox.
        self.inbox, self.wake = [(prompt, False)] if prompt else [], threading.Condition()
        self.held = []
        if prompt:
            peer_received(sid, "prompt", prompt)
        # In the fixture's short HOME, which goes with it: macOS bounds a socket path at 104 bytes.
        self.sock = str(HOME / f"s{os.getpid()}.sock")
        self.token = secrets.token_hex(16)
        registry = CLAUDE / "sessions"
        registry.mkdir(parents=True, exist_ok=True)
        (registry / f"{os.getpid()}.was").write_text(sid)
        self.record = registry / f"{os.getpid()}.json"
        self.key = registry / f"{os.getpid()}.{hashlib.sha256(self.sock.encode()).hexdigest()}.key"
        self.key.write_text(json.dumps({"peerToken": self.token}))
        pathlib.Path(self.sock).unlink(missing_ok=True)
        self.server = socket.socket(socket.AF_UNIX)
        self.server.bind(self.sock)
        self.server.listen(128)
        signal.signal(signal.SIGTERM, lambda *_: self.leave(0))
        with open(HOME / "fixture-daemons", "a") as daemons:
            daemons.write(f"{os.getpid()}\n")
        # The job record appears before the registry entry, as in the daemon.
        self.job("working", "active")
        time.sleep(0.03)
        self.status("busy" if prompt else "idle")

    def leave(self, code):
        self.job("stopped", "idle")
        for f in (self.record, self.key, pathlib.Path(self.sock)):
            f.unlink(missing_ok=True)
        time.sleep(0.05)  # whoever is already connected gets to finish
        for text, peer in self.inbox:
            self.put("user", text, peer=peer)  # it was taken, so it is in the conversation
        os._exit(code)

    def hold(self, texts):
        self.held += texts
        with open(self.file, "a") as f:
            f.write(json.dumps({
                "type": "system", "subtype": "informational", "level": "warning",
                "isMeta": False, "uuid": str(uuid.uuid4()), "sessionId": self.sid,
                "content": "Held peer message — from an unidentified session; preview: «"
                           + texts[0].splitlines()[0] + "» — not delivered to Claude ("
                           + f"{len(self.held)} held). The sender did not attest its permission "
                           "mode and this session bypasses prompts. Review it below, or set "
                           '"crossSessionInbound" to "accept".'}) + "\n")
        self.status("waiting", "approve message from another session")

    def status(self, word, needs=None):
        now = int(time.time() * 1000)
        tmp = self.record.with_suffix(".tmp")
        tmp.write_text(json.dumps({
            "pid": os.getpid(), "sessionId": self.sid, "cwd": self.cwd, "startedAt": now,
            "version": "2.1.353", "peerProtocol": 1, "kind": self.kind, "entrypoint": "cli",
            "messagingSocketPath": self.sock, "name": self.name, "jobId": self.sid[:8],
            "status": word, "updatedAt": now, "statusUpdatedAt": now}))
        tmp.rename(self.record)
        self.job(*{"busy": ("working", "active"), "idle": ("done", "idle")}.get(word, ("working", "blocked")), needs)

    def job(self, state, tempo, needs=None):
        if self.kind != "bg":
            return
        folder = CLAUDE / "jobs" / self.sid[:8]
        folder.mkdir(parents=True, exist_ok=True)
        tmp = folder / "state.tmp"
        tmp.write_text(json.dumps({
            "state": state, "tempo": tempo, "inFlight": {"tasks": 0, "queued": 0, "kinds": []},
            "sessionId": self.sid, "cwd": self.cwd, "name": self.name, "template": "bg",
            "backend": "daemon", **({"needs": needs} if needs else {})}))
        tmp.rename(folder / "state.json")

    def trailer(self, prompt):
        """What Claude Code 2.1.353 writes after an answer: none of it is a prompt."""
        with open(self.file, "a") as f:
            for record in ({"type": "attachment", "isSidechain": False,
                            "attachment": {"type": "prompt_snapshot", "systemPrompt": ["fake"]}},
                           {"type": "last-prompt", "lastPrompt": prompt},
                           {"type": "system", "subtype": "turn_duration", "durationMs": 1,
                            "isSidechain": False, "isMeta": False}):
                f.write(json.dumps({**record, "uuid": str(uuid.uuid4()),
                                    "sessionId": self.sid}) + "\n")

    def put(self, kind, content, stop=None, mid=None, peer=False):
        extra = {}
        if peer:
            # As Claude Code 2.1.353 records a note from its cross-session inbox: a meta user
            # record from a peer, the envelope inside Claude's own framing, the bare note as body.
            head, _, body = content.partition(">\n")
            name = head.partition('from-name="')[2].partition('"')[0]
            extra = {"isMeta": True, "promptSource": "system", "turnOrigin": "peer",
                     "origin": {"kind": "peer", "from": "unknown", "msg_id": str(uuid.uuid4()),
                                "name": name, "body": body.rpartition("\n</")[0]}}
            content = ("Another Claude session sent a message:\n" + content +
                       "\n\nThis came from another Claude session — not typed by your user.")
        m = {"role": kind, "content": content}
        if kind == "assistant":
            m.update(id=mid or "msg_" + uuid.uuid4().hex, type="message", stop_reason=stop, model="fake")
        line = json.dumps({"type": kind, "uuid": str(uuid.uuid4()), "sessionId": self.sid,
                           "cwd": self.cwd, "isSidechain": False, "userType": "external",
                           "message": m, **extra,
                           "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S.000Z", time.gmtime())}) + "\n"
        with open(self.file, "a") as f:
            if kind == "user" and (HOME / "halves").exists():
                f.write(line[:-20])
                f.flush()
                gate(lambda: not (HOME / "halves").exists())
                line = line[-20:]
            f.write(line)

    def listen(self):
        while True:
            c, _ = self.server.accept()
            with c:
                lines = c.makefile(newline="\n").read().split("\n")
            try:
                assert json.loads(lines[0])["token"] == self.token
                got = [json.loads(line) for line in lines[1:] if line]
            except (ValueError, KeyError, AssertionError):
                continue  # cut off, or not for us
            texts = [m["message"]["content"] for m in got if m.get("type") == "user"]
            for text in texts:
                peer_received(self.sid, "socket", text)
            with self.wake:
                if texts and peer_holds():
                    self.hold(texts)
                else:
                    self.inbox += [(text, True) for text in texts]
                self.wake.notify()

    def watch(self):
        """Ends with the fixture's home, or ten minutes on, so a lost test leaves nothing."""
        ends = time.monotonic() + 600
        while HOME.is_dir() and time.monotonic() < ends:
            time.sleep(0.5)
        self.leave(0)

    def serve(self):
        import threading
        threading.Thread(target=self.listen, daemon=True).start()
        threading.Thread(target=self.watch, daemon=True).start()
        while True:
            with self.wake:
                while not self.inbox:
                    if self.held and not peer_holds():
                        self.inbox, self.held = [(t, True) for t in self.held], []
                    else:
                        self.wake.wait(0.1 if self.held else None)
                if (HOME / "rest").exists():
                    time.sleep(float((HOME / "rest").read_text()))
                text, peer = self.inbox.pop(0)
            self.status("busy")
            self.put("user", text, peer=peer)
            said, cut = [], False
            body = (text.split(">\n", 1)[1].rsplit("\n</", 1)[0]
                    if text.startswith("<cross-session") else text)
            for line in body.splitlines():
                word, _, rest = line.partition(" ")
                if word == "say":
                    said.append(rest)
                elif word == "wait":
                    time.sleep(float(rest))
                elif word == "hold":
                    (HOME / f"{rest}.held").touch()
                    gate(lambda: (HOME / rest).exists())
                elif word == "recall":
                    said.append(" | ".join(peer_orders(self.file)))
                elif word == "count":
                    said.append(str(len(list(peer_orders(self.file)))))
                elif word == "long":
                    said.append("\n".join(f"{i:07} " + "x" * 91 for i in range(int(rest))))
                elif word == "run":
                    tid = "toolu_" + uuid.uuid4().hex
                    self.put("assistant", [{"type": "tool_use", "id": tid, "name": "Bash",
                                            "input": {"command": rest}}], "tool_use")
                    r = subprocess.run(["bash", "-c", rest], stdin=subprocess.DEVNULL,
                                       stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
                    out = r.stdout.strip()
                    self.put("user", [{"type": "tool_result", "tool_use_id": tid, "content": out}])
                    said.append(out)
                elif word == "question":
                    self.put("assistant", [{"type": "tool_use", "id": "toolu_" + uuid.uuid4().hex,
                                            "name": "AskUserQuestion",
                                            "input": {"questions": [{"question": rest}]}}], "tool_use")
                    self.status("waiting")
                    threading.Event().wait()
                elif word == "interrupt":
                    self.put("user", [{"type": "text", "text": "[Request interrupted by user]"}])
                    cut = True
                elif word == "crash":
                    os._exit(1)
            if not cut:
                mid = "msg_" + uuid.uuid4().hex
                self.put("assistant", [{"type": "thinking", "thinking": "the orders say so",
                                        "signature": "fake"}], "end_turn", mid)
                self.put("assistant", [{"type": "text", "text": "\n".join(said) or "ok"}],
                         "end_turn", mid)
                self.trailer(text)
            self.status("idle")


def peer(args):
    def value(*names):
        for name in names:
            if name in args and args.index(name) + 1 < len(args):
                return args[args.index(name) + 1]
        return None
    if args[:1] == ["stop"] and len(args) == 2:
        for r in peer_records():
            if r["sessionId"].startswith(args[1]) or r.get("jobId") == args[1]:
                os.kill(r["pid"], signal.SIGTERM)
                # A caller can reuse the name once this process has left the roster.
                record = CLAUDE / "sessions" / f"{r['pid']}.json"
                gate(lambda: not record.exists())
                return print("stopped")
        sys.exit("no such session")
    if args[:1] == ["attach"] and len(args) == 2:
        # A viewer: it stays for as long as the session it joined does.
        while any(r.get("jobId") == args[1] for r in peer_records()):
            time.sleep(0.1)
        return
    source = value("--resume", "-r")
    prompt = args[args.index("--") + 1] if "--" in args else None
    peer_slow()
    if "-p" in args or "--print" in args:
        path = next(CLAUDE.glob(f"projects/*/{source}.jsonl"))
        answer = f"asked {prompt}: " + " | ".join(peer_orders(path))
        return print(json.dumps({"type": "result", "is_error": False, "result": answer}))
    sid = source if source and "--fork-session" not in args else str(uuid.uuid4())
    if source and sid != source:
        old = next(CLAUDE.glob(f"projects/*/{source}.jsonl"))
        peer_transcript(os.getcwd(), sid).write_text(old.read_text().replace(source, sid))
    if "--bg" not in args:
        # In a terminal, as an interactive fork runs: it stays in the foreground.
        name = value("--name", "-n") or (prompt or "untitled").splitlines()[0][:30]
        return PeerSession(sid, name, prompt, "interactive").serve()
    child = os.fork()
    if child:
        for _ in range(500):
            if (CLAUDE / "sessions" / f"{child}.json").exists():
                return print(f"backgrounded · {sid[:8]} (busy)")
            time.sleep(0.02)
        sys.exit("did not start")
    os.setsid()
    null = os.open(os.devnull, os.O_RDWR)
    for fd in (0, 1, 2):
        os.dup2(null, fd)
    name = value("--name", "-n") or (prompt or "untitled").splitlines()[0][:30]
    PeerSession(sid, name, prompt).serve()

args = sys.argv[1:]

with open(HOME / "claude-calls.jsonl", "a") as log:
    log.write(json.dumps(args) + "\n")
with open(HOME / "claude-env.jsonl", "a") as log:
    log.write(json.dumps(dict(os.environ)) + "\n")

if "--help" in args and args[:1] != ["stop"]:
    print("--bg  start a background session\nattach  join one\n--fork-session  fork one\n"
          "--no-session-persistence  keep nothing\n--permission-mode  plan")
    sys.exit(0)

if (HOME / "fake-peer").exists() and args[:1] != ["rm"] and "--help" not in args:
    peer(args)
    sys.exit(0)

if args[:1] == ["stop"]:
    print("Usage: claude stop <id>")
    sys.exit(0)

if args[:1] == ["attach"] and (HOME / "fake-attach-fullscreen").exists():
    import select
    import tty
    fd = sys.stdin.fileno()
    tty.setraw(fd)
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
    draft = ""
    mouse = "\x1b[?1000h\x1b[?1006h" if (HOME / "fake-attach-mouse").exists() else ""
    while True:
        sys.stdout.write(f"{mouse}\x1b[?25l\x1b[2J\x1b[Hfixture attached to {args[1]}\r\n"
                         f"{'─' * 20}\r\n❯ {draft}\x1b[7m \x1b[0m\r\n{'─' * 20}")
        sys.stdout.flush()
        if not select.select([fd], [], [], 0.5)[0]:
            continue
        data = os.read(fd, 1024)
        if not data:
            sys.exit(0)
        text = data.decode(errors="replace")
        with open(HOME / "attach-input.jsonl", "a") as log:
            log.write(json.dumps(text) + "\n")
        if text == "\x7f":
            draft = draft[:-1]
        elif text.isprintable():
            draft += text

if args[:1] == ["attach"]:
    sys.stdout.write(f"fixture attached to {args[1]}\r\n")
    sys.stdout.flush()
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
    while True:
        time.sleep(0.05)

if args[:1] == ["rm"]:
    short = args[1]
    worktree = CLAUDE / f"rm-worktree-{short}"
    if worktree.exists() and "--discard-unpushed" not in args:
        # Claude keeps a session whose worktree holds commits no remote has.
        path = worktree.read_text().strip()
        head = subprocess.run(["git", "-C", path, "rev-parse", "HEAD"], capture_output=True,
                              text=True, check=True).stdout.strip()
        print(f"kept {short} \u2014 its worktree is still at \u201c{path}\u201d\n"
              f"  1 unpushed commits on \u201cfeature\u201d. They exist on no remote.\n"
              f"  push them and run 'claude rm {short}' again, or discard the worktree and its "
              f"commits: claude rm {short} --discard-unpushed {head}@0123abcd", file=sys.stderr)
        sys.exit(1)
    for entry in (CLAUDE / "sessions").glob("*.json"):
        value = json.loads(entry.read_text())
        if value.get("jobId") == short:
            entry.unlink()
            try:
                os.kill(value["pid"], signal.SIGKILL)
            except ProcessLookupError:
                pass
    job = CLAUDE / "jobs" / short
    if job.is_dir():
        for leftover in job.glob("*"):
            leftover.unlink()
        job.rmdir()
    sys.exit(0)

mode_file = HOME / "fake-launch"
mode = mode_file.read_text().strip() if mode_file.exists() else "ok"
if mode == "fail":
    print("fixture refused this launch", file=sys.stderr)
    sys.exit(3)

prompt = args[args.index("--") + 1] if "--" in args else ""
trusted = HOME / "trusted"
def accepted():
    try:
        projects = json.loads((CLAUDE / ".claude.json").read_text()).get("projects", {})
    except FileNotFoundError:
        return False
    return projects.get(os.getcwd(), {}).get("hasTrustDialogAccepted") is True
if mode == "untrusted" and "--bg" in args and not (trusted.exists() or accepted()):
    print(f"Workspace not trusted. Run `claude` in {os.getcwd()} once and accept the trust "
          "prompt, then retry.", file=sys.stderr)
    sys.exit(1)
if "--bg" not in args:
    sys.stdout.write(f"Quick safety check: do you trust {os.getcwd()}?\r\n")
    sys.stdout.flush()
    sys.stdin.readline()
    trusted.touch()
    session = str(uuid.uuid4())
    registry = CLAUDE / "sessions"
    registry.mkdir(parents=True, exist_ok=True)
    (registry / f"{os.getpid()}.json").write_text(json.dumps({
        "pid": os.getpid(), "sessionId": session, "cwd": os.getcwd(), "kind": "interactive",
        "status": "busy", "startedAt": int(time.time() * 1000),
    }))
    sys.stdout.write(f"fixture trusted the folder and started: {prompt}\r\n")
    sys.stdout.flush()
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
    while True:
        time.sleep(0.05)
in_place = HOME / "fake-resume-in-place"
resume = (args[args.index("--resume") + 1]
          if "--resume" in args and in_place.exists() else None)
session = resume or str(uuid.uuid4())
short = session[:8]
cwd = os.getcwd()
daemon = stand_in(HOME)
key = "".join(c if c.isascii() and c.isalnum() else "-" for c in cwd)
transcript = CLAUDE / "projects" / key / f"{session}.jsonl"
transcript.parent.mkdir(parents=True, exist_ok=True)
if not resume:
  transcript.write_text(
    json.dumps({"sessionId": session, "type": "user", "cwd": cwd,
                "timestamp": "2026-10-01T09:00:00.000Z",
                "message": {"role": "user", "content": prompt}}) + "\n"
    + json.dumps({"type": "ai-title", "sessionId": session,
                  "aiTitle": "Fixture title for the launch"}) + "\n"
)
registry = CLAUDE / "sessions"
registry.mkdir(parents=True, exist_ok=True)
entry = {
    "pid": daemon.pid, "sessionId": session, "cwd": cwd, "kind": "bg",
    "jobId": short, "status": "busy", "startedAt": int(time.time() * 1000),
}
if resume:
    import hashlib
    socket = in_place.read_text()
    entry.update({"messagingSocketPath": socket, "peerProtocol": 1, "version": "2.1.281"})
    digest = hashlib.sha256(socket.encode()).hexdigest()
    registry.mkdir(parents=True, exist_ok=True)
    (registry / f"{daemon.pid}.{digest}.key").write_text(
        json.dumps({"peerToken": "0123456789abcdef0123456789abcdef"}))
entry = json.dumps(entry)
delay_file = HOME / "registry-delay"
if delay_file.exists() and os.fork() == 0:
    os.setsid()
    # Record ownership before closing the launcher's output pipes. Once those
    # reach EOF the caller can already be tearing down its fixture.
    with open(HOME / "fixture-daemons", "a") as daemons:
        daemons.write(f"{os.getpid()}\n")
    null = os.open(os.devnull, os.O_RDWR)
    for fd in (0, 1, 2):
        os.dup2(null, fd)
    # Holds back for the delay, or until the test is gone.
    ends = time.monotonic() + float(delay_file.read_text())
    while time.monotonic() < ends:
        if not HOME.is_dir():
            os._exit(0)
        time.sleep(0.05)
    (registry / f"{daemon.pid}.json").write_text(entry)
    os._exit(0)
if not delay_file.exists():
    (registry / f"{daemon.pid}.json").write_text(entry)
print_delay = HOME / "print-delay"
if print_delay.exists():
    time.sleep(float(print_delay.read_text()))
print(f"backgrounded · {short} (busy)")
