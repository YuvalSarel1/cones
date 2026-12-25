# Architecture

cones is one binary in two layers. The control plane puts every coding-agent session on the
machine in one place: it finds sessions from native records, reads their conversations, and
starts, messages, renames and stops them, for a person or an agent alike. Three clients sit
on it, each adding one opinion: the [dashboard](dashboard.md), the
[coordinator](#the-coordinator) and [scheduled jobs](config.md).
[Harness support](harness.md) and [harness definitions](harness-definitions.md) describe what
each harness allows.

## The boundary

| cones owns | The harness owns |
| --- | --- |
| Scheduling and `timeout_min` | Execution and permissions |
| Supervision, ledger and captured output | Native session identity and reports |
| Discovery, display and navigation | Native session operations |

cones never intercepts tool calls or adds a permission engine. A policy guarantee the
harness cannot enforce is a validation error. State, context and usage come from native
reports; missing values stay absent. Cost estimates carry their source and coverage.

## The control plane

Every verb below is a `cones` command, open to any agent with a shell.

| Verb | Command | Notes |
| --- | --- | --- |
| Find | `ls` | Live sessions and runs, by folder |
| Read | `show`, `search` | Starts nothing |
| Launch | `launch` | Detached; prints the id |
| Resume, fork | `resume`, `fork` | Detached; prints the id |
| Message | `send` | Through the harness's `message` |
| Wait | `wait` | Until a session settles |
| Rename | `rename` | The harness's own rename |
| Ask | `btw` | A read-only fork that is not kept |
| Compact | `compact` | The harness's own compaction |
| Stop | `stop` | Keeps the conversation |
| Remove | `rm` | Also closes jobs and folders |

`cones mcp` serves every verb as an MCP tool of the same name, for an agent without a shell.
Which verbs reach which harness is the [capability matrix](harness.md#capabilities). The verbs read every live session, a job's included. `ls` and the dashboard show a job's
session as its run row instead. The dashboard and the commands build the same native commands. The dashboard opens resumes
and forks in its own pane; the commands host them detached. The
[command reference](cli.md) has each verb's flags and output.

## Components

```mermaid
flowchart TB
    subgraph binary ["the cones binary"]
        CLI["main.rs<br/>run launch ls show stop<br/>catchup comms coordinator skill"]
        TUI["tui.rs<br/>dashboard, config screen, Help"]
        RUN["runner.rs + ledger.rs<br/>supervision, records, output"]
        HAR["harness.rs + harness/spec.rs<br/>definitions, adapters, capabilities"]
        FLEET["fleet.rs + codex.rs + agents.rs<br/>discovery from native records"]
        VIEW["viewer.rs + terminal_host.rs<br/>PTY viewers, detached hosts"]
        READ["history search context<br/>transcript cost attention forks"]
    end
    LAUNCHD["launchd agents<br/>systemd user timers"]
    HARNESS["Claude Code, Codex,<br/>OpenCode, pi, others"]
    COORD["coordinator skill<br/>assets/coordinator"]

    LAUNCHD -->|scheduled tick| CLI
    CLI --> RUN
    CLI --> TUI
    RUN --> HAR --> HARNESS
    HARNESS -->|registries, transcripts,<br/>rollouts, databases| FLEET
    FLEET --> TUI
    VIEW --> TUI
    READ --> TUI
    CLI -->|cones coordinator, cones comms| COORD
    COORD -->|cones ls --json| FLEET

    classDef owned fill:#1e293b,stroke:#64748b,color:#e2e8f0
    classDef foreign fill:#3f2d1a,stroke:#b58150,color:#f5e6d3
    class CLI,TUI,RUN,HAR,FLEET,VIEW,READ,COORD owned
    class HARNESS,LAUNCHD foreign
```

## Harness definitions

Embedded `assets/harnesses/*.yaml` files declare paths, reports, native arguments and viewer
policies. `harness/spec.rs` validates and compiles them. Registered native adapters interpret
protocols and authorize supported operations; a YAML declaration cannot create support.
See the [schema and integration requirements](harness-definitions.md).

## Discovery

Readers use native registries, processes, writer locks, transcripts and databases. Identity
is scoped by harness and native home. A process without a known conversation keeps a process
identity; missing conversation fields stay absent. Codex daemon threads remain one session
even when their clients change. See [sources and attribution](harness.md#discovery).

## Remote hosts

`remote.rs` reaches another machine by running that machine's own `cones` over ssh, one command
per request, with no server or daemon on either side. ssh is given the constant command
`/bin/sh -s`; the request is a script on stdin with each value quoted for sh, so no login shell
parses a prompt or a path, and an interrupted request runs nothing. An open session is the one
exception: its terminal takes stdin, so `ssh -t` is given the host's hidden `cones __attach` with
an id checked to hold no shell syntax. A request that may have run is never repeated. Rows carry `HOST:ID`, which
no local lookup matches, and the dashboard keeps them as a row kind of their own. See
[the setting](config.md#hosts).

## Observation cost

Each background refresh shares one process-table read and one read of each native index
among its consumers. `observe.rs` accounts for this work within the observation thread.
Caches invalidate against their source: Codex index/database/WAL changes, or a folder's
`.git` entry and a one-minute repository-layout lifetime. Branches are read from `HEAD`.
Liveness is checked against the kernel before signaling a process.

Native SQLite reads are in process and read-only, with no migrations or transaction held
across refreshes. Failed reads remain errors and are shared within the pass. Debug
`timing.summary` records process counts and per-operation observation costs. These diagnostics
place no limit on agent execution. [Resource checks](testing.md#resource-and-native-checks)
cover refresh and lifecycle costs.

## The dashboard

The dashboard is the client people use: a terminal workspace with rows, native viewers and a
composer. `tui.rs` owns the shared application state and screens. `viewer.rs` renders native clients
from private PTYs through the terminal emulator. `terminal_host.rs` retains owned interactive
terminals across dashboard closure; attachable daemon sessions keep their native ownership.
See [viewer controls](dashboard.md#viewer) and [ownership limits](harness.md#native-actions).

Historical previews use cones' transcript readers and `tui-markdown` for Ratatui text. This
keeps message selection, paging and navigation in process without a second viewer or session
catalog. Harness-specific styling remains cones code; previews do not reproduce native
extensions or interactive widgets.

History, context inspection, cost accounting, attention and fork links read native records
or cones metadata. Search caches text and passage embeddings in SQLite and runs local
inference on a separate worker, outside drawing and the test suite.

## The coordinator

The coordinator is the client agents use to share a folder. The optional [coordinator skill](../assets/coordinator/skills/start-coordinator/SKILL.md)
handles overlaps, relevant findings and integration in one folder. The launcher embeds the
skill as a plugin and starts a background Claude session. The role and its command plumbing
are harness-neutral; task scope remains with the owner and workers.

`src/coordinator.rs` owns claims, the roster, delivery and inbox state. The skill supplies
judgment. [CLI commands](cli.md#coordinator) expose the same mechanisms to a dispatcher
without requiring a coordinator session. Commands make no model calls; waking an agent or
delivering a note can cause a native model turn.

### The wake loop

```mermaid
flowchart LR
    Wait["comms wait"] -->|arrival or mail| Wake["agent wakes"]
    Wake --> Tick["coordinator tick"]
    Tick --> Act["handle work and acknowledge mail"]
    Act --> Wait
```

An unscoped `wait` wakes for a new roster session or inbox mail. Departures, state changes
and tree edits are read by `tick` once awake. Its first arm establishes a roster baseline
but still returns unacknowledged mail. Each event batch is announced once.

With `--id`, the watch follows named workers and reports native input requests, failures
or departures once per condition, plus mail. These events are reasons to inspect the worker;
completion comes from its result report. `--timeout` bounds the caller's wait and never stops
a worker. Quiet output does not establish completion or failure.

Reading mail leaves it pending; `mail --ack N` marks it handled. A fresh claim skips mail
predating it; replacing a coordinator restores mail the previous holder read without
acknowledging. One live claim holder consumes a folder's inbox, and only one watcher may be
armed. Other agents may still send into it.

### Roster and messaging

The coordinator uses the same native discovery as the dashboard, narrowed to the folder's
own repository: a separate project under the folder is not on its
[roster](cli.md#comms).
Delivery requires the recipient harness's `message` operation; cones never substitutes
terminal typing. Codex delivery uses the daemon belonging to the recipient's native home.
A greeting is recorded once per session. Delivery does not establish that a worker read or
answered it. Notes identify their sender and carry only the authority the owner granted.

### Coordinator state

State lives under `STATE_DIR/coordinator/folders/<sha256 of absolute folder>` so replies
outlive the requesting session. `folder.lock` protects claim and watcher changes;
per-process temporary files make record replacement atomic. The claim identifies a native
session and folder, with a refreshed PID for liveness. Titles do not identify the role.
See the [state files](cli.md#state).

### Integration

Workers hand over checked commits. The coordinator integrates them in order, checks the
combined tree and advances the base only if it has not changed. Shared-tree changes must be
staged from a diff containing only the intended hunks. Scope, configuration and publication
remain owner decisions; the skill and repository instructions govern the workflow.

## Jobs

Jobs are the scheduling client. Saving a job installs its launchd or systemd schedule. A tick invokes `cones run`; `cones catchup`
handles eligible missed schedules at login. The supervisor admits the run under the job's
overlap policy and starts a worker in a separate process group. The worker starts the
session through the control plane's start, a Claude background session or a Codex daemon
thread, and observes its reported result. A Codex run is watched through the same session
read as `cones wait` and ended with the same `rm`.

The ledger retains the run's identity, policy, outcome and usage, with captured output
stored separately. Timeout, stop and replacement end the native session and worker group.
Resuming a conversation keeps the original ledger outcome; its live session remains
associated with the run row. See the [run lifecycle](config.md#run-lifecycle).
