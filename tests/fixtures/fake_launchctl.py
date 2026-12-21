#!/usr/bin/env python3
"""launchctl for tests, named by CONES_TEST_LAUNCHCTL: the real one addresses the user's own
domain, which no HOME redirection contains. Agents live in `$HOME/launchd/LABEL.pid`.

    print gui/UID/LABEL      0 with `state = running` while its process lives, and the
                             arguments in `$HOME/launchd/LABEL.args`; 113 when not loaded
    bootstrap gui/UID PLIST  start ProgramArguments with the plist's environment and log paths,
                             and HOME=$HOME/account unless the plist names one
    bootout gui/UID/LABEL    SIGTERM it and wait for it to end

Every process it starts is listed in `$HOME/fixture-daemons`, which the fixture kills on drop.
KeepAlive is not played: a test restarts the service itself.
"""
import json
import os
import pathlib
import plistlib
import signal
import subprocess
import sys
import time

HOME = pathlib.Path(os.environ["HOME"])
AGENTS = HOME / "launchd"
AGENTS.mkdir(exist_ok=True)
args = sys.argv[1:]


def alive(pid):
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    # A zombie of ours is not running.
    return subprocess.run(["ps", "-o", "stat=", "-p", str(pid)], capture_output=True,
                          text=True).stdout.strip()[:1] not in ("", "Z")


def pid_of(label):
    try:
        return int((AGENTS / f"{label}.pid").read_text())
    except FileNotFoundError:
        return None


if args[:1] == ["print"]:
    pid = pid_of(args[1].rsplit("/", 1)[1])
    if pid is None:
        sys.exit(113)
    print(f"\tstate = {'running' if alive(pid) else 'not running'}")
    try:
        argv = json.loads((AGENTS / f"{args[1].rsplit('/', 1)[1]}.args").read_text())
        print(f"\n\tprogram = {argv[0]}\n\targuments = {{")
        for a in argv:
            print(f"\t\t{a}")
        print("\t}")
    except FileNotFoundError:
        pass
elif args[:1] == ["bootstrap"]:
    job = plistlib.loads(pathlib.Path(args[2]).read_bytes())
    # launchd gives the account's home, which need not be the one that installed the plist.
    env = {**os.environ, "HOME": str(HOME / "account"), **job.get("EnvironmentVariables", {})}
    env.pop("CONES_TEST_LAUNCHCTL", None)
    out = open(job.get("StandardOutPath", os.devnull), "a")
    err = open(job.get("StandardErrorPath", os.devnull), "a")
    p = subprocess.Popen(job["ProgramArguments"], env=env, cwd=job.get("WorkingDirectory", "/"),
                         stdin=subprocess.DEVNULL, stdout=out, stderr=err, start_new_session=True)
    (AGENTS / f"{job['Label']}.pid").write_text(str(p.pid))
    (AGENTS / f"{job['Label']}.args").write_text(json.dumps(job["ProgramArguments"]))
    with open(HOME / "fixture-daemons", "a") as daemons:
        daemons.write(f"{p.pid}\n")
elif args[:1] == ["bootout"]:
    label = args[1].rsplit("/", 1)[1]
    pid = pid_of(label)
    if pid is None:
        print(f"Boot-out failed: 3: No such process", file=sys.stderr)
        sys.exit(3)
    try:
        os.kill(pid, signal.SIGTERM)
    except ProcessLookupError:
        pass
    while alive(pid):
        time.sleep(0.02)
    (AGENTS / f"{label}.pid").unlink()
    (AGENTS / f"{label}.args").unlink(missing_ok=True)
else:
    print(f"fake launchctl: unknown {args}", file=sys.stderr)
    sys.exit(64)
