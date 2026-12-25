#!/usr/bin/python3
"""Stand in for `ssh` on PATH, with the other Mac a directory beside it. No network is used.

`FAKE_SSH` names the fixture root. `mode` there says how the host behaves, read on every call:
  ok       run the command with the other home and a non-interactive shell's bare PATH
  down     fail as ssh does when the host does not answer
  locked   fail as ssh does when it may not ask for a password
  hang     never answer
  slow     answer after `go` appears in the root
  bare     run the command where no cones is installed
  old      run it where cones is a release from before remote hosts
  lost     run it, then drop the connection before anything comes back but the greeting
Each call's arguments and stdin are appended to `ssh.jsonl`.
"""
import json
import os
import pathlib
import subprocess
import sys
import time

root = pathlib.Path(os.environ["FAKE_SSH"])
mode = (root / "mode").read_text().strip()
script = sys.stdin.buffer.read()
with open(root / "ssh.jsonl", "a") as log:
    log.write(json.dumps({"args": sys.argv[1:], "stdin": script.decode()}) + "\n")

if mode == "down":
    sys.exit(print("ssh: connect to host desk.invalid port 22: Operation timed out", file=sys.stderr) or 255)
if mode == "locked":
    sys.exit(print("me@desk.invalid: Permission denied (publickey,password).", file=sys.stderr) or 255)
if mode == "hang":
    time.sleep(600)
while mode == "slow" and not (root / "go").exists():
    time.sleep(0.05)

home = root / {"bare": "bare", "old": "old"}.get(mode, "desk")
env = {
    "HOME": str(home), "PATH": "/usr/bin:/bin:/usr/sbin:/sbin", "SHELL": "/bin/sh",
    "CLAUDE_CONFIG_DIR": str(home / ".claude"), "CONES_TEST_FAST": "1",
}
if mode == "bare":
    # The machine running the tests may have a cones of its own in these.
    script = script.replace(b":/opt/homebrew/bin:/usr/local/bin", b"")
command = " ".join(sys.argv[sys.argv.index("--") + 2:])
# A login shell's startup files may print before the command does.
sys.stdout.write("welcome to desk")
sys.stdout.flush()
done = subprocess.run(["/bin/sh", "-c", command], input=script, env=env, cwd=home,
                      stdout=subprocess.PIPE if mode == "lost" else None)
if mode == "lost":
    sys.stdout.buffer.write(done.stdout.split(b"cones-remote-ready\n")[0] + b"cones-remote-ready\n")
    sys.stdout.flush()
    sys.exit(print("Connection to desk.invalid closed by remote host.", file=sys.stderr) or 255)
sys.exit(done.returncode)
