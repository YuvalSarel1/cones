# The dashboard

[README](../README.md) · [Configuration and runs](config.md) · [Harness support](harness.md) · [Commands](cli.md)

`cones` shows native sessions and recent runs, including sessions started elsewhere. No jobs
file is needed. This guide covers controls; [configuration](config.md) owns field names,
defaults and accepted values.

## Navigation

The summary counts working, input, idle and done sessions, and failed ones, after input,
while there are any. A blue `❯ shell`
count joins them while a session's turn has ended with a background shell still running; only
Claude Code reports that, see [state](harness.md#state). That ended turn is an unread completion
like any other. `N% other` ends the line: the processor share, in percent of one core, of
every process outside the sessions' process trees, such as a dev server an agent started
detached or a harness's spare process. The kernel keeps no link from those back to a session,
so no row is charged for them. `! stale` means a
read failed: previous rows remain visible with the error until a refresh succeeds.

A green `✉` before the title marks an unread completion. Viewing its painted live pane or focusing its loaded output
preview clears it. Merely selecting a row before its content loads does not. Input requests
remain until the harness reports resolution. Read markers are shared across dashboards and
survive restart; existing completions form the initial baseline. Turns that begin and end
between reads with identical final replies cannot be distinguished.

Use `ctrl+f` with `:attention` for input requests and unread completions, or `:unread` for
completions alone. Append text to narrow the results. Optional desktop notifications use
`start.notify`, default off; the focused session stays quiet. A session waiting for input
is quoted by what it reports asking, such as a Claude background job's question, cut to one
line; one that reports nothing says `needs input`. On a waiting row the composer's
placeholder points at Enter, which opens the session to answer it; typed text still starts
a new agent. Job failure notifications have
a separate setting.

| Key | Action |
| --- | --- |
| `↑ ↓` | Select rows; up past the first table reaches the menu. |
| `enter` | Open the selection with an empty composer; submit an instruction with text. |
| `shift+enter` | Open the selection fullscreen once; insert a line break with text. Alt+Enter is also accepted. |
| `tab` | Complete a directory path in the composer; otherwise enter the pane. Native viewer behavior is below. |
| `→` | With an empty composer, enter the pane or open the session fullscreen if the pane is off. |
| `ctrl+e` | With an empty composer on a session, unfold every [column value](config.md#list-settings) and its id, pid, start time, transcript and fork parent under the row, grouped as agent, usage, time, process, source and reply; again, or moving, folds them. On a job, edit it. |
| `ctrl+z` | Return from a viewer or screen to the list. |
| `ctrl+\` | Toggle the pane; in a focused screen, switch split/fullscreen. Also `ctrl+4`. |
| `esc` | Cancel the current action or draft, then back out; with nothing left, a second press within 1.5 seconds quits. Native viewers receive Escape. |
| `ctrl+c twice` | Quit within 1.5 seconds from the list or an agent viewer. Shell viewers keep Ctrl+C for interrupts. |
| `ctrl+o` | Open the selected harness's [launch settings](#launch-settings). |
| `ctrl+d` | Start the [coordinator](cli.md#coordinator) for the selected folder; refuse an existing live coordinator. |
| `?` | List the current keys under the composer when it is empty; the next key closes them. In a draft or search it is typed. |
| `ctrl+g` | Open Help from anywhere in the list. |

Click a row to select it; click its pane or press Enter/Tab to focus the viewer. The footer
is one line: the selection's or draft's two most useful keys, then `? shortcuts`, or
`ctrl+g help` while `?` would be typed. Help lists the rest. A problem, such as
a failed action or a path that does not exist, is written in bold yellow on the rule over the
composer and stays until the next key. Fullscreen viewers
have a bottom strip with the session title, fleet counts, input requests and return keys.

## Menu

The menu has `jobs`, `config` and `help`. Choose with Left/Right or a click. Screens use the
pane when enabled, otherwise the full frame. Menu and tab rows scroll to keep their selection
visible in narrow layouts. Column pickers open from Config.

### Jobs

Jobs appear in file order, followed by `new job` and the newest 200 visible runs. Enter runs the selected job; `ctrl+e` edits
it with an empty composer. Removal stops a live run or deletes an idle job. The optional next
run column follows the configured schedule; it does not confirm that launchd loaded it.

Open `new job`, or submit a drafted instruction on the Jobs menu button. The wizard asks:

| Question | Answer |
| --- | --- |
| `what` | Task, seeded from the composer. |
| `where` | Directory, initially the selection's. Tab completes paths. |
| `when` | `once`, `hourly`, `daily`, `weekdays`, `weekly` or `cron`. |
| `at` | `09:00` for daily/weekdays, `mon 09:00` for weekly, or a five-field cron. Hourly uses `0 * * * *`. |
| `name` | Task slug until edited; follows the [job name rules](config.md#job-fields-and-defaults). |

Arrows select answers, Enter accepts, and Escape cancels. Backspace on an empty answer goes
back. Untouched answers keep their defaults. A `once` task uses the first job's policy or the
built-in policy and creates no job. Scheduled tasks expose overrides in `runs`; Backspace
restores inheritance and Enter on a setting saves.

Saving validates the file and updates only the chosen job block, preserving comments and
formatting. Save and delete [install schedules](config.md#schedules). Errors keep the form open.

### Columns

Config's column settings open a picker with Sessions, Runs, Jobs and History tabs. Each tab
remembers its cursor. Up past the first column reaches the tabs; Left/Right switches tabs.

| Key | Action |
| --- | --- |
| `space` | Show or hide the selected column. |
| `[` `]` | Move a shown column earlier or later. |
| `backspace` | Restore this table's defaults. |
| `←` or `esc` on a column | Return to Config. |
| `tab` or `ctrl+z` | Return to the dashboard list. |

Click a checkbox to toggle visibility or a row to select it. `[x]` shows visibility, the
number shows saved order, and `›` shows focus. Every change saves that table's setting and
updates the display. A failed save retains the previous selection. An explicit empty set
hides all optional columns; reset removes the override. See [column values](config.md#list-settings).

### Config

The editor has three tabs: `cones` for display settings, `harnesses` for availability and
shared AWS settings, and `runs` for run policy. Up past the fields reaches the tabs;
Left/Right or `[` `]` switches groups. Each group remembers its selected field.

A `*` marks configured values; inherited values are dim. Unset native choices say `harness
default`; unset AWS settings say `AWS default`. The fixed hint shows the default/reset value.
Press `?` or F1 for the full explanation; F1 also works while editing text.

| Control | Interaction |
| --- | --- |
| Choice | Left/Right or Space cycles and saves. Enter opens a list; confirm a choice to save, Escape to cancel. |
| Number | Arrows step values; validation enforces the allowed range. |
| Text | Enter edits, Enter saves, Escape restores. Empty values omit overrides. |
| Reset | Backspace restores the built-in value. |
| Columns | Enter, Right or Space opens the picker. |
| Folders | Open the pinned list; Enter edits/adds, `ctrl+x` removes a pin. |
| Connectivity | Enter, Right or Space checks installed CLIs and required launch flags without writing. |

Changes save immediately. Escape closes Config; Tab or Ctrl+Z returns to the list. Validation
errors identify the field; write failures retain the entered value for retry. An unreadable
configuration is reported and cannot be overwritten through this screen.

Saves preserve job blocks. They do not reinstall schedules, so changing captured environment
settings requires a subsequent job save. Model, effort and provider controls live in the
composer's [launch settings](#launch-settings).

### Help

Help shows one short card each for the list, history and viewers, scrolled to the one you
pressed it from. It covers cones-specific actions; screen footers show navigation.

Type to search. `shift+tab` switches between words and meaning using the same local search
as [history](#history). Word search needs no model download. Matches keep their headings;
Escape or Ctrl+U clears the query, and Escape on an empty query returns to the list. Ctrl+G
closes Help directly.

Bindings are embedded at build time. See [binding definitions](bindings.md) for the complete
key source and how to change it. There is no runtime binding editor or override file.

## Sessions and runs

Sessions group by directory or state, with input requests first in state grouping. Linked
Headings go two levels deep at most: a folder or a tag at the top, and tags inside a folder.
Tree lines run from each heading to what it holds, after the state and harness marks so those
stay in one column: a folder's own rows, then its tags, `├─` for each and `└─` for the last,
with a tag's rows one level further in. A linked Git worktree's sessions sit in their
repository's folder under a heading of its own, `└─ ⑂ NAME`, at the tags' level. A worktree
session listed elsewhere, under a tag, names its worktree dim after its title,
`fix pager · in ⑂ NAME`. [`worktrees: inline`](config.md#list-settings) lists every
worktree session that way, among its repository's own, and `worktrees: folder` lists every
worktree as a folder of its own instead. Every heading counts its sessions that are working, at a shell,
waiting for input, failed or done, in the header's marks and colours, after its name; idle
sessions go uncounted.

Folder and tag headings take the cursor. With nothing typed, `←` on a heading folds it, `←`
on a folded tag folds its folder too, and `←` on a session does nothing. A folded heading keeps its counts, says
how many sessions it hides, `· 3 folded`, and takes the cursor; `→` or Enter unfolds it. Folds
are kept in `state/folded.json` across restarts. State grouping does not fold. Actions use the actual working directory. Sessions sort oldest first by reported start, with unknown starts last;
[`sort`](config.md#list-settings) can order them by last activity or by hand instead. Forks
follow visible parents. A job's run sits among the sessions in its folder, titled `◆ JOB` and
drawn as its agent's session row, cpu and activity chart included, while its agent is listed, while it is supervised and until its
finish is read. The [Jobs](#jobs) screen keeps the full run list.

[Column settings](config.md#list-settings) control each table independently. Identity and row
icons stay visible. The default last reply column hides with the pane open; an explicit
selection keeps it. Columns grow to fit changing values and refit when a row joins or leaves; `whole_columns`
controls clipping in narrow lists. Times display in the local timezone.

| State | Display |
| --- | --- |
| `active` | Animated bar, working |
| `blocked` | Yellow bar, input |
| `idle` | Dim low bar, idle |
| `done` | Green check, done |
| `failed` | Red cross, failed |
| `stopped` | Dim low bar, stopped |
| Unknown | `-` |

Harness marks stay still. The coordinator has an orange `★` title, identified by its claim.
An external session without native attach support cannot be joined. Where cones reads the
harness's conversations the preview shows its conversation as it is written, the same view
history rows use. Enter says `take over` and opens the ctrl+y menu, whose first entry,
`take over here`, stops the client in its own terminal or [on a phone](cli.md#resuming-and-forking), waits for it to exit,
and resumes the conversation in a pane here, in the session's own folder and beneath the
agent that started it, if any. That agent is first sent a note naming the session and telling
it to `cones wait` on it rather than start the work again, since the run it holds, such as a
`codex exec`, ends. A turn the stop interrupted continues: once the resumed session takes notes,
it is asked to carry on where it left off. A harness that cannot resume says `watch` and
Enter focuses the preview. A harness with no readable conversation says `own terminal`, and Enter names that
terminal as the only way in. A warning wider than the composer's rule ends in `…`.

| Key | Action |
| --- | --- |
| `ctrl+x twice` | Confirm stop or removal. |
| `ctrl+s` | Group by state or directory. |
| `ctrl+f` | Filter; Enter keeps it, Escape clears it. |
| `ctrl+h` | Show or hide history. |
| `ctrl+n` | Rename a Claude, Codex, pi or OpenCode session, as [`cones rename`](cli.md#renaming-a-session) does. |
| `ctrl+p` | Toggle a session highlight, kept in `state/tags.json` across restarts. |
| `ctrl+y` | [Fork a conversation](#fork-a-conversation). |
| `ctrl+q` | [Session actions](#session-actions): send a note, ask a side question or compact. |
| `ctrl+l` | Choose the [place](#places) a session sits in. |
| `ctrl+t` | Pin a session above every group, or unpin it. |
| `ctrl+b` | [Reorder a row](#places) inside its group. |
| `ctrl+r` | Refresh now. |

Rename accepts a manual name or an empty submission for native automatic naming. Codex's
suggestion is accepted once ready. A key, paste or mouse action cancels a pending handoff.
An external interactive Claude client supports manual transcript naming only; the name
outranks the agent name the client writes later. pi and OpenCode take a typed name only,
through the reporter of a client cones owns.

The first `ctrl+x` arms the action; another key cancels it. Expiry uses `confirm_secs`.
The row disappears while the action runs and returns if it fails.

| Selection | Confirmed action |
| --- | --- |
| Live session | Its [native stop or removal](harness.md#native-actions). |
| Settled Claude background | Remove the job record; retain the transcript. |
| Run | Remove its session as a session row is removed, stop a run still supervised, and hide the run; retain output and ledger. A refused removal hides nothing. Restore through the [hidden file](config.md#stored-files). |
| Running job | The same for its run; the job stays. |
| Idle job | Delete it and reinstall schedules. |
| Empty folder | Close it; retain the directory and any pin. |

Run previews read the archived/native conversation, falling back to captured events and
stderr. They show messages and tool calls as [history previews](#history) do. Live
output refreshes once per second and follows new text until scrolled back. Enter joins an
available native session, follows a running run's output if unjoinable, or revives a settled
run. A running run's state comes from its agent, so one waiting on input reads `input`. A
resumed run retains its row and original ledger outcome while displaying live values.

### Remote hosts

Each of the [`hosts`](config.md#hosts) in the settings file has a section below `+ add folder`: a
line with its name, then its sessions under `HOST:FOLDER` headings, in the list's own columns.
The columns line up with the local ones, and the header counts both, leaving out a host whose
last answer is old. Activity and process columns show `-`, and `ctrl+s` grouping and unread marks
cover this machine alone. Runs that started no session are left to `cones ls`.

A host is read in the background, five seconds after its last answer, so a slow or sleeping one
never holds up the list. `ctrl+r`, or this machine waking, reads it at once. When a read fails,
its line says `unreachable` or `cannot list it`, with the reason below, and reads grow up to a
minute apart. Its last rows stay, dimmed, and the line says how long ago it answered.

| Key on a remote session | What it does |
| --- | --- |
| `enter`, `→`, `tab` | Opens the session in the pane, live, as it would on its own machine. One started from a phone has no terminal to join, so Enter offers to [take it over](cli.md#resuming-and-forking) there and opens it here. A session in a plain terminal there cannot be joined; the pane's error says so. |
| `ctrl+x` twice | Stops it and takes it off the host's list, as [`cones rm`](cli.md#remote-hosts) does. |
| `ctrl+n` | Renames it. |
| `ctrl+y` | Forks it there, on its own harness. A session started from a phone can be taken over instead. |
| `ctrl+q` | Reads its conversation, sends a note, asks a side question or compacts it. |

Leaving the pane, quitting or losing the connection ends the view and not the session. A lost
connection closes the pane and says so; Enter opens it again. A client in a cones terminal, such
as pi or OpenCode, shows its current screen without scrollback, and opens in one dashboard at a
time.

An instruction typed on a remote row starts a session on that host, in that row's folder, with
the composer's harness and otherwise the host's own settings; it carries no images. A failed
start restores the instruction. To start in a folder with no session yet, type `HOST:PATH`, such
as `home:~/src/app`, on [`+ add folder`](#add-a-folder); `ctrl+x` twice closes it. Placing,
highlighting, coordinating and launch settings are for this machine's sessions, and say so.

### Places

A session is listed once, in exactly one place:

| Place | Row |
| --- | --- |
| Its folder | Under the folder's heading. A session placed nowhere sits here. |
| `# NAME` | In a group above the folders, which can hold sessions from any folder. Each row names its folder's last part, dimmed, after the title, `· in research`. |
| `folder › # NAME` | Under an indented `# NAME` heading inside the session's own folder. |
| `pinned` | In the group that heads the list, also naming the folder. |

A group exists while a session sits in it; the last one leaving removes the heading, and an
open folder keeps its row with `no sessions here`. Removing a session's place returns it
to its folder, so a session never leaves the list. A place changes only the view: the folder
still decides where the session runs, its coordinator and its comms. Giving a session a place
moves it there, out of the one it was in; nothing lists a session twice.
Grouping by state lists each session once and ignores places other than `pinned`.

`ctrl+l` opens a checklist of places for the selected session: its folder, every tag a
session carries, `pinned`, and `+ new tag…`, where a name typed on the row and Enter add it,
checked, and keep the checklist. Space checks or unchecks a line, Enter keeps the checklist and
Escape discards it. Checking a tag or `pinned` unchecks the others, since a session has one
place. Delete or Backspace on a tag's line marks it struck through, and Enter then takes
that tag off every session, not only the selected one, returning each to its folder; a press
again unmarks it. The folder alone lists the session in its folder, a tag alone lists it in a
group above the folders, and the folder with a tag nests that tag inside the folder. Unchecking
everything returns the session to its folder. `ctrl+t` pins the session, or unpins it back to
its folder. A worktree
session's folder line names the folder that lists it: its repository, or under `worktrees:
folder` the worktree.

Tag headings are drawn in cyan, so a group of tagged sessions does not read as a folder.

With the mouse, press a session row, drag it and release. The row it would drop on is
underlined. A drop moves the session to the place dropped on, a tag of either kind or its own folder. Another folder's heading, or a tag inside another folder, refuses the drop, since a
session keeps its folder, and the footer names the folder that accepts it. A drop on a row of
its own group reorders it there; a row of another group counts as that group's heading.

`ctrl+b` picks up the selected row and highlights it; up and down move it inside its group,
Enter keeps the order and Escape puts it back. A fork or launch listed beneath another session moves with it, and
moves on its own only among the sessions beneath the same parent. A group reordered by hand keeps that order whatever
[`sort`](config.md#list-settings) says, and the footer says so the first time. A session started
from a group other than its folder's, with `ctrl+o` or the composer, runs in the selected row's
folder and sits in that group alone; one started from `pinned` is not pinned.

A conversation that continues under a new id, a fork or a Claude resume, takes the place and
the position of the one it came from until it is given its own. Places and hand orders live in
[`tags.json`](config.md#stored-files); [`cones place`](cli.md#placing-a-session) writes the same
file.

### Add a folder

`+ add folder` is the last session-list row. Type a path there; `~` expands and relative
paths use the dashboard's cwd. The directories the path could still become are listed under
the row as it is typed, up to twelve; hidden names require a `.` prefix. Tab completes as a
shell's menu does: it grows the path to the longest shared prefix and adds the `/` to a
complete name such as `~` or `..`, and once the path cannot grow it walks the listed folders,
wrapping at the end. On a listed folder Enter takes it into the input, where the folders
under it are listed and a second Enter opens it; `/` or any other character takes it and
keeps typing, and Escape returns to the input. Enter on the input
opens the typed folder and selects it, or its first session when it has any. A path that
does not exist asks first; a second Enter creates it with its parents, any other key keeps
typing. Other invalid paths retain the input. Escape clears it.

Pinned folders, the `folders` setting in Config, are suggestions, not rows. The row lists
every pin the list does not already hold open, filtered by path fragment, after the typed
path's own directories. It does not build suggestions from past sessions. Aliases are
deduplicated; a deleted directory asks to be created again when chosen.

An open folder stays in the list: when its last session leaves, it remains as an empty row
until `ctrl+x` closes it or the directory is deleted. Every folder a session is listed in
opens this way, with two exceptions. A launch listed beneath its launcher is not listed in its
folder, so that folder stays closed. A folder [`cones launch`](cli.md#starting-a-session)
started a session in leaves the list with its last session, unless it was already open or you
start a session there from the dashboard. Open folders are kept in the state directory, not the
configuration, so they survive a restart without becoming pins. Closing a pinned folder offers
it again.

### Session actions

`ctrl+q` lists what the selected row's harness supports: `send a note…` as
[`cones send`](cli.md#comms) sends it, `ask a side question…` as [`cones btw`](cli.md#asking-a-side-question)
asks it, and `compact the conversation` as [`cones compact`](cli.md#compacting-a-session) runs it.
A history row offers only the side question. A note is the owner's own words, sent with no
sender label. Each runs in the background and the status line reports its result or the
harness's error. A side answer replaces the row's preview and stays on that row until the
dashboard quits or the next question on it; the conversation is not changed. A live pi or
OpenCode client known only by its pid, because no viewer has opened it yet, has no
conversation to fork and is offered no side question.

### Fork a conversation

`ctrl+y` asks where the fork goes. Each row names the harness and the model `ctrl+o` set for
it; Enter on the first row is the native fork.

The native fork covers live or historical Claude, Codex, pi and OpenCode conversations. It
creates a new identity in the same folder, sends no instruction and preserves the composer
draft. Claude forks use persistent interactive terminals. Forks do not create worktrees.

Any other row starts a new session in that harness, in the same folder, whose first prompt
is the conversation's last 40 messages as `cones show` prints them (at most 64 KB, newest
end kept) and the transcript's path, to read further back. It asks the agent to wait
for your next instruction. It is listed beneath its parent like a native fork, but it is a
new conversation: it carries none of the source's
tool results beyond their names and inputs, files read, system prompt, hidden reasoning or
earlier messages. A harness whose transcript cones cannot read offers only its native fork.

The new row appears beneath its visible parent, with indentation confined to the title.
`STATE_DIR/relations.json` records confirmed links. A fork whose parent ended or is listed in
another group, such as beneath the agent that launched it, is an ordinary row; `ctrl+e` still
names its parent. Missing transcripts, archived sources and unsupported CLIs
are reported before launch.

### History

`ctrl+h` shows conversations below the live list, newest activity first, and hides them again
with any search cleared. Live sessions and the Claude conversations of runs in the session list
are excluded.
Pages contain 50 rows; moving beyond a page loads more. [Historical sources](harness.md#historical-sessions) define inclusion.

Typing or pasting with history selected searches titles, folders, harnesses, IDs and visible
conversation text beyond loaded pages. Matching conversations appear once, with excerpts
where needed. Selecting a result previews its passage; Enter resumes. In the explicit
Ctrl+F field, Enter keeps the filter. Escape clears the query, then hides history.

`shift+tab` switches search modes:

- **Words:** a passage must contain at least two of the query's words, or its only word, and
  passages holding more of them rank higher. Common English filler is dropped, except when
  the whole query is filler. Titles and other metadata are also searched.
- **Meaning:** local MiniLM compares the whole query, as typed, with passages and marks
  results `≈`. The first use downloads about 90 MB. Conversation text and queries stay on
  the machine. English works best; similarity below 0.4 is discarded. Model failures are
  reported; Ctrl+R retries.

Ctrl+R refreshes history; reopening it also refreshes. During meaning search it can fill the
embedding index for every conversation and reports progress; a second Ctrl+R cancels that
work. Filling stops while history is hidden unless `start.index` is on, which fills it in the
background from startup; [`cones index`](cli.md#building-the-meaning-index) finishes it from a
terminal. With `start.index` off, meaning search shows a notice and ctrl+o opens that setting. The rebuildable cache is under `STATE_DIR/search/`. Browsing without a query loads no
model, and live session polling does not rescan history.

Previews show chronological messages, Markdown replies and tool calls, excluding thinking.
Each Claude Code, Codex and pi call shows its first three result lines, as Claude Code
does; ctrl+o in a focused preview shows every call's whole input and result, up to 4 KiB
each, and again collapses them. Other harnesses show the call without its result. The initial view starts at the latest message or search match.
Scrolling loads more in bounded pages; oversized messages mark omitted text. Native themes,
extensions and interactive widgets are not reproduced. Live pi/OpenCode rows without owned
viewers, and settled sessions without clients to join, use the same read-only presentation.
Live previews refresh once per second.

In a focused preview, arrows, page keys and the wheel scroll. Home/End reaches the loaded
beginning/latest text. Ctrl+O expands or collapses tool calls. Tab, Escape or Ctrl+Z returns; Ctrl+R rereads at the bottom. `c` copies
the last response, one of its fenced code blocks, or session details. Incomplete blocks are
marked and copied text excludes terminal escapes.

Right from a Claude or Codex history preview opens the context inspector. Browse categories,
entries and text with Right; Left returns. It distinguishes recorded content, named sources
and files merely present on disk, including mismatches with recorded copies. Unreported
token counts stay unknown. It is unavailable for live rows, runs and other harnesses.

Enter resumes with the recorded native home and folder while preserving the composer draft.
History offers no delete action or recent-session switcher. Browsing previews and context
starts no native client.

## Viewer

A focused viewer stays in the pane; otherwise it follows the selection. Rows never display
another session's output. Folder and job rows may retain the last focused viewer. Resting on
a joinable session prepares its client, waking the worker of a done Claude background
session; a session needing revival waits for explicit entry.
Saved Codex threads also wait for entry if their daemon is gone.

Quitting or crashing the dashboard leaves hosted shells, pi, OpenCode, experimental launchers
and interactive Claude forks running. Reopen with the same state directory and Enter
reconnects to the process and its draft. One dashboard may attach to a host at a time.
`ctrl+x` twice stops it. Host crashes and machine restarts end these processes; conversation
history remains resumable where the harness provides it. Claude background sessions and
Codex daemon threads keep native ownership, while their attach clients close and draft
behavior remains native.

| Native viewer input | Behavior |
| --- | --- |
| `ctrl+z` | Return to the list, including with a draft. |
| `tab` / `←` | Return from a recognized empty native editor; otherwise remain native. Exceptions below. |
| `ctrl+c` | Quit confirmation in agent viewers; interrupt foreground commands in shell viewers. Use Escape to interrupt an agent turn. |
| `ctrl+\` | Switch split/fullscreen. |
| Other keys | Pass through, including Escape, Shift+Tab and modified arrows. Some terminal encodings lose modified-key distinctions. |
| Shift+PageUp/PageDown | Scroll emulator history. |
| Left drag | Select pane text; release copies it. |
| Wheel | Scroll the pane under the pointer; native mouse clients receive events, otherwise emulator history scrolls. Shift+wheel always scrolls the emulator. |
| Paste | Preserve native bracketed paste. Empty paste events become Ctrl+V for image paste. |

OpenCode returns with Left from its standard empty editor but keeps Tab native. Experimental
launchers keep both keys native. Zsh returns with Tab/Left from an empty command line;
continuations and foreground programs keep them. Other shells keep both native.
If a key does reach Claude Code at its empty prompt and opens its own agent list, cones
returns to its list and closes that client.

Clicks in scrolled emulator history stay with the emulator. Typing returns to the live
screen.

Cones reads the mouse on every screen. The wheel moves through the list one row per report and scrolls the
pane, preview, Help or editor under the pointer. A left drag selects text in any of them and
copies it on release, kept inside the region where the press landed. A left drag on the
divider between list and pane moves it instead; a short heavy grip follows the pointer
along the divider, the whole divider lights up while dragged, the pane keeps 30 to 70 percent of the frame, its viewer is resized as for a terminal resize,
and the release saves the share as [`pane.ratio`](config.md#pane). `alt+m` hands the
mouse to the terminal, for a selection that crosses regions, and takes it back. A link a
client prints with OSC 8 reaches the terminal around cones, which opens it on its own link
click; a pane's child gets `FORCE_HYPERLINK=1` unless set, since it cannot see the outer
`TERM_PROGRAM` that Claude Code reads to decide whether to print links. A path a pane prints as plain text, such as `src/main.rs:12`, is drawn as a
`file://` link when it names an existing file or folder, read from the session's folder or a
shell's current one; the `:line` suffix is shown inside the link but not passed on. While
cones reads the mouse, Ghostty takes a link click only with shift added, as cmd+shift+click,
or after `alt+m`. Images a client draws with the kitty graphics protocol's virtual
placements, as Claude Code does, show in the pane when cones runs in Ghostty or kitty outside
tmux; elsewhere their cells are blank. Claude Code draws none in a background session on its
own, so a launch, fork or resume from such a terminal passes it
`CLAUDE_CODE_FORCE_TERMINAL_IMAGES=1` through `--settings`, and other panes get it in their
environment unless it is already set. A session started before that, or by `cones launch`,
shows none: Claude keeps the options a background session was started with. Placements at the
cursor and images named by file path are dropped. Cones also names the selected row's folder to the terminal as its working
directory with OSC 7, and its own folder again on quit. See
[diagnostics](cli.md#diagnostics) for delays.

## Composer

Type an instruction and Enter to launch in the selected folder. With no folder selection,
the dashboard's cwd is used. An instruction shorter than
[`start.min_prompt`](config.md#start), 4 characters by default, starts nothing. Submitting on Jobs opens its wizard. Shift+Tab cycles through
[visible enabled harnesses](config.md#composer-harnesses), then the terminal. If every launcher
is hidden, the terminal remains available.

For `terminal`, Enter opens an interactive shell or runs the drafted command in a new one.
The shell comes from executable `$SHELL`, then the account shell, then `/bin/sh`. With an empty
command field, Enter reconnects to a selected owned terminal. Commands and agent instructions
keep separate drafts. Escape clears a command, then returns to the default harness.

Launch preparation selects a temporary row and keeps the list usable until the viewer is
ready. Discovery fills in native identity without reclaiming selection after you move away.
Escape or Ctrl+Z cancels pending preparation. Failure or cancellation restores the instruction
unless you have typed new text. [Identity limits](harness.md#composer-identity) vary by harness.

### Launch settings

Ctrl+O opens model, effort and provider controls available for the selected harness, with the
composer draft intact. It is unavailable where the composer names no harness. Amp and Droid
have no settings here.

Changes immediately write `defaults` in the settings file; closing the picker keeps them. Scheduled
jobs use applicable new defaults on their next run, while running sessions retain their launch
settings. There is no separate set of interactive launch defaults. Controls match Config;
Escape, Tab or Ctrl+O closes the picker.

### Text and images

The composer wraps up to eight rows. Standard cursor, word movement and deletion keys edit
text; Shift+Enter, or `\` before Enter, inserts a newline. A click in the text moves the cursor there. In a draft
of several rows Up and Down move the cursor between rows, and move the list selection only
from the first and last row. Ctrl+E edits a selected job only when the composer is
empty. See [the binding source](../assets/bindings.yaml) for all aliases.

Ctrl+V pastes clipboard images through `osascript` on macOS and `wl-paste` or `xclip` on
Linux. Temporary PNGs appear as
`[Image #n]` markers, delete as one unit and expand to their paths at launch. A paste of
only existing image file paths, escaped or quoted as Finder drags write them, becomes the
same markers. Other text pastes insert at the cursor.
