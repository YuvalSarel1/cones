# The agents folder

[README](../README.md) · [Commands](cli.md) · [Harness support](harness.md)

`~/agents` is a plain folder with one entry for every live coding agent on this Mac and its
[configured hosts](config.md#hosts). Agents and people read it with files and act on it with six
commands. Any agent that can run a shell command can see, message, wait for, start, fork and
stop other agents where their harness supports it. [T3 Code threads](harness.md#t3-code-threads)
show `[T3]` and the selected model in `ps`. Use the number with `send` and `wait`,
follow commands and replies with `tail -f ~/agents/N/log`, or read `N/result`. A background process writes ordinary
files. Nothing is mounted.

```sh
cones folder install      # write ~/agents and the LaunchAgent that keeps it current
cones folder uninstall    # take both away; conversations stay
```

Only `cones folder install` installs anything. After an upgrade, installing again or starting the
dashboard restarts the service on the new version. macOS only: picking a
note up from an `inbox` needs to know whether anybody still holds the file open for writing,
which cones asks `proc_pidinfo`. On Linux every `cones folder` command refuses; the rest of cones
works as before.

Install refuses a `~/agents` that is not empty and was not made by cones, such as one made by
agentsfs, and touches nothing in it. Move it away first.

## Remote hosts

Run `cones folder install` on both Macs. For a [host](config.md#hosts) named `home`,
`~/agents/ps` lists this Mac's agents first, then rows like `home/4198`. The host assigns
its own numbers, so a local `4198` and `home/4198` can be different agents.

```sh
cat ~/agents/home/4198/status
tail -f ~/agents/home/4198/log
~/agents/send home/4198 "rebase when tests pass"
~/agents/wait home/4198
~/agents/start home:~/src/app "fix the flaky test"
```

- A live agent has `status`, `log`, `result`, `mail` and a writable `inbox` here. Each host
  reports only its own agents. Names, drafts and `done/` stay on their Mac. Choose a host
  name free in `~/agents`. A conflict is reported in `ps` and the existing entry stays put.
- Files can lag by a few seconds. Each host is read independently over ssh, normally every
  five seconds. Only changed files and new log text travel. Reads of these files and local
  commands never wait for ssh. If a file is unreadable or exceeds 4 MiB, the agent's row in
  `ps` says which file was skipped. The last copy stays and other files keep updating.
- If a host goes offline, its files stay and `ps` and `status` show the age of the last answer.
  Removing a host or uninstalling clears its files and saves unread inboxes and uncertain
  sends in `STATE_DIR/folder/orphans/`.
- Give `send`, `wait`, `stop`, `ask` or `fork` the full `HOST/NUMBER`. The first three can mix
  local and remote numbers. A delivery failure on one machine does not cancel other sends.
  `start HOST:DIR` resolves `~` and relative paths on that host. Both `start` and `fork`
  print the new `HOST/NUMBER`. Use it with `wait`. Bare `wait` and `send all` stay local.
- The host delivers the note and uses its own ledger to answer `wait`. It sees a stable
  fingerprint of the sending installation and caller in place of a foreign session id.
  After the first reply, `wait` retries a lost connection for up to a minute within its timeout.
  An inbox note is anonymous. If the connection breaks during a send, check
  `~/agents/home/4198/inbox.unsent` and the agent's mail. The note may have arrived.
  The sending Mac journals it before ssh starts and never sends it again, even after a crash.

## Files

No read ever waits.

| Path | What it holds |
| --- | --- |
| `help` | a short map for an agent that has never seen this |
| `ps` | every live agent: number, state, tool, name, folder, parent; the last line says when it was written |
| `4211/` | one agent. The number is its first process id if available, otherwise 100000 or higher. The folder never gives that number to another conversation |
| `4211/status` | first line `starting`, `working`, `idle`, `needs you: ...`, `failed: ...`, `gone` or `draft`; then name, tool, folder, parent, trouble, updated |
| `4211/log` | the conversation. Grows in place, so `tail -f` works. When too long the oldest half goes and the first line says where the whole transcript is |
| `4211/result` | its last answer. While it works, one line: `working: to wait for the answer run: ~/agents/wait 4211` |
| `4211/mail` | who wrote what, and when |
| `4211/inbox` | empty. Append a note and it is picked up within a second; the sender is recorded as unknown |
| `4211/inbox.unsent` | notes that may not have arrived. Nobody sends them again |
| `review` | a symlink to the number, for a name or an old number |
| `done/4198/` | recently finished agents: status, log, result, mail, inbox. A note wakes it. A Claude background session that reports `done` stays at its number, `idle`, while its process waits for the next note |
| `review/` made with `mkdir` | a draft: write `folder`, `tool` and `model`, then a note to `inbox` starts it. Wrong settings show in `status` |
| `send`, `wait`, `start`, `stop`, `ask`, `fork` | the commands, as two-line scripts |

Every file except `log` and `inbox` is replaced whole, so a reader never sees half of one. Data
files are mode 0600; folders and the scripts are 0700. Anything in the folder that cones did not
put there is left alone, also a file put in place of one of cones' own: that file is then no
longer updated, and once it is removed cones writes its own again (a script, when the service
next starts). A symlink put there is replaced, never followed. The folder can be rebuilt at any time, except a note in an `inbox` that
has not been picked up yet.

## Commands

`~/agents/send ARGS` is `cones folder send ARGS`; the script names the cones binary, its
configuration and its state folder in full, so it works from any folder, over ssh and from a shell
whose `PATH` has no cones.

| Command | Waits for | Prints |
| --- | --- | --- |
| `send ID[,ID...]\|all TEXT` | delivery, not the answer | `sent to 4211` per agent |
| `wait [-t SECONDS] [ID...]` | each named agent's answer; with no ID, those the caller started | the answer; with several, each after a `== 4211 name` line, in the order they finish |
| `start [-t TOOL] [-m MODEL] [-n NAME] DIR [TEXT]` | the agent to exist | its number |
| `stop ID...` | the harness to report the outcome | `stopped 4211` or, for Codex, what stopped and whether queued work started |
| `ask ID TEXT` | the answer of a read-only copy; the agent is not interrupted | the answer |
| `fork [-n NAME] ID [TEXT]` | the copy to exist | its number |

- An ID is a number, a name or an old number.
- TEXT is the remaining arguments joined with spaces, or stdin when there are none and stdin is
  not a terminal. It is never changed. A note that starts with `-` goes after `--` or on stdin.
- `all` is every live agent working in or under the current folder, except the caller. A
  closed agent is not opened for it. If cones cannot check which threads a Codex daemon
  holds, the broadcast fails before sending.
- `send review,4211` reaches an agent once, also when both name the same one. A bad local ID or
  malformed remote ID refuses the whole send. Each host checks its own numbers.
- A note to a finished agent reopens its conversation first, as `cones resume` does; it keeps its number.
- `wait` right after `send` waits for the answer to that note, never the one before it, also when
  the service restarts in between and when two notes have the same text. If it can no longer
  tell, it says so and exits 1. A turn that was interrupted ends its `wait` with exit 1.
  When that answer was given before a later note reached the agent, such as one from its
  `inbox`, `wait` waits for the later note's answer instead, as `result` says.
  The `-t` limit includes finding the agents and identifying the caller.
- Waiting for yourself, or with no ID when you started nobody, is an error at once.
- `start` takes any harness cones can launch (`-t claude`, `codex`, `pi`, ...); without `-t`, the
  configured default. A name a live agent or a draft has is refused; a finished agent loses its
  name to a new one.
- `-a` (restricted agents) and `-l` (limits) are refused as wrong usage: the folder starts no
  restricted agents and sets no limits.

Exit codes: 0 done; 1 it could not be done, or a waited-for agent is gone, failed, was interrupted
or needs its user, with what it said still on stdout; 2 wrong usage; 3 the folder is not
installed; 124 `wait -t` ran out. Errors are one line on stderr, `cones: ...`.

## Who is asking

A command runs as a child of its caller, so cones finds the sender by walking the real parent
chain to the nearest listed agent, never from what the caller says. A person at a terminal with no
agent above is the user. A caller with neither, such as a process that detached from its agent, is
recorded as `no agent above`. If a Codex daemon cannot identify which thread ran a command,
`send`, `wait`, `start` and `fork` refuse it.

For T3, a native worker in the parent chain identifies its thread even though the
listed thread has no process to signal. A Codex app-server directly under T3 can
identify a sender by its single open thread writer lock. Multiple locks make the
caller ambiguous and cones refuses delivery. Environment IDs alone cannot establish
the sender of a folder note.

The sender travels where the harness keeps one: Claude's cross-session envelope and Codex's queued
message metadata. pi and OpenCode have no such place, so they get the bare text and the sender is
only in `mail`. A note from the user reaches Claude the same way, so Claude heads it as a message
from another session.

## A note is never lost or sent twice

Every note, from `send` or an `inbox`, is written to `STATE_DIR/folder/notes` before delivery
begins, with the length of the agent's transcript at that moment. A note whose delivery never
began is delivered after a restart. One whose delivery began and did not clearly finish is not
sent again: it goes to `4211/inbox.unsent` and `status` says `trouble ... may not have arrived`.
The same holds for a note an agent took but had not read when it ended. A completed Codex
turn alone does not end the wait for a new note. The daemon must report that it released
the thread before cones treats it as gone.

Claude started with `claude_skip_permissions` and without `"crossSessionInbound": "accept"` in its
settings holds a note from another session until its user approves it. Until then `mail` says
`held: the agent waits for you to approve it`, `status` says `needs you: approve message from
another session`, and `wait` exits 1 with that line. The note becomes `delivered` once it arrives.

A pi or OpenCode client that switches conversations gets a different folder number. Notes in the
old inbox stay with the original conversation.

A writer may keep an `inbox` open and append after it was taken; the taken file is read again
until nobody holds it open for writing.

## What each harness takes

Every agent gets its folder. A command an agent cannot take fails at once with the reason;
`status` does not list them. `wait` needs a transcript that says where a turn ends, which only
Claude Code, Codex and pi write.

| Harness | In the folder |
| --- | --- |
| Claude Code | everything; `stop` only for background sessions, since a Claude in someone's terminal is read and messaged, not stopped |
| Codex | everything for daemon threads, which is what `start` makes; a standalone `codex` client takes no `send`. `stop` interrupts the running turn and closes its background terminals; the thread stays, and a note queued behind the turn then runs |
| pi | read, `wait`, `ask`, `fork`; `send` and `stop` only for clients cones owns |
| OpenCode | `ask`, `fork`; `send` and `stop` only for clients cones owns; no `wait`. `log` points to `cones show`, since the conversation is in a database |
| Grok | `start`, `fork`, `stop` for clients cones owns; no `send`, `ask` or `wait` |
| Gemini, Cursor Agent, Copilot, Amp, Droid, Kimi | `ps` and `start` only |

## The service

`cones folder serve` runs under the KeepAlive LaunchAgent `local.cones-folder`. It writes the
files twice a second and delivers inbox notes. The commands do not talk to it, so they work while
it restarts; only the files and inbox pickup wait for it. One runs at a time, held by
`STATE_DIR/folder/serve.lock`; a second exits 1. Its log is
`STATE_DIR/folder/serve.err.log`.

State lives in `STATE_DIR/folder/`: `agents.json` maps numbers to sessions, `notes/` holds the
notes, `outgoing/` records remote sends and `origin` identifies this installation. Files in
`taken/` may still be open for writing. Unread notes go to `orphans/` at uninstall.

Install and uninstall refuse a `local.cones-folder` LaunchAgent that is not the folder's own. Both
the plist and the service launchd has loaded must run a `cones` binary's `folder serve` on this
`STATE_DIR`; a plist with another label or program, a loaded service running another program, or
a loaded service with no plist is refused.

`cones folder uninstall` boots the service out and moves every `inbox` and `inbox.unsent` that
holds text, and every one of a draft, and every taken inbox file to `STATE_DIR/folder/orphans/`, by rename, so a writer that
still holds one keeps writing to the moved file and a reinstall delivers or launches none of it. A
note picked up from a taken file but not yet delivered becomes unsent. A taken file is named
`taken.SEQ.RANGE.OWNER.TIME`. RANGE is SENT when its first SENT bytes were handed to session OWNER,
or SENT-END while bytes SENT to END were being handed out and may not have arrived. A draft keeps
its folder and settings. Then it removes only the files and folders the folder made, as each one's
mark says, never through a symlink. What is not the folder's own stays, and so does `~/agents` when
anything is left in it. Agents and their conversations are not touched.
