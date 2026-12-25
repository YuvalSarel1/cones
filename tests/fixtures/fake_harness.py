#!/usr/bin/python3
"""Disposable launch targets for the detached-launch tests. No model is contacted.

Installed under a fixture HOME as `.local/bin/claude`, `.local/bin/pi`, `.local/bin/kimi` and
`.local/bin/codex`, which is where `harness::launch_path` looks first, and as the native
`copilot` binary inside a fixture npm package. The shebang names the interpreter directly so `ps` shows
`python3 <path>/pi`, the form pi's process discovery recognises.

`FAKE_LAUNCH` selects the failure being exercised:
  ok       start normally (default)
  no-id    start, print an unusable line instead of a background id
  fail     refuse to start, with a diagnostic on stderr
  twice    codex only: report two threads for the one prompt
  trust    codex only: ask to trust the folder, and wait, until `trusted` in the home names it
  login    pi only: ask a sign-in question, then exit shortly after
  stuck    pi only: ask the same question and wait on it
  nofork   pi only: a --help that names no native fork
"""
import json
import os
import re
import pathlib
import signal
import subprocess
import sys
import time
import uuid

name = pathlib.Path(sys.argv[0]).name
args = sys.argv[1:]
mode = os.environ.get("FAKE_LAUNCH", "ok")

