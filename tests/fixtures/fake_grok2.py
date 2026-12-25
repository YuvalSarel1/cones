#!/usr/bin/python3
"""A stand-in for Grok Build 2.0.25. No model is contacted.

It draws on stderr and keeps its sessions the way 2.0.25 does, in record shapes copied from
files the CLI wrote: `~/.grok/active_sessions.json` lists every session the client has open,
and `~/.grok/agent-host/sessions/<id>/` holds `meta.json`, `usage.json`, one-line
`grok-session-*` files and `session.sqlite`, whose root blob is a protobuf message.

The instruction after `--` and each line typed afterwards is one turn of two model calls. A
line containing `wait` leaves its turn running; `interrupt` then ends it the way ctrl+c does:
its usage is recorded, the conversation never marks it completed and the context goes.
`/new` opens another session beside the first. FAKE_GROK_BROKEN=1 leaves `usage.json` and the
database half written.
"""
import datetime
import hashlib
import json
import os
import signal
import sqlite3
import sys
import time
import uuid

args = sys.argv[1:]
if "--help" in args:
    print("--always-approve  --session-id <ID>  --fork-session  --trust  --resume  --model")
    sys.exit(0)
signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
home = os.path.join(os.environ["HOME"], ".grok")
broken = os.environ.get("FAKE_GROK_BROKEN") == "1"
started = time.time_ns() // 1000
opened = []


def say(text):
    sys.stderr.write("\r\x1b[K" + text + "\r\n  \u2502 \u276f ")
    sys.stderr.flush()


def now():
    return datetime.datetime.now(datetime.timezone.utc).isoformat()


def varint(n):
    out = b""
    while n >= 0x80:
        out += bytes([n & 0x7F | 0x80])
        n >>= 7
    return out + bytes([n])


def field(number, value):
    if isinstance(value, int):
        return varint(number << 3) + varint(value)
    return varint(number << 3 | 2) + varint(len(value)) + value


class Session:
    def __init__(self):
        self.id = str(uuid.uuid4())
        self.dir = os.path.join(home, "agent-host", "sessions", self.id)
        os.makedirs(self.dir)
        self.messages, self.turns, self.title = [], [], None
        self.write("grok-session-model", "grok-4.7")
        self.write("grok-session-effort", "grok-4.7\nhigh")
        self.db = sqlite3.connect(os.path.join(self.dir, "session.sqlite"))
        if not broken:
            self.db.executescript(
                "PRAGMA journal_mode = WAL;"
                "CREATE TABLE ItemTable (key TEXT UNIQUE, value BLOB);"
                "CREATE TABLE cursorDiskKV (key TEXT UNIQUE, value BLOB);")
        opened.append({"session_id": self.id, "pid": os.getpid(), "pid_start": started,
                       "cwd": os.getcwd(), "opened_at": now()})
        with open(os.path.join(home, "active_sessions.json"), "w") as f:
            json.dump(opened, f)

    def write(self, name, text):
        with open(os.path.join(self.dir, name), "w") as f:
            f.write(text)

    def blob(self, value):
        key = hashlib.sha256(value).digest()
        self.db.execute("INSERT OR REPLACE INTO cursorDiskKV VALUES (?, ?)",
                        ("agentKv:blob:" + key.hex(), value))
        return key

    def message(self, role, *content):
        if not broken:
            message = {"role": role, "content": list(content)}
            self.messages.append(self.blob(json.dumps(message).encode()))

    def save(self, status, context=b""):
        self.write("meta.json", json.dumps({
            "sessionId": self.id, "title": self.title, "createdAtMs": started // 1000,
            "updatedAtMs": int(time.time() * 1000)}))
        self.write("grok-last-active-at", now())
        if broken:
            self.write("usage.json", '{"session": {')
            return
        root = b"".join(field(1, m) for m in self.messages) + field(5, context)
        root += field(52, field(1, self.turn.encode()) + field(2, status))
        manifest = json.dumps({"latestRootBlobIdHex": self.blob(root).hex()})
        self.db.execute("INSERT OR REPLACE INTO ItemTable VALUES "
                        "('agentHost:sessionManifest', ?)", (manifest,))
        self.db.commit()

    def record(self, used):
        """Each finished turn is two calls of 150k input: past a 200k tier only together."""
        counters = {"inputTokens": 300000 * used, "outputTokens": 1000 * used,
                    "cachedReadTokens": 100000 * used, "cacheCreationTokens": 0,
                    "modelCalls": 2 * used}
        self.turns.append({"turnId": self.turn, "endedAt": now(), **counters,
                           "modelUsage": {"grok-4.7": counters} if used else {}})
        total = {k: sum(t[k] for t in self.turns) for k in counters}
        self.write("usage.json", json.dumps({
            "session": {**total, "modelUsage": {"grok-4.7": total}}, "turns": self.turns}))

    def begin(self, text):
        self.turn = str(uuid.uuid4())
        self.title = self.title or f"Fixture {text}"
        self.message("user", {"type": "text", "text": text})
        self.save(1)
        if "wait" in text:
            say(f"waiting: {text}")
            return
        self.message("assistant", {"type": "reasoning", "text": "hm"},
                     {"type": "text", "text": f"reply {os.getpid()}: {text}"})
        self.message("tool", {"type": "text", "text": "tool output"})
        self.record(1)
        self.save(2, field(1, 22113) + field(2, 256000))
        say(f"reply {os.getpid()}: {text}")

    def interrupt(self):
        self.record(0)
        self.save(1)
        say("Turn cancelled by user")


session = Session()
say(f"argv: {' '.join(args)}")
if "--" in args:
    session.begin(args[args.index("--") + 1])
for line in sys.stdin:
    line = line.strip()
    if line == "/new":
        session = Session()
        say(f"new session {session.id}")
    elif line == "interrupt":
        session.interrupt()
    elif line:
        session.begin(line)
