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
  pause    hold the reply after a folder note was delivered
  retry    return one short wait, drop the next connection, then answer normally
  observe  record folder replies for the incremental transfer check
  cut      run it, and drop the connection with nothing at all having come back
  echo     run it where cones records its arguments in `argv.jsonl` and prints `said`
  lost     run it, then drop the connection before anything comes back but the greeting
`-t` runs the command on the caller's terminal instead, which stays its stdin.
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
tty = "-t" in sys.argv
script = b"" if tty else sys.stdin.buffer.read()
with open(root / "ssh.jsonl", "a") as log:
    log.write(json.dumps({"args": sys.argv[1:], "stdin": script.decode()}) + "\n")

if mode == "retry" and b'"Wait":' in script:
    if not (root / "turn").exists():
        (root / "turn").touch()
        # Let the real host answer a zero-length turn without a 30 second sleep.
        import re
        script = re.sub(rb'"secs":\d+,"nanos":\d+', b'"secs":0,"nanos":0', script)
    elif not (root / "dropped").exists():
        (root / "dropped").touch()
        mode = "lost"
if mode == "down":
    sys.exit(print("ssh: connect to host desk.invalid port 22: Operation timed out", file=sys.stderr) or 255)
if mode == "locked":
    sys.exit(print("me@desk.invalid: Permission denied (publickey,password).", file=sys.stderr) or 255)
if mode == "hang":
    time.sleep(600)
if sys.argv[sys.argv.index("--") + 1] == "slow-alias":
    (root / "sleeping").touch()
    mode = "slow"
while mode == "slow" and root.exists() and not (root / "go").exists():
    time.sleep(0.05)

home = root / {"bare": "bare", "old": "old", "echo": "echo"}.get(mode, "desk")
env = {
    "HOME": str(home), "PATH": "/usr/bin:/bin:/usr/sbin:/sbin", "SHELL": "/bin/sh",
    "CLAUDE_CONFIG_DIR": str(home / ".claude"), "CONES_TEST_FAST": "1",
    "FAKE_NATIVE": "1", "ECHO_ROOT": str(root),
}
if tty:
    # ssh carries the terminal's name only with a terminal.
    env["TERM"] = os.environ.get("TERM", "dumb")
if mode == "bare":
    # The machine running the tests may have a cones of its own in these.
    script = script.replace(b":/opt/homebrew/bin:/usr/local/bin", b"")
command = " ".join(sys.argv[sys.argv.index("--") + 2:])
if tty:
    if not sys.stdin.isatty():
        sys.exit(print("no terminal", file=sys.stderr) or 255)
    child = subprocess.Popen(["/bin/sh", "-c", command], env=env, cwd=home)
    while child.poll() is None:
        if (root / "mode").read_text().strip() == "down":
            child.terminate()
            sys.exit(print("Timeout, server desk.invalid not responding.", file=sys.stderr) or 255)
        time.sleep(0.05)
    sys.exit(child.returncode)
# A login shell's startup files may print before the command does.
sys.stdout.write("welcome to desk")
sys.stdout.flush()
done = subprocess.run(["/bin/sh", "-c", command], input=script, env=env, cwd=home,
                      stdout=subprocess.PIPE if mode in ("lost", "cut", "observe") else None)
if mode == "observe":
    if b'"Read":' in script:
        with open(root / "replies", "ab") as replies:
            replies.write(done.stdout.split(b"cones-remote-ready\n")[-1])
    sys.stdout.buffer.write(done.stdout)
if mode == "pause" and b'"Send":' in script:
    (root / "delivered").touch()
    while (root / "mode").exists() and (root / "mode").read_text().strip() == "pause":
        time.sleep(0.05)
if mode == "cut":
    # What the login shell said still arrives; nothing after it does.
    sys.exit(print("client_loop: send disconnect: Broken pipe", file=sys.stderr) or 255)
if mode == "lost":
    sys.stdout.buffer.write(done.stdout.split(b"cones-remote-ready\n")[0] + b"cones-remote-ready\n")
    sys.stdout.flush()
    sys.exit(print("Connection to desk.invalid closed by remote host.", file=sys.stderr) or 255)
sys.exit(done.returncode)
