# Configuration and runs

[README](../README.md) · [Dashboard controls](dashboard.md) · [Commands](cli.md) · [Harness support](harness.md)

The settings file, `~/.cones/config.yaml` unless [`--config`](cli.md#global-flags) names another, configures the dashboard and supervised jobs, the client that starts sessions on a schedule ([architecture](architecture.md#jobs)). This guide follows the file's fields, then how schedules fire and what a run records. The dashboard's [config editor](dashboard.md#config) and [job wizard](dashboard.md#jobs) edit the same file.

## File structure

```yaml
version: 4
defaults:
  timeout_min: 15
jobs:
  - name: nightly-triage
    schedule: "0 2 * * *"
    cwd: ~/src/myrepo
    prompt: "Read the TODOs and draft TRIAGE.md."
    model: sonnet
```

| Top-level field | Contents |
| --- | --- |
| `version` | Schema version, currently `4`. |
| `defaults` | Optional [policy defaults](#job-fields-and-defaults). |
| `jobs` | Job list; `[]` is valid for a dashboard with no scheduled work. |
| `columns`, `run_columns`, `job_columns`, `history_columns`, `whole_columns`, `highlight`, `worktrees`, `sort`, `original_titles`, `launched_under_parent`, `confirm_secs` | [List settings](#list-settings). |
| `folders` | [Pinned folders](dashboard.md#add-a-folder). |
| `homes` | [Extra native homes](#homes) to read, by harness. |
| `hosts` | [Remote hosts](#hosts) whose sessions are listed beside this machine's. |
| `pane` | [Viewer position and size](#pane). |
| `start` | [Initial dashboard settings](#start). |
| `activity` | [Activity chart settings](#activity). |

Unknown fields and versions above `4` are rejected. Older files migrate on read, preserving unrelated comments and layout: version 1's `sparkline` column and block become `activity`; version 2's `budget_usd`, `daily_budget_usd` and `max_turns` fields are removed; version 3's `write` field is removed. If the file cannot be rewritten, it still loads and the next save migrates it.

## Job fields and defaults

A job's policy fields override `defaults` individually. The Default column below gives the built-in value used when neither sets one. `name`, `schedule`, `cwd`, `prompt` and `enabled` belong only to jobs. Composer settings belong in `defaults`; their exact keys are listed under [composer harnesses](#composer-harnesses). Unset values follow the harness's own configuration. The initial selection is the separate [`start.harness`](#start).

Claude and Codex are the harnesses cones can supervise, so they are the only ones a job may name. A Codex job also needs `codex_full_access: true`: Codex runs unattended only with `--dangerously-bypass-approvals-and-sandbox`, which lifts its sandbox too. A job on any other harness, whether the job says so or `defaults.harness` does, is refused when the file is read, and the message names the job. The refusal is deliberate: a schedule cones cannot carry is worse than no schedule. Every other harness remains yours to start from the composer.

| Field | Default | Meaning |
| --- | --- | --- |
| `name` | required | Unique, 1-80 ASCII letters, digits, `-` or `_`. `catchup` is reserved. Used for the LaunchAgent label, the systemd unit name and Claude's session name. |
| `schedule` | required | Five-field local-time cron; see [schedules](#schedules). |
| `cwd` | required | Existing working directory. `~/` expands; relative paths resolve against the settings file's directory. |
| `prompt` | required | Nonempty task, passed as the final command-line argument after `--`. |
| `enabled` | `true` | Saving a disabled job removes its LaunchAgent or systemd units; attempts to run it record `skipped` / `disabled`. |
| `harness` | `claude` | Must be `claude`. Other [harness keys](#composer-harnesses) are valid in the composer settings and refused on a job. |
| `model` | harness's own | Overrides the per-harness default. Must be nonempty and contain no NUL. |
| `timeout_min` | `30` | Positive number of minutes, at most `10080` (one week). This is the only run limit; there is no dollar or turn cap. |
| `overlap` | `skip` | `skip`, `allow` or `replace`; see [overlap](#overlap). |
| `catch_up` | `skip` | `skip` or `once`; see [sleep-and-login behavior](#sleep-login-and-reboot). |
| `notify` | `false` | Desktop notification through `osascript` on macOS or `notify-send` on Linux when a run fails or times out. `CONES_NOTIFIER` can name a command receiving the title and message instead. |
| `archive_transcript` | `false` | Copy the native transcript into the [run's state directory](#stored-files) when it ends. |
| `env` | `[]` | Shell variable names to import. A job's nonempty list replaces the default list; an empty list inherits it, so opting out requires removing the name from `defaults.env`. See [environment](#environment). |
| `bedrock` | unset | `true` selects Amazon Bedrock; `false` selects the native endpoint; unset follows the harness configuration. Claude's definition is the only one that [names a Bedrock switch](harness-definitions.md#commands); Codex selects it with [`codex_provider`](#codex-provider), and pi and OpenCode select Bedrock as a provider through `pi_provider` and `opencode_model`. |
| `aws_profile` | unset | Sets `AWS_PROFILE` over any imported shell value. Required with `bedrock: true`. |
| `aws_region` | unset | Sets `AWS_REGION`; the chosen region must serve the model. Required with `bedrock: true`. |

`codex_full_access: true` is rejected on a Claude job and required on a Codex job, where it passes `--dangerously-bypass-approvals-and-sandbox`. A Codex job without it is refused when the file is read. The composer does not read it.

### Composer harnesses

These are `defaults` fields. Harness keys also set `start.harness`; their order here is the composer's cycle order, followed by `terminal`.

| Harness key | Enabled switch | In picker | Model default |
| --- | --- | --- | --- |
| `claude` | `claude_enabled` | `claude_in_picker` | `model` |
| `codex` | `codex_enabled` | `codex_in_picker` | `codex_model` |
| `pi` | `pi_enabled` | `pi_in_picker` | `pi_model` |
| `opencode` | `opencode_enabled` | `opencode_in_picker` | `opencode_model` |
| `gemini` | `gemini_enabled` | `gemini_in_picker` | `gemini_model` |
| `cursor-agent` | `cursor_enabled` | `cursor_in_picker` | `cursor_model` |
| `copilot` | `copilot_enabled` | `copilot_in_picker` | `copilot_model` |
| `amp` | `amp_enabled` | `amp_in_picker` | No override; native configuration |
| `droid` | `droid_enabled` | `droid_in_picker` | No override; native configuration |
| `kimi` | `kimi_enabled` | `kimi_in_picker` | `kimi_model` |
| `grok` | `grok_enabled` | `grok_in_picker` | `grok_model` |

`gemini` through `kimi` are [experimental terminal launchers](harness.md#additional-terminal-harnesses). They have no native history, activity or usage reports and cannot run supervised jobs. [`grok`](harness.md#grok) has native history and reports but, like pi and OpenCode, cannot run supervised jobs. Their CLIs must be installed and authenticated separately; [executable lookup](cli.md#native-cli-lookup) explains where cones finds them.

An unset enabled switch means offered. `false` removes the harness from the composer, startup selection and discovery. An unset `_in_picker` key means offered too; `false` takes the harness out of the composer cycle and startup selection alone, so its sessions stay listed, discovery keeps reading its native home and a job that names it still runs it. The enabled switch wins: a harness that is off is out of the picker whatever its picker key says, and with every launcher hidden the composer comes up on the terminal. An already open viewer keeps running. These switches do not change a job's enabled state or grant it execution support. Config's harnesses group exposes the same switches, the Bedrock and AWS settings, and a connectivity check for each installed CLI's required launch flags. The model, effort and provider keys are not there: the dashboard's [`ctrl+o` picker](dashboard.md#launch-settings) sets them beside the composer, for the harness it names. A picker choice is written to `defaults` as it is made, so a job's next run uses it.

Sessions the composer starts skip permission prompts by default, using each harness's own flag. `skip_permissions: false` starts every harness with its configured permissions; a harness's own key, when set, overrides it for that harness. Jobs always run without prompts. A Codex thread resumed from history keeps the settings it was started with, because a remote Codex client refuses the flag; a Codex fork gets the setting through the daemon.

| Harness | Key | Native flag |
| --- | --- | --- |
| `claude` | `claude_skip_permissions` | `--dangerously-skip-permissions` |
| `codex` | `codex_skip_permissions` | `--dangerously-bypass-approvals-and-sandbox` |
| `opencode` | `opencode_skip_permissions` | `--auto` |
| `gemini` | `gemini_skip_permissions` | `--yolo` |
| `cursor-agent` | `cursor_skip_permissions` | `--force` |
| `copilot` | `copilot_skip_permissions` | `--allow-all` |
| `droid` | `droid_skip_permissions` | `--auto high` |
| `kimi` | `kimi_skip_permissions` | `--auto` |
| `grok` | `grok_skip_permissions` | `--always-approve` |

pi has no permission prompts and amp has no flag for skipping them, so neither harness has a key.

Pi also accepts `pi_provider`, and Codex accepts `codex_provider` and `codex_full_access`. OpenCode's `opencode_model` uses `provider/model`, as listed by `opencode models`. Reasoning effort has two keys: `effort` for Claude and `pi_thinking` for pi. Other harnesses have no effort override in cones.

### Codex provider

`codex_provider` names the Codex `model_provider` that serves new sessions and Codex jobs, such as `openai` for the ChatGPT login or `amazon-bedrock`. Unset, Codex's own configuration decides, as before. `cones launch --provider` and the `ctrl+o` picker set it for one launch or as the default.

A Codex app-server daemon keeps the provider it started with, and a thread on another provider cannot reach that provider's credentials through it. So a provider other than the one the Codex home's `config.toml` names runs in a home of its own beside it, `~/.codex-<provider>`, with its own daemon. The first launch makes it from the default home's `config.toml` with `model_provider` set and `model`, `model_context_window` and `model_auto_compact_token_limit` removed, since those name the other provider's models, and links `auth.json` and its locks, `AGENTS.md`, `skills`, `rules` and `packages` to the default home. After that it is yours to edit; cones never rewrites an existing one. The live daemon in the default home is never restarted. Set `codex_model` to a model the provider serves, or let the provider's default apply.

Sessions there are listed, read, resumed and forked like any [sibling home](harness.md#discovery)'s, and a resumed or forked thread goes back to the daemon of the home its rollout is in, so it keeps its provider. `CODEX_HOME` pins one home, so with it set a provider other than that home's is refused.

Two of these keys are also run policy, since a job has no field of its own for either: `defaults.model` supplies a Claude job's omitted `model`, and `defaults.effort` is the reasoning effort of every Claude run. Changing what the composer starts with therefore changes what tonight's job does.

Bedrock profile and region must be explicit in the file, on the job or in `defaults`; shell values do not satisfy validation. Claude model aliases resolve through the selected provider, while a full model id must belong to that provider. `opus[1m]` and `sonnet[1m]` explicitly request the million-token window; the bare aliases do not.

## List settings

Each category has an independent column picker. Visible columns can be reordered; `[]` hides every optional column. The title or job name and row icons always remain. `harness` controls the name beside its permanent icon and is hidden by default. An explicit list preserves your choices when built-in defaults change.

| Field | Default |
| --- | --- |
| `columns` | `[state, context, activity, model, age, last_active, folder, tasks, children, last_reply]` |
| `run_columns` | `[status, started, duration, model, cost, folder, reason]` |
| `job_columns` | `[status, schedule, next_run, model, last_run, folder]` |
| `history_columns` | `[last_active, folder, model, context, last_reply]` |
| `whole_columns` | `true`: omit a column crossing the list's right edge; `false` draws its visible portion. Icons, state/status and the title/job are retained either way. |
| `highlight` | `magenta`: colour of a session title highlighted with `ctrl+p`. One of `magenta`, `cyan`, `blue`, `green`, `yellow`, `red`, `orange`, `pink`, `purple`, `teal`, `white`, or a hex colour as `#rrggbb`, such as `#ff8800`, on a terminal that renders true colour. The config screen draws each choice in the colour it names. |
| `worktrees` | `nested`: a linked worktree's sessions sit in its repository's folder, under a `⑂ NAME` heading of their own. `inline` lists them among the repository's own sessions, each naming its worktree dim after its title, `· in ⑂ NAME`. `folder` lists every worktree as a folder of its own, with its own heading and tags. Earlier values keep their last meaning: `repo` reads as `nested` and `flat` as `inline`. |
| `sort` | `started`: each group lists its sessions oldest first. `last_active` puts the session whose harness last reported activity first and those with no report last. `manual` keeps the order set by hand with `ctrl+b` or a mouse drag; a group reordered by hand keeps its order under any setting. Forks and launches stay beneath their parents. See [places](dashboard.md#places). |
| `original_titles` | `true`: a Claude row shows the title Claude generated from the first message. Claude later names a background job a second time, a short lowercase label it writes over that title; `false` shows the label, as `claude agents` does. A name given with `/rename` or a cones rename shows either way. Live rows take a change on their next update; history and runs after cones restarts. |
| `launched_under_parent` | `true`: a session started with [`cones launch --parent`](cli.md#starting-a-session) is listed beneath that parent, marked `↳ ⚙`, in the agent's group. One working in another folder names the folder's last part, dimmed, after its title, `· in reports`. `false` lists every launch in its own folder. Takes effect on the next list update. |
| `confirm_secs` | `2`: seconds an armed removal waits for confirmation; `0` waits until another key. Valid range: `0` to `600`. |
| `folders` | `[]`: pinned folders, each absolute or under `~`, which `+ add folder` in the session list offers whenever they are not open. A pin is never a row by itself. The config screen holds them one folder per row behind the folders setting, where `enter` edits the selected folder or adds one and `ctrl+x` removes it. A path carrying a comma, a quote or a bracket is refused. |

The agent `folder` column appears when grouped by state. Normal folder groups identify it in their headings. Agent defaults hide `last_reply` while the preview pane is open; explicitly selecting it in `columns` keeps it visible. Grouping never changes last reply into a folder. History always uses its own selection, independently of grouping and pane visibility.

| Column | Categories | Value |
| --- | --- | --- |
| `harness` | All | Harness name after the permanent icon. |
| `state` | Agents | Working, input, idle, done, failed or stopped. |
| `status` | Jobs, runs | Last run outcome for a job. Runs show supervision status while in flight, then the state of a live agent in their row, or the recorded outcome when no agent remains. Disabled jobs show `off`. |
| `folder` | All | Reported working directory. |
| `branch` | Agents | Current Git branch of the displayed folder, or `@<commit>` for a detached checkout. Read once per distinct folder during background refresh, only when selected. |
| `model` | All | Reported model; jobs show their configured model. Codex reports its model with the first turn; before that, and for a run that keeps no rollout, the column shows the `-m` or `--model` the client was started with. |
| `effort` | Agents | Reasoning effort as the harness reports it. Claude reports it through the [saved statusLine payload](harness.md#claude-code), Codex on each turn. A harness that reports none shows `-`. |
| `bypass` | Agents | `bypass`, in yellow, for a session that runs without permission prompts; `-` otherwise or when unknown. Claude reports the mode on each prompt (`permissionMode: bypassPermissions`), Codex on each turn (`approval_policy: never`); a mode changed since is shown after the next one. pi has no prompts. Before a first report, and for the other harnesses, the column shows it when the live command line carries the [skip flag](#composer-harnesses) before any `--`; a mode set in their own config or inside the session is not seen. amp has no flag. |
| `cpu` | Agents | Percent of one core the session is using, as the kernel reports it: its own process plus every command it spawns, such as a shell running a search. |
| `memory` | Agents | Resident memory of the session's process plus every command it spawns. |
| `children` | Agents | How many processes are running under the session's own: shells and the commands in them, and tool servers such as MCP servers, which stay up for the whole session. One background shell running a build counts every process of that build. |
| `tasks` | Agents | Background tasks the harness reports running, by kind in its own words, such as `1 shell` or `2 shells 1 monitor`; `0` when it reports none. Claude reports them in a background session's [job record](harness.md#claude-code); its own footer counts the same tasks. Interactive Claude sessions and the other harnesses report none, so they show `-`. |
| `plan` | Agents | Who serves and bills the session: `bedrock` or `vertex` for a cloud, a subscription plan such as `pro`, `max`, `ultra`, `team`, `enterprise`, `plus` or `supergrok`, `api`, or the provider the harness names. Each harness's [source](harness.md#reports). |
| `context` | Agents, runs, history | Latest reported prompt as a bar and percent of the reported window: grey below 50%, amber from 50%, red from 80%. The prompt count alone if no window was reported; an unfolded row spells out both counts. |
| `tokens` | Agents, runs, history | Input/output totals. Runs use reported live counters first, then their ledger record and saved output. |
| `cost` | Agents, runs, history | Native dollars, or `~$…` for a catalog estimate from reported provider, model and usage. A subtotal with gaps shows only what it priced; unavailable totals show `-`. A run with a live agent shows that agent's cost. Otherwise its recorded cost takes precedence over saved-output accounting. See [cost sources](harness.md#cost-estimates). |
| `activity` | Agents | Counts over time under the [activity settings](#activity). |
| `age` | Agents, history | Time since session start. |
| `last_active` | Agents, history | Time since the latest recorded activity. |
| `last_reply` | Agents, runs, history | Latest recorded reply or agent status text. |
| `started`, `ended` | Runs | Start and end time in the local timezone, including the date. |
| `duration` | Runs | Awake seconds since firing while supervision is running; then the live agent's age for a resumed run, otherwise the recorded duration. |
| `reason` | Runs | Failure, timeout or skip reason. |
| `trigger` | Runs | `manual` or `schedule`. |
| `schedule` | Jobs | Configured local cron rule, separate from status. |
| `next_run` | Jobs | Next time matching the enabled job's configured calendar intervals. This is the configured schedule, not confirmation that its LaunchAgent or timer is loaded. Disabled jobs show `-`. |
| `last_run` | Jobs | Time since the latest run started. |

Missing values show `-`. `cpu`, `memory` and `children` cover the agent's process tree, stopping at any other listed session below it. Summed resident memory counts pages the processes share once per process. A session with no process of its own shows `-`. A Codex thread runs inside the daemon that holds it, and the kernel charges the daemon, not a thread: the daemon's process tree shows on a thread's row only when it is the daemon's only thread or its only working one, otherwise every thread of that daemon shows `-`, as does a thread the daemon has released. Where Codex reports the processor share and resident size of every command a thread is running, the row shows those instead; Codex 0.165 sends them empty. History offers no live state, activity chart or process columns. Unknown column names are rejected; duplicate names are ignored. Older `last`, `dir`, `took` and `commands` names remain accepted as aliases for `last_reply`, `folder`, `duration` and `children`; saves write the explicit names.

Claude run details come from saved output, falling back to an archived transcript. Context windows and live costs come from the saved status line when available. Current job settings do not supply historical model or context values. Ledger timestamps remain UTC; displayed times use the machine's local timezone, including daylight saving changes. [Harness reports](harness.md#reports) describe the native sources.

## Homes

```yaml
homes:
  claude: [/srv/agents/task-1/claude]
  codex: [~/dispatch/codex-home]
```

`homes` maps a harness name to directories cones reads beside that harness's own home. Each
is the directory the harness's home variable would name, such as `CLAUDE_CONFIG_DIR` or
`CODEX_HOME`, absolute or under `~`; a path through a symlink names the same home. Sessions there are listed, read and controlled like any
other; a directory that does not exist yet is skipped until it does. The dashboard's config
editor does not show this setting; `cones config set homes.codex '[~/dispatch/codex-home]'`
writes it. A name may end in `*`, as in `/tmp/runs/codex-home.*`, for run directories that
differ by a suffix. A live client whose home variable matches is listed under any `HOME`,
by the [rules of detection](harness.md#discovery), and what finished runs left in matching
directories is read as history. Every matching directory on disk is one more history source,
with no cap or expiry, so a dispatcher that keeps its run directories should remove old ones
or name a narrower pattern. pi and the harnesses with no home variable refuse a pattern.
cones already reads the home of a live client started under your own `HOME`, and of a live
Codex run under any `HOME`, so the list is for [sessions detection cannot see](harness.md#discovery).

## Hosts

```yaml
hosts:
  - name: home
    ssh: home
```

`hosts` lists other machines that run cones. `name` marks their rows and leads their ids, as in
`home:4f0c2b1e-…`: up to 40 ASCII letters, digits, `-`, `_` or `.`, each name once. `ssh` is the
destination `ssh` is given, such as an alias from `~/.ssh/config`. Without `hosts`, cones never
runs ssh. `cones config set hosts '[{name: home, ssh: home}]'` writes it; the dashboard's config
editor does not show it.

[`cones ls`](cli.md#remote-hosts) and the [dashboard](dashboard.md#remote-hosts) then list each
host's sessions, start new ones there, open them and act on them. Jobs stay with the machine
that runs them. To see their agents under `~/agents/NAME/`, run `cones folder install` on both
Macs and choose a name free in `~/agents`. See [remote agents](folder.md#remote-hosts).

cones asks the host's own `cones` over ssh, so every host needs cones: 0.4.39 or later to be
listed, and the same version as this machine to be sure of the rest. A host older than this
section opens only Claude Code's background sessions. cones is looked for on the PATH of a
non-interactive ssh shell, then in `~/.local/bin`, `~/.cargo/bin`, `/opt/homebrew/bin` and
`/usr/local/bin`. Nothing is installed or left running there, and the host's own settings decide
which harnesses, models and permissions a session starts with. A host's own `hosts` are not
followed.

ssh never asks: a host that wants a password, a key passphrase or a host key confirmed is
reported unreachable, and after a refused login the dashboard waits ten minutes or for `ctrl+r`.
Run `ssh NAME` once by hand to accept its key, and keep a key with a passphrase in the ssh agent.
Neither the agent nor any port or display is forwarded. Connecting is given 5 seconds, and a list
15 seconds in all. Reads share one connection, which closes after a minute unused; its socket is
in `STATE_DIR/ssh`. A state directory with a long path, or a space in it, connects anew each
time. An open session has a connection of its own.

## Pane

| Field | Default | Meaning |
| --- | --- | --- |
| `pane.at` | `right` | `right` puts the list left of the viewer; `bottom` puts it above the viewer. Both have a divider. |
| `pane.ratio` | `50` | Viewer percentage of the frame, from `30` to `70`. The list takes the rest, less the divider. There is no minimum terminal size for a split. Dragging the divider in the dashboard writes this field. |

## Start

| Field | Default | Meaning |
| --- | --- | --- |
| `start.harness` | `claude` | Initially selected composer harness, using a key from [composer harnesses](#composer-harnesses). |
| `start.pane` | `true` | Open the viewer pane at dashboard startup. |
| `start.notify` | `false` | Desktop notifications for newly reported input requests and completions outside the focused session. Independent of a job's `notify`. |
| `start.index` | `false` | Fill the [meaning index](dashboard.md#history) in the background from dashboard startup. |
| `start.update_check` | `true` | Once a day, read the Homebrew tap's formula from GitHub. A newer release is installed with `brew update` and `brew upgrade cones` for a Homebrew install and announced in the footer and Help. Off, cones never contacts GitHub or runs Homebrew for it. |
| `start.min_prompt` | `4` | Fewest characters, ignoring surrounding spaces, a [composer](dashboard.md#composer) instruction needs to start an agent; Enter on a shorter one keeps the draft and starts nothing. `claude agents` uses 4. `0` accepts any text. Terminal commands are not affected. |

Harness and pane values apply at startup. Runtime harness and pane keys change the current dashboard; the config editor saves their initial settings for future dashboards. A divider drag changes the current dashboard and saves `pane.ratio` on release. Notification changes take effect on the next configuration refresh.

## Activity

| Field | Default | Meaning |
| --- | --- | --- |
| `activity.bars` | `16` | Number of buckets, from `1` to `64`, oldest left and newest right. |
| `activity.bucket` | `1m` | Positive duration in `s`, `m` or `h`, at most `24h`. The chart covers bars × bucket. |
| `activity.metric` | `lines` | `lines`, `messages`, `tools` or `tokens` (output tokens). [Harness mappings](harness.md#activity) define the events counted. |
| `activity.bound` | `fleet` | `fleet` scales to the busiest loaded bucket; `row` to each row's busiest bucket; `log` uses logarithmic fleet scaling. A positive number fixes the count for a full bar and is set in the file. |

Buckets align to the clock. Bars move left once per bucket; only the newest grows between boundaries, and future timestamps count there. Empty buckets use the lowest bar, and rows with no activity in the window are dim. The chart counts reports independently of session state, so low bars beside `working` mean little has been written recently.

## Schedules

Cron fields are minute, hour, day, month and weekday; `0` and `7` both mean Sunday. Lists, ranges and steps work, up to 4096 compiled calendar intervals. A schedule restricting both day and weekday while one uses a wildcard step is rejected: launchd ORs those fields where cron ANDs them, and the systemd units keep launchd's reading.

Saving or deleting a job in the dashboard installs schedules for the file. Each enabled job gets a per-user LaunchAgent loaded with `launchctl bootstrap` in `gui/<uid>`. Only changed plists are rewritten and re-bootstrapped; agents present on disk but unloaded are bootstrapped, and disabled or removed jobs are booted out. Existing run records and transcripts remain.

| plist key | Job agent | Catch-up agent, when needed |
| --- | --- | --- |
| `Label` | `local.cones.<name>` | `local.cones.catchup` |
| plist path | `~/Library/LaunchAgents/local.cones.<name>.plist` | `~/Library/LaunchAgents/local.cones.catchup.plist` |
| `StartCalendarInterval` | One entry per compiled cron tick | absent |
| `RunAtLoad` | `false` | `true` |
| `ProcessType` | `Background` | `Background` |
| `WorkingDirectory` | Job's `cwd` | State directory |
| `ProgramArguments` | Installed binary with `--config <file> --state-dir <dir> run <name> --trigger schedule` | Installed binary with `--config <file> --state-dir <dir> catchup` |
| `StandardOutPath`, `StandardErrorPath` | `~/.cones/logs/<name>.out.log`, `.err.log` | `~/.cones/logs/catchup.out.log`, `.err.log` |
| `EnvironmentVariables` | [Environment captured at install](#environment) | None; each catch-up starts the job's own agent |

On Linux each enabled job gets a systemd user service and timer instead, written to `~/.config/systemd/user` (or `$XDG_CONFIG_HOME/systemd/user`) and enabled with `systemctl --user`. Only changed units are rewritten; their timers restart so the next tick is recomputed, and stale units are disabled and removed. A run in flight is never stopped by an install.

| Unit | Job | Catch-up, when needed |
| --- | --- | --- |
| Files | `cones-<name>.service`, `cones-<name>.timer` | `cones-catchup.service`, enabled for `default.target` |
| Schedule | One `OnCalendar=` per compiled tick, a Day-or-Weekday tick split in two; `AccuracySec=1s`; not `Persistent` | none; it runs when the user manager starts |
| Service | `Type=oneshot`, `TimeoutStartSec=infinity`, the same arguments, working directory, logs and [environment](#environment) as the LaunchAgent | catch-up arguments, state directory, logs |

User timers run only while the user's systemd manager does: from login to logout, or always after `loginctl enable-linger`.

### Sleep, login and reboot

launchd coalesces ticks missed during sleep into one launch on wake, and a systemd timer fires once on resume; neither wakes the machine. Ticks missed while powered off or logged out are lost. Job agents do not run merely because they were installed or the user logged in. These are launchd's and systemd's documented semantics; physical sleep, reboot and login have not been verified by this project's checks.

An enabled job with `catch_up: once` adds the shared login agent in the table above. For each such job, `cones catchup` walks its cron forward from the latest ledger record with trigger `schedule`, including a skipped run, looking back at most 31 days. No prior scheduled record means no catch-up, so first install cannot fire a job.

A missed tick requests `launchctl kickstart` of the job's agent, or `systemctl --user start` of its service, retaining that agent's environment and schedule trigger. However many ticks passed, it requests only one run per job, subject to overlap admission. The catch-up decision itself appears only in `catchup.out.log`. Saving the file removes the login agent when no enabled job requests it.

The walk also starts no earlier than the job's own LaunchAgent, or on Linux its timer, was written. A disabled job has no agent, so re-enabling one that last ran a fortnight ago catches up nothing: that window was paused, not missed. Editing a schedule rewrites the plist for the same reason, and ticks only the previous cron would have fired are dropped with it. A job left enabled and unchanged keeps its plist untouched, so its window is still the last tick launchd delivered.

### Overlap

Overlap is per job. Two jobs sharing a directory may both run; shared-file coordination belongs to the [coordinator skill](cli.md#coordinator).

| `overlap` | Behavior while a previous run is alive |
| --- | --- |
| `skip` | Record the new tick as `skipped` / `overlap`. |
| `allow` | Start another run. |
| `replace` | Send the previous supervisor SIGUSR1. It ends as `timeout` / `replaced`; start the new run only after shutdown is confirmed within 10 seconds, otherwise record `skipped` / `replace_unconfirmed`. |

## Run lifecycle

A run is one supervised background session. `cones run` takes an admission lock for its job, reaps orphaned runs and applies skip rules. Replacement can wait for that job's old run without blocking admission for other jobs. It then starts a worker in its own process group. Once the worker reports the native session id, the supervisor appends `started` with that id and releases the admission lock. Policy compilation errors are recorded as failed runs; dashboard saves compile every job and report the first error with its name.

The worker starts the session with `--bg` and resolves the returned short id to the full session id on the harness's roster. It allows twenty seconds after launch returns for that id to identify exactly one session; missing, ambiguous or unlisted ids fail the run. The harness's daemon owns the agent, so the worker reads the state the harness reports for that session every three seconds and reports the first terminal one as the run's result.

While a run works, its session is a live agent like any other: the dashboard peeks it in a native viewer and enter joins the conversation to steer it. The run ends the session when it ends, so a scheduled job leaves no agent behind; the conversation stays resumable from the run row.

A Codex run's worker starts a remote client on the app-server daemon, as [`cones launch`](cli.md#starting-a-session) does, names the thread the daemon made, and lets the client go. It reads the thread's reported state every three seconds; an idle thread ends the run `ok`. The daemon runs the agent in its own environment, so the run's [environment](#environment) reaches only the client that submits the first turn.

On timeout, stop or replacement the worker removes the session with `claude rm`, or for Codex with [`cones rm`](cli.md#removing-a-row): stopped through the daemon, then forgotten, and the whole worker process group receives SIGTERM, then SIGKILL after two seconds. A run reaped as an orphan removes its session too, because killing a supervisor never stops the agent the daemon holds.

### What the harness is told

The compiled arguments, resolved policy and its hash are recorded at start. The launch PATH must contain a compatible `claude` binary.

A job is a scheduled launch of the agent the owner runs by hand. It reads their settings,
loads their MCP servers, answers no prompts and keeps every tool. cones adds no allowlist,
no sandbox and no second permission engine; `timeout_min` is the only limit it puts on a run.
A job can do anything the owner can do in that directory, so give a job a directory whose
blast radius you accept.

| Guarantee | Claude arguments |
| --- | --- |
| Background session, peekable while it runs | `--bg` |
| Unattended, no prompt to answer | `--dangerously-skip-permissions` |
| Job name | `--name <job>` |
| Model override | `--model <m>` when set |
| Effort override | `--effort <level>` when set |
| Task | `-- <prompt>` |

| Guarantee | Codex arguments |
| --- | --- |
| Daemon thread, peekable while it runs | `--remote <daemon> -C <cwd>`, resolved when the run starts |
| Unattended, no prompt to answer | `--dangerously-bypass-approvals-and-sandbox`, from `codex_full_access: true` |
| Model override | `-m <m>` when set |
| Task | `-- <prompt>` |

Codex has no job name flag; the thread is titled by its prompt. The harness assigns the session id. cones records that returned identity in the ledger; it passes no `--session-id` flag.

### Environment

Each run starts with a cleared environment. Installed schedules capture values in the plist, so exporting a variable later does not update them. Changing environment defaults in `config` requires a subsequent job save to reinstall schedules. [The internal install command](cli.md#internal-commands) can print the compiled plist.

| Source | Variables passed |
| --- | --- |
| Installing or running shell | `HOME`, `USER`, `TMPDIR`, and names in `env` |
| Fixed values | `LANG=en_US.UTF-8`, `CLAUDE_CODE_DISABLE_ALTERNATE_SCREEN=1` |
| Launch PATH | `~/.local/bin`, `~/.cargo/bin`, `~/.opencode/bin`, `/opt/homebrew/bin`, `/usr/local/bin`, `/usr/bin`, `/bin`, `/usr/sbin`, `/sbin`; also used to resolve `claude` |
| `aws_profile` or `aws_region` | All shell `AWS_` variables for credentials, then the configured `AWS_PROFILE` and `AWS_REGION` over them; every harness resolves AWS the same way, so the pair is not Claude's alone |
| `bedrock: true` or `false` | The switch the harness definition names, `CLAUDE_CODE_USE_BEDROCK=1` or `=0` for Claude, over any folder shell value; Claude user settings `env` can still override it |

`env` entries must be shell identifiers and cannot override execution policy: `HOME`, `PATH`, `SHELL`, `BASH_ENV`, `ENV`, `NODE_OPTIONS`, `CLAUDE_CONFIG_DIR`, and prefixes `DYLD_`, `LD_` and `CLAUDE_CODE_` are rejected. Use the Bedrock fields for provider selection. An SSO profile still needs an authenticated session, such as one opened by `aws sso login --profile <name>`.

### Results

| Status | Reason | When | Exit |
| --- | --- | --- | --- |
| `started` | | Running; a saved status line may supply live cost. | |
| `ok` | | The harness reported the session done. | 0 |
| `input` | | The session ended its turn asking for input. The session stays up to answer, and `notify` fires. | 0 |
| `skipped` | `disabled`, `overlap`, `replace_unconfirmed` | Admission refused the run for the reason above. | 0 |
| `timeout` | `timeout` | The clock ran out. | 124 |
| `timeout` | `replaced` | A later run replaced this one. | 124 |
| `stopped` | `interrupted` | Dashboard stop, or SIGTERM/SIGINT to the supervisor. A dashboard stop also hides the run's row. | 1 |
| `stopped` | `session_stopped` | The harness reported the session stopped or gone, ended by something other than this run, such as `cones rm` on the session. | 1 |
| `failed` | `session_failed` | The harness reported the session as failed. | 1 |
| `failed` | `session_mismatch` | An event's session id differs from the native id recorded at launch. | 1 |
| `failed` | `missing_result` | The supervisor ended without an account of the session. | 1 |
| `failed` | `validation: ...`, `spawn: ...`, `runner: ...` | Compilation, worker launch or supervision failed. | 1 |
| `failed` | `exit`, or native result subtype | Nonzero exit without another explanation, or a result other than `success`, recorded verbatim. | 1 |
| `failed` | `orphan` | The supervisor died. When its worker and session died too, as in a reboot, the dashboard or `cones ls` records it; a worker or session still running is stopped only by the next run of the job. | |
| `crashed` | | Derived on read: no terminal record more than five seconds beyond the run's timeout. | |

A background launch prints no usage totals. Run tokens come from the conversation's reported usage; a saved status line supplies the context window and takes precedence for cost. Without a native dollar total, a displayed estimate requires reported provider, model and usage plus matching cached prices. Missing inputs leave cost unavailable.

A run's clock starts when it fires and counts only time the machine is awake: the timeout, the recorded `duration_s` and the dashboard's duration while the run is supervised all use it. A closed lid pauses it, though launchd can fire a job during a brief dark wake and the agent works in the wakes that follow.

The start record contains `trigger` (`manual` or `schedule`), `fired_awake_s` (the awake clock at firing), `session_id`, `cwd`, `pid`, `pgid`, `timeout_s`, `policy` and its SHA-256 `policy_hash`. The policy excludes the session id; job name and prompt are normalized out of the hash, so compiler flag changes can be compared across runs. The terminal record contains `duration_s`, `exit`, `tokens_in`, `tokens_out`, `cost_usd`, `reason` and, when archived, `transcript`. Cost is the harness's reported value, with no price calculation by cones.

### Stored files

State defaults to `~/.cones`; [`--state-dir`](cli.md) relocates it. Directories are created `0700` and files `0600`.

| Path under the state directory | Contents |
| --- | --- |
| `runs.jsonl` | One start and one terminal record per admitted run. Appends hold an exclusive lock; the next append repairs a partial trailing line left by a killed writer. |
| `prices.json` | Validated models.dev price snapshot with fetch time and SHA-256, refreshed in the background by the dashboard. Contains no session data. |
| `formula.rb` | The Homebrew tap's formula, downloaded by the dashboard at most once a day. A newer release in it is installed for a Homebrew install and shown in the footer and Help. [`start.update_check`](#start) turns it off. |
| `relations.json`, `relations.lock` | Which agent came from which: confirmed forks and the last 500 sessions `cones launch --parent` started or `cones adopt` placed. Each end is named by harness, native home and the harness's own id, with its pid while the harness has not named it, and the lock serializes writers. A `forks.json` from an earlier cones is read until the first write. See [fork controls](dashboard.md#fork-a-conversation) and [starting a session](cli.md#starting-a-session). |
| `tags.json` | Each session's one [place](dashboard.md#places), `pinned` included, by session id, stored as a list of one, and each group's order set by hand. A session with no entry takes the place of the conversation it continues, else sits in its folder. A session an earlier cones stored in several places keeps one on the first read, a tag or `pinned` over its folder and, of several tags, the last stored, and the file is written back. A file with one tag per session from an earlier cones converts on its first read, and a `pins.json` becomes `pinned` the first time this file is missing and is left in place. |
| `open-folders.json` | Folders the session list keeps open after their last session leaves, including those opened with `+ add folder`. See [Add a folder](dashboard.md#add-a-folder). |
| `ssh/` | Sockets of the connections shared with [remote hosts](#hosts). |
| `launch-folders.json`, `launch-folders.lock` | Folders `cones launch` started sessions in, which the session list does not keep open. Starting a session in one from the dashboard takes it out. The lock serializes writers. |
| `skill/cones/SKILL.md` | The [cones skill](cli.md#bundled-skills) as last installed, so an untouched copy can follow upgrades. |
| `hidden` | Hidden run ids, one per line. Remove a line to restore the row without changing the ledger. |
| `output/<run_id>/events.jsonl` | Streamed events, capped at 64 MiB total and 1 MiB per line. |
| `output/<run_id>/stderr.log` | Captured stderr, capped at 1 MiB. |
| `transcripts/<run_id>/<session_id>.jsonl` | Archived transcript, when requested. |
| `logs/<job>.out.log`, `logs/<job>.err.log` | The scheduled run's stdout and stderr. |
| `locks/admission/`, `locks/runs/` | Admission lock and one lease held for each live run. |