if name == "claude":
    if "--help" in args:
        print("--bg  start a background session\nattach  join one")
        if args[0] == "stop" and os.environ.get("FAKE_NATIVE"):
            print("Usage: claude stop <id>")
        sys.exit(0)
    if mode == "fail":
        print("fixture refused this launch", file=sys.stderr)
        sys.exit(3)
    if os.environ.get("FAKE_NATIVE") and args[:1] in (["attach"], ["stop"], ["rm"]):
        # The native commands on one session, for a machine a test reaches only through cones.
        native = pathlib.Path(os.environ["CLAUDE_CONFIG_DIR"]) / "sessions"
        entry = next(p for p in native.glob("*.json") if p.stem.startswith(args[1][:8]))
        if args[0] == "attach":
            print(f"attached to {entry.stem[:8]} COLORTERM={os.environ.get('COLORTERM')}", flush=True)
            for line in sys.stdin:
                print(f"heard {line.strip()}", flush=True)
            sys.exit(0)
        with open(native.parent / "native.log", "a") as log:
            log.write(" ".join(args) + "\n")
        try:
            os.kill(json.loads(entry.read_text())["pid"], signal.SIGTERM)
        except ProcessLookupError:
            pass
        if args[0] == "rm":
            entry.unlink()
        sys.exit(0)
    session = str(uuid.uuid4())
    if "--resume" in args and "--fork-session" not in args:
        # A saved conversation continues under its own id.
        session = args[args.index("--resume") + 1]
        with open(pathlib.Path(os.environ["CLAUDE_CONFIG_DIR"]) / "native.log", "a") as log:
            log.write(" ".join(args) + "\n")
    # A background launch hands the session to something that outlives the launcher, and a
    # registry entry whose pid is dead is not a session. This stand-in daemon is that process;
    # the test kills every pid it finds in this registry.
    home = pathlib.Path(os.environ["CLAUDE_CONFIG_DIR"])
    home.mkdir(parents=True, exist_ok=True)
    # It ends with the fixture's Claude home, at most ten minutes on, if the test loses it.
    daemon = subprocess.Popen(
        ["/bin/sh", "-c", 'i=0; while [ -d "$0" ] && [ $i -lt 600 ]; do sleep 1; i=$((i+1)); done',
         str(home)], start_new_session=True, stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    registry = home / "sessions"
    registry.mkdir(parents=True, exist_ok=True)
    (registry / f"{session}.json").write_text(json.dumps({
        "pid": daemon.pid, "sessionId": session, "cwd": os.getcwd(),
        "startedAt": int(time.time() * 1000), "kind": "bg", "status": "idle",
        "jobId": session[:8], "entrypoint": "cli",
    }))
    if mode == "no-id":
        print("started, somewhere")
        sys.exit(0)
    print(f"backgrounded · {session[:8]} (idle)")
    sys.exit(0)

if name in ("pi", "kimi", "copilot", "cursor-agent"):
    if "--version" in args:
        print("0.0.0-fixture")
        sys.exit(0)
    if "--help" in args:
        print("--model  choose a model\n--interactive, --prompt  start with an instruction")
        if mode != "nofork":
            print("--fork, --session-id  fork a session under a new id")
        sys.exit(0)
    if mode == "fail":
        print("fixture refused this launch", file=sys.stderr)
        sys.exit(3)
    # A terminal client: hold the pty, report the prompt it was given, and wait to be
    # stopped. This is what a detached launch has to keep alive past its launcher.
    if mode in ("login", "stuck"):
        # A client that is not signed in asks its question instead of taking the prompt.
        sys.stdout.write("No API key found. Starting login flow...\r\n"
                         "Would you like to log in to the fixture? [(y)es, (n)o]: ")
    else:
        sys.stdout.write(f"{name} fixture ready: {' '.join(args)}\r\n")
        if os.environ.get("FAKE_NATIVE"):
            color = [os.environ.get(k) for k in ("TERM", "COLORTERM")]
            sys.stdout.write(f"color {color[0]} {color[1]}\r\n")
    sys.stdout.flush()
    if mode == "login":
        # Up long enough for the launch to read the question, well inside its watch window.
        time.sleep(1)
        sys.exit(1)
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
    # An orphan has lost the loader or host that owned it, so it ends with them.
    while os.getppid() != 1:
        time.sleep(0.05)
    sys.exit(0)

if name == "codex":
    home = pathlib.Path(os.environ.get("CODEX_HOME") or os.path.expanduser("~/.codex"))
    locks = home / "thread-writer-locks"
    if args == ["app-server", "daemon", "start"]:
        # The daemon is what holds a thread, and cones reads that from the lock files its
        # pid keeps open. This stand-in opens every lock that appears and holds it, and ends
        # with its fixture's home: two racing starts both spawn one, and only the recorded
        # pid is killed by the test.
        pid_file = home / "app-server-daemon" / "app-server.pid"
        if not pid_file.exists():
            locks.mkdir(parents=True, exist_ok=True)
            pid_file.parent.mkdir(parents=True, exist_ok=True)
            daemon = subprocess.Popen(
                [sys.executable, "-c",
                 "import glob, os, sys, time\nheld = {}\nwhile os.path.isdir(sys.argv[1]):\n"
                 "    for p in glob.glob(sys.argv[1] + '/*.lock'):\n"
                 "        held.setdefault(p, open(p))\n    time.sleep(0.02)", str(locks)],
                start_new_session=True, stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            pid_file.write_text(json.dumps({"pid": daemon.pid}))
        print(json.dumps({"socketPath": str(home / "control.sock"), "cliVersion": "0.162.1"}))
        sys.exit(0)
    # A remote client: `--remote ADDR -C CWD [flags] -- PROMPT`. The daemon makes the thread
    # on the first turn and tells the launcher nothing, so the rollout is all cones can read.
    cwd = args[args.index("-C") + 1]
    prompt = args[args.index("--") + 1] if "--" in args else None
    if mode == "trust":
        # Codex's own question, which the client answers from the daemon's config.
        trusted = home / "trusted"
        if not (trusted.exists() and cwd in trusted.read_text().splitlines()):
            print("Trust this folder?", flush=True)
            signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
            while True:
                time.sleep(0.05)
    # The daemon serves the provider its home's config names, and says so in the rollout.
    config = home / "config.toml"
    provider = re.search(r'^model_provider\s*=\s*"([^"]*)"', config.read_text(), re.M) \
        if config.exists() else None
    made = []
    for _ in range(2 if mode == "twice" else 1 if prompt else 0):
        thread = str(uuid.uuid4())
        made.append(thread)
        # One clock read: a second that turns between two reads dates the thread a second early,
        # before the launch that made it, and the launch never names it.
        t = time.time()
        now = time.strftime("%Y-%m-%dT%H:%M:%S", time.gmtime(t)) + ".%03dZ" % (t % 1 * 1000)
        lines = [
            {"timestamp": now, "ordinal": 0, "type": "session_meta", "payload": {
                "session_id": thread, "id": thread, "timestamp": now, "cwd": cwd,
                "originator": "codex-tui", "cli_version": "0.162.1", "source": "vscode",
                "model_provider": provider.group(1) if provider else "openai"}},
            {"timestamp": now, "ordinal": 1, "type": "event_msg",
             "payload": {"type": "task_started", "turn_id": "t"}},
            {"timestamp": now, "ordinal": 2, "type": "event_msg", "payload": {
                "type": "item_completed", "thread_id": thread, "turn_id": "t",
                "item": {"type": "UserMessage", "id": "u",
                         "content": [{"type": "text", "text": prompt, "text_elements": []}]}}},
        ]
        day = home / "sessions" / time.strftime("%Y/%m/%d", time.gmtime())
        day.mkdir(parents=True, exist_ok=True)
        # Written whole and renamed: cones reads a rollout's first line once.
        rollout = day / f"rollout-{now[:19].replace(':', '-')}-{thread}.jsonl"
        partial = rollout.with_suffix(".tmp")
        partial.write_text("".join(json.dumps(line) + "\n" for line in lines))
        partial.rename(rollout)
        with open(home / "fixture-threads", "a") as reported:
            reported.write(thread + "\n")
    # A thread is a row once the daemon holds its lock, so both become rows together.
    for thread in made:
        (locks / f"{thread}.lock").touch()
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
    while True:
        time.sleep(0.05)

print(f"unexpected fixture name {name}", file=sys.stderr)
sys.exit(2)
