use anyhow::{Context, Result, bail, ensure};
use chrono::Local;
use clap::{Parser, Subcommand, ValueEnum};
use cones::{
    config, harness, launchd,
    ledger::{Ledger, Status},
    output, runner,
};
use std::{
    fs,
    io::{IsTerminal, Read, Write},
    os::unix::{fs::OpenOptionsExt, process::CommandExt},
    path::PathBuf,
    process::Command,
};

#[derive(Parser)]
#[command(
    version,
    about = "A terminal workspace for coding agents",
    after_help = "Agents changing settings: run `cones config` for the file and its reference."
)]
struct Cli {
    /// The settings file [default: ~/.cones/config.yaml, or ~/.cones/jobs.yaml where only that exists]
    #[arg(long, global = true, alias = "jobs", value_name = "FILE")]
    config: Option<PathBuf>,
    #[arg(long, global = true)]
    state_dir: Option<PathBuf>,
    /// Log dashboard transitions, errors and timing summaries to STATE_DIR/tui-debug.log.
    #[arg(long, global = true)]
    debug: bool,
    /// Include input text and every timing sample in dashboard diagnostics.
    #[arg(long, global = true)]
    trace: bool,
    /// The dashboard, with no subcommand at all.
    #[command(subcommand)]
    command: Option<Action>,
}
/// A change to the places a session is listed in.
#[derive(Subcommand)]
enum PlaceChange {
    /// Move the session to PLACE, out of wherever it was: `folder`, `# NAME`,
    /// `folder › # NAME` or `pinned`.
    #[command(alias = "add")]
    Set { place: String },
    /// Return the session to its folder. A PLACE given must be the one it is in.
    Remove { place: Option<String> },
}

#[derive(Subcommand)]
enum ConfigTask {
    /// Set one setting by its dotted path, such as `columns`, `highlight` or `defaults.model`.
    /// The value is YAML, so a list is `'[state, bypass, model]'`. A value the file would refuse
    /// is refused and the file is left as it was.
    Set { key: String, value: String },
    /// Remove one setting, restoring its built-in.
    Unset { key: String },
}

/// Talking to the agents working in one folder, and noticing when one of them stops. The same
/// commands answer to `cones comms` and to the older `cones coordinator` spelling, against the
/// same folder state, because a session started before an upgrade still has the old skill loaded.
#[derive(Subcommand)]
enum CommsTask {
    /// Block until something worth a model call happens; nothing else wakes it.
    Wait {
        /// Watch only these workers, repeated once per full id. Then arrivals
        /// are somebody else's business and the wake reasons are a native input request, a
        /// native failure and a worker leaving the roster, each reported once. None of them is
        /// a finished task.
        #[arg(long = "id")]
        ids: Vec<String>,
        /// Give up after this many seconds, fractions allowed, and exit 2, rather than waiting
        /// indefinitely. This is your own recovery boundary; it does not limit or stop any worker.
        #[arg(long, value_parser = seconds)]
        timeout: Option<std::time::Duration>,
    },
    /// Replies nobody has acted on, or --ack N once you have acted on them.
    Mail {
        #[arg(long)]
        ack: Option<usize>,
    },
    /// One note to a live worker, through its own harness's delivery command.
    Send {
        /// The full session id as the roster prints it.
        id: String,
        text: String,
        /// The once-per-session introduction. Repeating it is a no-op, not a second message.
        #[arg(long)]
        greet: bool,
    },
}

#[derive(Subcommand)]
enum CoordinatorTask {
    /// Start the folder's coordinator: one background Claude session on the embedded skill.
    /// A folder another live coordinator holds is refused, not joined.
    Start,
    /// Record this session as the folder's coordinator, or hand the folder back with --release.
    Claim {
        #[arg(long)]
        release: bool,
    },
    /// Head, tree, roster and pending mail in one read: everything to check before acting.
    Tick,
    /// `send`, `mail` and `wait`, which `cones comms` also spells.
    #[command(flatten)]
    Comms(CommsTask),
}

#[derive(Clone, Copy, ValueEnum)]
enum Trigger {
    Manual,
    Schedule,
}
#[derive(Subcommand)]
enum Action {
    #[command(name = "__terminal-host", hide = true)]
    TerminalHost,
    /// Run a job now, or `--prompt` for a one-off task in the current directory.
    Run {
        /// Job name; with --prompt, the job whose policy the task borrows (default: the first).
        job: Option<String>,
        /// Run this prompt once as an ad-hoc job instead of a job from the file.
        #[arg(long)]
        prompt: Option<String>,
        #[arg(long, value_enum, default_value = "manual")]
        trigger: Trigger,
    },
    /// Start a harness session in a folder, the way the dashboard's composer does. It runs
    /// detached and needs no terminal; its id is printed once the harness reports it.
    Launch {
        /// The first instruction. Omitted, the session opens waiting for input.
        prompt: Option<String>,
        /// Folder to start in. Required: an agent started in the ambient directory edits
        /// whatever happens to be there.
        #[arg(long)]
        dir: PathBuf,
        /// Start it on this configured remote host, where `--dir` is resolved: `~` and a
        /// relative path are the remote's home. Unset options follow the remote's settings.
        #[arg(long, value_name = "NAME", conflicts_with_all = ["parent", "print_command", "wait"])]
        host: Option<String>,
        /// Harness name; defaults to `defaults.harness`, else the first one configuration enables.
        #[arg(long)]
        harness: Option<String>,
        /// Native model id, as the dashboard's ctrl+o picks; defaults to the one in `defaults`.
        #[arg(long)]
        model: Option<String>,
        /// Reasoning effort, for a harness that takes one; defaults to the one in `defaults`.
        #[arg(long)]
        effort: Option<String>,
        /// Provider, for pi (`--provider`) and Codex (`model_provider`, served by a daemon of
        /// its own); defaults to the one in `defaults`.
        #[arg(long)]
        provider: Option<String>,
        /// The session's name, through the harness's own launch flag or its rename.
        #[arg(long)]
        name: Option<String>,
        /// List the session beneath this live session, by its full id, or beneath
        /// the session running this command with `self`. Without it the session stands alone.
        #[arg(long)]
        parent: Option<String>,
        /// Print the shell command instead of starting anything.
        #[arg(long)]
        print_command: bool,
        /// Keep the prompt out of cones' own launch record, for one that carries a secret.
        #[arg(long)]
        no_prompt_record: bool,
        /// After printing the id, block until the harness reports the session's turn ended, it
        /// asks for input, failed, stopped or left, and print `ID<TAB>STATE`. Run it as a
        /// background task, so its exit wakes you when the worker stops. That is not a
        /// finished task: read the worker's report.
        #[arg(long, requires = "prompt")]
        wait: bool,
        /// With --wait, give up after this many seconds, fractions allowed, and exit 2. It does
        /// not limit or stop the session.
        #[arg(long, value_parser = seconds, requires = "wait")]
        timeout: Option<std::time::Duration>,
    },
    /// Start jobs whose ticks passed while the machine was off or logged out. The login agent runs this.
    Catchup {
        /// Name the ticks that were missed without starting anything.
        #[arg(long)]
        dry_run: bool,
    },
    /// Write and load the jobs' LaunchAgents, or systemd units on Linux; the dashboard runs this
    /// when a job is saved.
    #[command(name = "__install", hide = true)]
    Install {
        #[arg(long)]
        dry_run: bool,
    },
    /// Runs and live sessions as rows; the JSON format is documented in docs/cli.md.
    Ls {
        #[arg(long)]
        job: Option<String>,
        #[arg(long,value_parser=["started","ok","failed","timeout","skipped","crashed","input","active","shell","idle","blocked","done","stopped","exited"])]
        status: Option<String>,
        /// Only rows in this folder or under it, so a project's worktrees stay with the project.
        /// It names a folder on this machine, so remote hosts are left out, as with `--job`.
        #[arg(long)]
        dir: Option<PathBuf>,
        #[arg(long)]
        json: bool,
        /// Every run in the ledger, finished ones included; `--job` implies it. Without it a run
        /// is listed only while the dashboard's session list shows it: supervised or its agent live.
        #[arg(long)]
        runs: bool,
    },
    /// Reopen a conversation from history, detached, as the dashboard's Enter on a history row
    /// does. Prints its id; `cones send` gives it work.
    Resume {
        /// The conversation's full id as `cones search` or `cones ls` prints it.
        id: String,
        /// Take over a session running in its own terminal or started from a phone: stop that
        /// client, then resume the conversation here.
        #[arg(long)]
        take_over: bool,
    },
    /// Fork a conversation through its harness's native fork, detached, as the dashboard's
    /// fork does. Prints the fork's id; `cones send` gives it work.
    Fork {
        /// The conversation's full id as `cones search` or `cones ls` prints it.
        id: String,
    },
    /// End sessions' work and keep their conversations, all at once, one line per id; see
    /// docs/cli.md. `cones rm` also takes the rows off the list.
    Stop {
        /// Full session ids: the first column of `cones ls`, `id` in `cones ls --json`. A lone
        /// `-` reads them from stdin, the first tab-separated field of each line, so
        /// `cones ls --dir . --status done | cones stop -` works.
        #[arg(required = true)]
        ids: Vec<String>,
        /// Stop it even while its harness reports a turn running.
        #[arg(long)]
        force: bool,
    },
    /// Block until one of the sessions stops moving on its own, and print `ID<TAB>STATE`. Run
    /// it as a background task, so its exit wakes you; see docs/cli.md.
    Wait {
        /// Full session ids as `cones ls` prints them, a job's session included.
        ids: Vec<String>,
        /// Give up after this many seconds, fractions allowed, and exit 2. It does not limit or
        /// stop any session.
        #[arg(long, value_parser = seconds)]
        timeout: Option<std::time::Duration>,
    },
    /// One note to any live session, through its own harness's delivery; see docs/cli.md.
    Send {
        /// The full session id as `cones ls` prints it.
        id: String,
        text: String,
    },
    /// Name a session through its harness's own rename, as the dashboard's ctrl+n does; see
    /// docs/cli.md.
    Rename {
        /// The full session id as `cones ls` prints it.
        id: String,
        name: String,
    },
    /// List a running session beneath another, as if that one had launched it with
    /// `cones launch --parent`; see docs/cli.md.
    Adopt {
        /// The full session id as `cones ls` prints it.
        id: String,
        /// The session to list it beneath, by its full id, or `self` for the session
        /// running this command.
        #[arg(long, default_value = "self")]
        parent: String,
        /// Take it out from beneath whichever session it is listed under instead.
        #[arg(long, conflicts_with = "parent")]
        remove: bool,
    },
    /// The one place a session is listed in on the dashboard: `cones place ID` prints it,
    /// `set` moves it and `remove` returns it to its folder; no id lists every placed session;
    /// see docs/cli.md.
    Place {
        /// The full session id as `cones ls` prints it.
        id: Option<String>,
        #[command(subcommand)]
        change: Option<PlaceChange>,
    },
    /// Ask a conversation one question in a read-only fork its harness keeps nothing of, and
    /// print the answer. The conversation itself is not written to; see docs/cli.md.
    Btw {
        /// The conversation's full id as `cones search` or `cones ls` prints it.
        id: String,
        question: String,
        /// The model the fork answers on, instead of a Claude conversation's own or, for other
        /// harnesses, the configured default. Another model reads the context uncached.
        #[arg(long)]
        model: Option<String>,
        /// Give up after this many seconds, fractions allowed, end the fork and exit 2.
        #[arg(long, value_parser = seconds)]
        timeout: Option<std::time::Duration>,
    },
    /// Compact a live session's context through its harness's own compaction, and return once
    /// it is done; see docs/cli.md.
    Compact {
        /// The full session id as `cones ls` prints it.
        id: String,
    },
    /// What the dashboard's ctrl+x twice does to rows: stop and remove them, all at once, one
    /// line per target; the way to close finished agents. See docs/cli.md.
    Rm {
        /// Full run or session ids (the first column of `cones ls`, `id` in `cones ls --json`),
        /// job names or open folders' paths. A lone `-` reads them from stdin, the first
        /// tab-separated field of each line, so `cones ls --dir . --status done | cones rm -`
        /// works.
        #[arg(required = true)]
        targets: Vec<String>,
    },
    /// A run's captured output; the dashboard opens this in a viewer.
    #[command(name = "__logs", hide = true)]
    Logs {
        id: String,
        #[arg(long)]
        follow: bool,
        #[arg(long)]
        raw: bool,
    },
    /// A background session or a finished run in this terminal; the dashboard opens this.
    #[command(name = "__attach", hide = true)]
    Attach {
        id: String,
        #[arg(long)]
        print_command: bool,
    },
    /// Notes to the agents working in a folder, their replies, and the gate that waits for
    /// either. Who to write to and what it means is the caller's judgment, not a command.
    Comms {
        /// The folder the agents share; defaults to the current directory. Worktrees under it
        /// belong to it, so a worker that moves into one stays on the same roster.
        #[arg(long, global = true)]
        dir: Option<PathBuf>,
        #[command(subcommand)]
        task: CommsTask,
    },
    /// What a coordinator needs a program for: its claim on a folder, its wake gate, its mail
    /// and its notes. Coordination itself is the skill's judgment, not a command.
    Coordinator {
        /// The coordinated folder; defaults to the current directory. Worktrees under it belong
        /// to it, so a worker that moves into one stays on the same roster.
        #[arg(long, global = true)]
        dir: Option<PathBuf>,
        #[command(subcommand)]
        task: CoordinatorTask,
    },
    /// A bundled skill's prose on stdout, for an agent that is already running: nothing loads a
    /// skill into a live session, and every harness can read a command's output.
    Skill {
        /// Skill name; omitted, the bundled names are listed one per line.
        name: Option<String>,
    },
    /// How to change settings: the settings file's path and its full field reference, for you or your
    /// agent to edit the file directly. --check validates the file instead.
    Config {
        #[arg(long)]
        check: bool,
        #[command(subcommand)]
        task: Option<ConfigTask>,
    },
    #[command(name = "__list", hide = true)]
    List,
    #[command(name = "__worker", hide = true)]
    Worker {
        #[arg(long)]
        run_id: String,
    },
    /// A session's conversation as text; see docs/cli.md. Reading starts nothing.
    Show {
        /// The full session id as the roster prints it.
        id: String,
        /// Export this many of the most recent messages instead of the default 40.
        #[arg(long, conflicts_with = "all")]
        tail: Option<usize>,
        /// The whole conversation the harness recorded, however long it is.
        #[arg(long)]
        all: bool,
        /// A search hit's `anchor.offset`: the messages around it instead of the tail.
        #[arg(long, conflicts_with_all = ["tail", "all"])]
        at: Option<u64>,
        /// Messages on each side of `--at`, default 5.
        #[arg(long, requires = "at")]
        context: Option<usize>,
        /// Machine-readable identity, messages and omission counts.
        #[arg(long)]
        json: bool,
        /// Keep printing messages as the harness records them, until interrupted.
        #[arg(long, conflicts_with_all = ["all", "at", "json"])]
        follow: bool,
        /// Restrict identity resolution to this harness.
        #[arg(long)]
        harness: Option<String>,
        /// Restrict identity resolution to this configured native home.
        #[arg(long)]
        home: Option<PathBuf>,
    },
    /// Search native conversation history without starting or resuming a session.
    Search {
        query: String,
        #[arg(long, value_enum, default_value = "words")]
        mode: cones::history_api::Mode,
        /// Only this folder and its descendants.
        #[arg(long)]
        dir: Option<PathBuf>,
        #[arg(long)]
        harness: Option<String>,
        /// Only this configured native home.
        #[arg(long)]
        home: Option<PathBuf>,
        /// Earliest recorded last activity, as an RFC 3339 timestamp.
        #[arg(long)]
        since: Option<chrono::DateTime<chrono::Utc>>,
        /// When you remember it happening. Hits in that window rank first; the rest follow.
        #[arg(long, value_enum, default_value = "any")]
        when: cones::history_api::When,
        #[arg(long, default_value_t = 20)]
        limit: usize,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        /// Wait this long for semantic indexing; incomplete results are labelled.
        #[arg(long, default_value_t = 30)]
        wait_seconds: u64,
        #[arg(long)]
        json: bool,
        /// Search this configured remote host's history instead. `--dir` and `--home` are
        /// absolute paths there.
        #[arg(long, value_name = "NAME")]
        host: Option<String>,
    },
    /// Build the meaning-search index for every conversation, with progress; see docs/cli.md.
    Index {
        /// Stop after this many seconds; finished batches are kept.
        #[arg(long)]
        timeout: Option<u64>,
        /// One JSON status line per change on stdout instead of a progress bar.
        #[arg(long)]
        json: bool,
        #[command(subcommand)]
        task: Option<IndexTask>,
    },
    /// Serve history search and the control commands over MCP stdio until stdin closes.
    Mcp,
    /// The agents folder, `~/agents`: plain files for every live agent and the commands that
    /// write to them; see docs/folder.md.
    Folder {
        #[command(subcommand)]
        task: FolderTask,
    },
}

#[derive(Subcommand)]
enum FolderTask {
    #[command(hide = true, name = "__exchange")]
    Exchange { request: String },
    /// Write `~/agents` and the LaunchAgent that keeps it current.
    Install,
    /// Take `~/agents` and its LaunchAgent away, keeping any unread inbox.
    Uninstall,
    /// What the LaunchAgent runs: publish the folder and drain inboxes until stopped.
    Serve,
    /// One note to each agent named, `ID[,ID...]` or `all`; returns once it is delivered.
    /// TEXT is the remaining words joined with spaces, or stdin when there are none.
    Send {
        to: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        text: Vec<String>,
    },
    /// The answer to each named agent's last note, or with no ID those the caller started.
    Wait {
        #[arg(short = 't', value_parser = seconds)]
        timeout: Option<std::time::Duration>,
        ids: Vec<String>,
    },
    /// Start an agent in DIR and print its number.
    Start {
        #[arg(short = 't')]
        tool: Option<String>,
        #[arg(short = 'm')]
        model: Option<String>,
        #[arg(short = 'n')]
        name: Option<String>,
        #[arg(short = 'l')]
        limits: Vec<String>,
        #[arg(short = 'a')]
        allow: Vec<String>,
        dir: PathBuf,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        text: Vec<String>,
    },
    /// End each agent named; its conversation stays.
    Stop {
        #[arg(required = true)]
        ids: Vec<String>,
    },
    /// Ask a copy of the agent; the agent itself is not interrupted.
    Ask {
        id: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        text: Vec<String>,
    },
    /// Copy an agent, optionally with a first note, and print the copy's number.
    Fork {
        #[arg(short = 'n')]
        name: Option<String>,
        id: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        text: Vec<String>,
    },
}

#[derive(Subcommand)]
enum IndexTask {
    /// Counts, model and cache, without loading a model or embedding anything.
    Status {
        #[arg(long)]
        json: bool,
    },
}

/// A positive, finite number of seconds, which may be fractional.
/// A folder command's TEXT: its words joined with spaces, or stdin when there are none and
/// stdin is no terminal. Never changed otherwise; empty is none.
fn folder_text(words: Vec<String>) -> Result<Option<String>> {
    use std::io::IsTerminal;
    let text = if words.is_empty() && !std::io::stdin().is_terminal() {
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text)?;
        text
    } else {
        words.join(" ")
    };
    Ok(Some(text).filter(|t| !t.is_empty()))
}

fn folder_usage(why: &str) -> Result<i32> {
    eprintln!("cones: {why}");
    Ok(2)
}

fn seconds(value: &str) -> Result<std::time::Duration, String> {
    match value.parse::<f64>() {
        Ok(s) if s.is_finite() && s > 0.0 => Ok(std::time::Duration::from_secs_f64(s)),
        _ => Err(format!("{value} is not a positive number of seconds")),
    }
}

fn index_progress(s: &cones::history_api::IndexStatus) -> String {
    use cones::history_api::Phase;
    let label = match s.phase {
        Phase::Syncing => return "Reading conversations…".into(),
        Phase::Waiting => "Another cones process is indexing",
        Phase::DownloadingModel => "Downloading model",
        Phase::Embedding | Phase::Failed => "Indexing",
        Phase::Done => "Indexed",
    };
    let width = 24;
    let filled = if s.passages > 0 {
        (s.embedded * width / s.passages) as usize
    } else {
        width as usize
    };
    let mut line = format!(
        "{label} ▕{}{}▏ {}/{}",
        "█".repeat(filled),
        "░".repeat(width as usize - filled),
        s.embedded,
        s.passages
    );
    if let Some(rate) = s.rate {
        line += &format!(" · {rate:.0}/s");
    }
    if let Some(eta) = s.eta_seconds.filter(|_| s.remaining > 0) {
        line += &format!(" · ~{}m{:02}s left", eta / 60, eta % 60);
    }
    line
}

fn index_summary(s: &cones::history_api::IndexStatus) -> String {
    format!(
        "{}/{} passages embedded · {} remaining · {} conversations · model {} · cache {} ({:.1} MB)",
        s.embedded,
        s.passages,
        s.remaining,
        s.conversations,
        if s.model_downloaded {
            "downloaded"
        } else {
            "not downloaded"
        },
        s.cache
            .as_ref()
            .map_or("none".into(), |p| p.display().to_string()),
        s.cache_bytes as f64 / 1e6
    )
}

/// `cones config` prints this ahead of docs/config.md, so the reference stays the one in docs/.
const CONFIG_GUIDE: &str = "\
# Changing cones settings

Every setting lives in one YAML file: __JOBS__

`cones config set KEY VALUE` sets one value by its dotted path and `cones config unset KEY`
restores its built-in; both refuse a value the file would not accept. VALUE is YAML:

    cones config set columns '[state, bypass, context, activity, model, age, last_active, folder, last_reply]'
    cones config set highlight cyan
    cones config set defaults.model sonnet

Jobs and anything else can be edited in the file directly:

- Keep the comments, layout and fields you were not asked to change.
- A missing file starts as `version: 4` and `jobs: []`.
- Setting a column list replaces the defaults, so copy the default list from the table
  below and add to it, as the columns example above does.
- Run `cones config --check` after editing by hand. An invalid file is not loaded and the dashboard
  falls back to built-in defaults without saying why.
- A running dashboard rereads the file on its next refresh. Scheduled jobs also need their
  LaunchAgents (systemd units on Linux) rewritten: run `cones __install` after adding,
  changing or removing a job.
- Links below are relative to https://github.com/YuvalSarel1/cones/tree/main/docs.

";

fn main() {
    let code = match execute(Cli::parse()) {
        Ok(code) => code,
        Err(e) => {
            // A dashboard can fail because its terminal closed; reporting that must not panic.
            let _ = writeln!(std::io::stderr(), "cones: {e:#}");
            1
        }
    };
    std::process::exit(code);
}
fn execute(cli: Cli) -> Result<i32> {
    if matches!(cli.command, Some(Action::TerminalHost)) {
        return Ok(cones::terminal_host::serve()?);
    }
    if let Some(Action::Worker { run_id }) = &cli.command {
        return runner::worker(run_id);
    }
    // A reader piped into `head` should end quietly when the pipe closes, as other CLIs do,
    // instead of panicking in `println!`. Only commands that print and change nothing: a
    // supervisor or the dashboard must outlive a closed stdout.
    if matches!(
        cli.command,
        Some(
            Action::Ls { .. }
                | Action::Show { .. }
                | Action::Search { .. }
                | Action::Skill { .. }
                | Action::List
        )
    ) {
        // SAFETY: restoring the default disposition before any thread starts.
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    }
    let cwd = std::env::current_dir()?;
    let state = cones::expand_path(
        &cli.state_dir.unwrap_or_else(|| PathBuf::from("~/.cones")),
        &cwd,
    )?;
    let jobs_path = match &cli.config {
        Some(path) => cones::expand_path(path, &cwd)?,
        None => config::default_path()?,
    };
    let claude = cones::fleet::claude_dir()?;
    cones::harness::spec::configure_homes(&config::homes(&jobs_path));
    cones::fleet::configure_titles(config::original_titles(&jobs_path));
    // No subcommand is the dashboard: `cones` is the dashboard, and the rest is machinery.
    let Some(command) = cli.command else {
        // Now that a bare `cones` is the dashboard, a pipe or a cron line reaches it by accident.
        ensure!(
            std::io::stdout().is_terminal(),
            "the dashboard is what plain `cones` does, and it needs a terminal"
        );
        // An install replaces the binary the agents name, which leaves launchd holding a code
        // requirement no new build can satisfy. Starting the dashboard is the moment after an
        // install that cones gets to run, so it is where the agents are made launchable again.
        if let Err(e) = launchd::relearn_signatures() {
            eprintln!("cones: schedules may not fire: {e:#}");
        }
        if let Err(e) = launchd::refresh_folder(&state) {
            eprintln!("cones: the agents folder still runs an older cones: {e:#}");
        }
        let home = dirs::home_dir().context("missing home directory")?;
        if let Err(e) = cones::harness::install_skill(&state, &claude, &home) {
            eprintln!("cones: the cones skill was not installed: {e:#}");
        }
        return cones::tui::run(
            &std::env::current_exe()?,
            &jobs_path,
            &state,
            &claude,
            cli.debug,
            cli.trace,
        );
    };
    // A policy the user wrote is never replaced by the built-in one: a jobs.yaml that is there
    // and does not load refuses every command. Only a missing file means the defaults.
    config::policy(&jobs_path)?;
    let hosts = config::hosts(&jobs_path);
    for (verb, ids) in session_ids(&command) {
        for id in ids {
            cones::remote::refuse(&hosts, id, verb)?;
        }
    }
    match command {
        Action::TerminalHost => unreachable!(),
        Action::Folder { task } => {
            use cones::folder::command;
            // Its no-follow file calls and inbox writer check are macOS's own.
            ensure!(cfg!(target_os = "macos"), "the agents folder needs macOS");
            let env = command::Env {
                state: &state,
                claude: &claude,
                jobs: &jobs_path,
            };
            match task {
                FolderTask::Exchange { request } => command::exchange(&request),
                FolderTask::Install => command::install(&env),
                FolderTask::Uninstall => command::uninstall(&env),
                FolderTask::Serve => command::serve(&env),
                FolderTask::Send { to, text } => match folder_text(text)? {
                    Some(text) => command::send(&env, &to, &text),
                    None => folder_usage("send needs a TEXT, as words or on stdin"),
                },
                FolderTask::Wait { timeout, ids } => command::wait(&env, &ids, timeout),
                FolderTask::Start {
                    tool,
                    model,
                    name,
                    limits,
                    allow,
                    dir,
                    text,
                } => command::start(
                    &env,
                    command::Start {
                        tool: tool.as_deref(),
                        model: model.as_deref(),
                        name: name.as_deref(),
                        limits: &limits,
                        allow: &allow,
                        dir: &dir,
                        text: folder_text(text)?.as_deref(),
                    },
                ),
                FolderTask::Stop { ids } => command::stop(&env, &ids),
                FolderTask::Ask { id, text } => match folder_text(text)? {
                    Some(text) => command::ask(&env, &id, &text),
                    None => folder_usage("ask needs a TEXT, as words or on stdin"),
                },
                FolderTask::Fork { name, id, text } => {
                    command::fork(&env, name.as_deref(), &id, folder_text(text)?.as_deref())
                }
            }
        }
        Action::Install { dry_run } => {
            launchd::install(
                &config::read_jobs(&jobs_path)?,
                &std::env::current_exe()?,
                &fs::canonicalize(jobs_path)?,
                &state,
                dry_run,
            )?;
            Ok(0)
        }
        Action::Catchup { dry_run } => {
            let jobs = config::read_jobs(&jobs_path)?;
            let runs = Ledger::new(&state)?.runs()?;
            let now = Local::now();
            let mut failed = false;
            for job in jobs
                .iter()
                .filter(|j| j.enabled && j.catch_up == config::CatchUp::Once)
            {
                // The mark is the last tick launchd actually delivered, skip or run alike. A job
                // with no scheduled run behind it has missed nothing: there is no window yet.
                let Some(last) = runs
                    .iter()
                    .rev()
                    .find(|r| {
                        r.started.job.as_deref() == Some(job.name.as_str())
                            && r.started.trigger.as_deref() == Some("schedule")
                    })
                    .and_then(|r| r.started.fired_at)
                else {
                    continue;
                };
                let since = launchd::catchup_since(
                    last.with_timezone(&Local),
                    launchd::installed_at(&job.name)?,
                    now,
                );
                let Some(missed) = launchd::first_missed(&job.schedule, since, now)? else {
                    continue;
                };
                println!("{}\tmissed\t{}", job.name, missed.format("%Y-%m-%d %H:%M"));
                // One run per job however many ticks passed: `catch_up: once`. Admission still
                // decides, so a catch-up onto a running job is skipped like any other tick.
                if !dry_run && let Err(e) = launchd::kickstart(&job.name) {
                    // One job without an agent must not keep the others from catching up.
                    eprintln!("cones: {}: {e:#}", job.name);
                    failed = true;
                }
            }
            Ok(if failed { 1 } else { 0 })
        }
        Action::Run {
            job,
            prompt,
            trigger,
        } => {
            let jobs = config::read_jobs(&jobs_path).unwrap_or_default();
            let named = match &job {
                Some(name) => Some(
                    jobs.iter()
                        .find(|j| &j.name == name)
                        .context("unknown job name")?,
                ),
                None => None,
            };
            let adhoc;
            let job = match prompt {
                Some(p) => {
                    adhoc = config::adhoc(named.or(jobs.first()), &p, &cwd)?;
                    &adhoc
                }
                None => named.context("a job name or --prompt is required")?,
            };
            let ledger = Ledger::new(&state)?;
            let status = runner::run(
                job,
                &ledger,
                &std::env::current_exe()?,
                match trigger {
                    Trigger::Manual => "manual",
                    Trigger::Schedule => "schedule",
                },
            )?;
            Ok(match status {
                Status::Ok | Status::Skipped | Status::Input => 0,
                Status::Timeout => 124,
                _ => 1,
            })
        }
        Action::Launch {
            prompt,
            dir,
            host,
            harness: named,
            model,
            effort,
            provider,
            name,
            parent,
            print_command,
            no_prompt_record,
            wait,
            timeout,
        } => {
            ensure!(
                !(wait && print_command),
                "--print-command starts nothing to wait for"
            );
            if let Some(host) = host {
                let host = cones::remote::find(&hosts, &host)?;
                let launch = cones::remote::Launch {
                    dir,
                    prompt,
                    harness: named,
                    model,
                    effort,
                    provider,
                    name,
                    no_prompt_record,
                };
                let (id, report) = cones::remote::launch(&state, host, &launch)?;
                eprint!("{report}");
                println!("{id}");
                return Ok(0);
            }
            let dir = cones::expand_path(&dir, &cwd)?
                .canonicalize()
                .context("launch directory")?;
            ensure!(dir.is_dir(), "{} is not a folder", dir.display());
            let mut policy = config::defaults(&jobs_path);
            let launchable = harness::launchable();
            let kind = match &named {
                Some(name) => {
                    let kind = harness::by_name(name)
                        .with_context(|| format!("unknown harness {name}"))?
                        .kind;
                    ensure!(launchable.contains(&kind), "{name} cannot start a session");
                    kind
                }
                None => policy
                    .harness
                    .filter(|k| policy.enabled_for(*k))
                    .or_else(|| launchable.iter().copied().find(|k| policy.enabled_for(*k)))
                    .context("configuration enables no harness")?,
            };
            ensure!(
                policy.enabled_for(kind),
                "{kind} is turned off in the configuration"
            );
            if let Some(model) = model {
                ensure!(!model.is_empty(), "--model cannot be empty");
                ensure!(policy.set_model_for(kind, model), "{kind} takes no --model");
            }
            if let Some(effort) = effort {
                ensure!(!effort.is_empty(), "--effort cannot be empty");
                ensure!(
                    policy.set_effort_for(kind, effort),
                    "{kind} takes no --effort"
                );
            }
            if let Some(provider) = provider {
                ensure!(!provider.is_empty(), "--provider cannot be empty");
                ensure!(
                    policy.set_provider_for(kind, provider),
                    "{kind} takes no --provider"
                );
            }
            let name = name.map(|n| n.trim().to_owned());
            let spec = harness::spec(kind);
            let flag = spec.launch.as_ref().is_some_and(|l| l.name.is_some());
            if let Some(name) = &name {
                ensure!(!name.is_empty(), "--name cannot be empty");
                ensure!(
                    !name.chars().any(char::is_control),
                    "--name must be a single line without control characters"
                );
                ensure!(
                    flag || spec.operations.rename,
                    "{kind} keeps no session name cones can set"
                );
                ensure!(
                    flag || !print_command,
                    "{kind} has no launch flag for a name, so --print-command cannot carry one; \
                     run the command, then `cones rename`"
                );
            }
            // The launcher says which session the launch belongs to, checked before anything
            // starts: an id that names no live session is refused rather than recorded.
            let parent = match parent {
                None => None,
                Some(parent) => Some(live_parent(
                    &cones::tui::sessions(&claude, &state, &config::defaults(&jobs_path))?,
                    &parent,
                )?),
            };
            let prompt = prompt.unwrap_or_default();
            // Codex's command names its daemon's address, which only a running daemon reports.
            ensure!(
                !print_command
                    || harness::spec(kind).launch.as_ref().map(|l| l.handler)
                        != Some(harness::spec::LaunchHandler::CodexRemote)
                    || cones::codex::daemon_pid(&cones::codex::provider_home(
                        &cones::codex::home(&claude),
                        policy.provider_for(kind),
                    )?)
                    .is_some(),
                "{kind}'s command names its daemon's address and no daemon is running;                  --print-command starts nothing, so run `{kind} app-server daemon start` first"
            );
            let start = harness::start(
                kind,
                &dir,
                prompt.trim(),
                name.as_deref().filter(|_| flag),
                &policy,
            )?;
            if print_command {
                let command = match start {
                    harness::Start::Background(c) => c,
                    harness::Start::Foreground(c) => harness::restore_stdin_prompt(c)?,
                };
                println!("{}", shell_command(dir.as_os_str(), &command));
                return Ok(0);
            }
            let since = chrono::Utc::now();
            // A detached launch outlives this shell and prints one id for the other
            // commands. Which kind of id that is depends on the harness; see docs/cli.md.
            let started = cones::launch::detached(
                &state,
                &claude,
                kind,
                &dir,
                prompt.trim(),
                !no_prompt_record,
                &policy,
                start,
            )?;
            eprintln!(
                "{} running detached, {}",
                started.harness,
                started.identity.describe()
            );
            println!("{}", started.id);
            if let Some(parent) = parent {
                let rows = cones::tui::sessions(&claude, &state, &config::defaults(&jobs_path))?;
                let parent = rows
                    .iter()
                    .find(|s| s.session_id == parent)
                    .with_context(|| {
                        format!("{} started, but its parent {parent} ended", started.id)
                    })?;
                let link = cones::relations::launch(
                    &claude,
                    &rows,
                    parent,
                    &started.harness,
                    &started.id,
                    started.pid,
                    started.identity != cones::launch::Identity::Process,
                );
                cones::relations::record(&state, link).with_context(|| {
                    format!("{} started but its launcher was not recorded", started.id)
                })?;
            }
            if let Some(name) = name.filter(|_| !flag) {
                // The session is running whatever happens here, so its id is out first.
                let session = cones::tui::sessions(&claude, &state, &config::defaults(&jobs_path))?
                    .into_iter()
                    .find(|s| s.session_id == started.id)
                    .with_context(|| {
                        format!("{} is not on the roster yet to be named", started.id)
                    })?;
                harness::rename(
                    &session,
                    &harness::home_of(&session, &claude),
                    &state,
                    &name,
                )
                .with_context(|| format!("{} started but was not named", started.id))?;
            }
            if wait {
                use std::io::Write;
                std::io::stdout().flush()?;
                match cones::launch::wait(
                    &state,
                    &claude,
                    &jobs_path,
                    std::slice::from_ref(&started.id),
                    Some(since),
                    timeout,
                )? {
                    Some(settled) => print!("{settled}"),
                    None => {
                        println!("timeout");
                        return Ok(2);
                    }
                }
            }
            Ok(0)
        }
        Action::Ls {
            job,
            status,
            dir,
            json,
            runs,
        } => {
            let history = runs || job.is_some();
            // Asked first and collected last, so a host costs only what the local read did not.
            let asked: Vec<_> = hosts
                .iter()
                .filter(|_| {
                    dir.is_none()
                        && job.is_none()
                        && std::env::var_os(cones::remote::NO_HOSTS).is_none()
                })
                .map(|host| {
                    let mut extra: Vec<std::ffi::OsString> = vec![];
                    extra.extend(runs.then(|| "--runs".into()));
                    extra.extend(status.as_ref().map(|s| format!("--status={s}").into()));
                    let (state, host) = (state.clone(), host.clone());
                    std::thread::spawn(move || {
                        let roster = cones::remote::list(&state, &host, &extra);
                        (host.name, roster)
                    })
                })
                .collect();
            cones::cost::init(&state, false);
            let ledger = Ledger::new(&state)?;
            if let Err(e) = cones::runner::reap_orphans(&ledger) {
                eprintln!("cones: {e:#}");
            }
            // ponytail: canonicalize both sides, so /var and /private/var compare equal on macOS
            // and a worktree reached through a symlink still belongs to its folder. A path that
            // cannot be resolved stays as given.
            let real = |p: &std::path::Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
            let scope = dir.as_deref().map(real);
            // No folder at all cannot be placed, so a scoped read leaves it out.
            let inside = |p: Option<&std::path::Path>| match (&scope, p) {
                (None, _) => true,
                (Some(_), None) => false,
                (Some(scope), Some(p)) => {
                    let p = real(p);
                    p == *scope || p.starts_with(scope)
                }
            };
            // A reader gets a table; a script taking stdout alone gets tab-separated rows, their
            // columns named on stderr.
            let width = if json { None } else { table_width() };
            let mut table = Vec::new();
            if !json && width.is_none() {
                eprintln!("id\tjob or folder\tstatus\tstarted\tharness\tcost\treason or tokens");
            }
            // A run the dashboard hid is out of its rows here too; the ledger keeps it.
            let hidden = ledger.hidden()?;
            let unread = cones::unread_runs(&state);
            // Launches carry `launched_by` as the dashboard nests them, so a script sees its tree.
            let related = |mut rows: Vec<cones::fleet::Session>| -> anyhow::Result<_> {
                cones::relations::apply(
                    &cones::relations::read(&state)?,
                    &claude,
                    &mut rows,
                    config::launched_under_parent(&jobs_path),
                );
                Ok(rows)
            };
            // A run that started a session is that session in JSON, carrying its run.
            let live = related(cones::tui::sessions(
                &claude,
                &state,
                &config::defaults(&jobs_path),
            )?)?;
            let agent = |run: &cones::ledger::Run| {
                run.started.session_id.as_deref().and_then(|id| {
                    live.iter()
                        .find(|s| s.session_id == id || s.native_id.as_deref() == Some(id))
                })
            };
            // A live agent's state stands for its run's, as in the dashboard's row.
            let shown = |run: &cones::ledger::Run| {
                agent(run)
                    .filter(|s| !s.state.left())
                    .map_or_else(|| run.status(), |s| s.state.to_string())
            };
            for run in ledger.runs()?.into_iter().rev().filter(|r| {
                !hidden.contains(&r.started.run_id)
                    && (history
                        || r.status() == "started"
                        || unread.contains(&r.started.run_id)
                        || agent(r).is_some_and(|s| !s.state.left()))
                    && job
                        .as_ref()
                        .is_none_or(|j| r.started.job.as_ref() == Some(j))
                    && status.as_ref().is_none_or(|s| {
                        shown(r) == *s || (s == "started" && r.status() == "started")
                    })
                    && inside(
                        r.started
                            .cwd
                            .as_deref()
                            .or_else(|| r.terminal.as_ref()?.cwd.as_deref()),
                    )
            }) {
                if json {
                    let projected = run.started.session_id.as_deref().map(|id| {
                        let session = agent(&run);
                        let state = session
                            .map_or_else(|| run.status().to_string(), |s| s.state.to_string());
                        let session = session.map_or_else(
                            || {
                                serde_json::json!({
                                    "session_id": id, "harness": run.started.harness,
                                    "cwd": run.started.cwd, "state": "-",
                                })
                            },
                            |s| serde_json::json!(s),
                        );
                        serde_json::json!({
                            "kind": "session", "id": id, "status": state, "session": session,
                            "run": {"run_id": run.started.run_id, "job": run.started.job,
                                    "status": run.status(), "started": run.started,
                                    "terminal": run.terminal},
                        })
                    });
                    println!(
                        "{}",
                        projected.unwrap_or_else(|| serde_json::json!({"kind":"run","id":run.started.run_id,"status":run.status(),"started":run.started,"terminal":run.terminal}))
                    );
                } else {
                    let last = run.terminal.as_ref().unwrap_or(&run.started);
                    let job = run.started.job.as_deref();
                    let harness = run
                        .started
                        .harness
                        .map_or_else(|| "-".into(), |h| h.to_string());
                    // The ledger's cost stops at the run's end; its session may have gone on.
                    let cost = agent(&run)
                        .filter(|s| s.cost_usd.is_some())
                        .map(|s| cones::cost::display(s.cost_usd, s.cost_info.as_ref()))
                        .or_else(|| last.cost_usd.map(cones::fleet::cost))
                        .unwrap_or_else(|| "-".into());
                    let state = shown(&run);
                    if width.is_some() {
                        table.push(Listed {
                            host: None,
                            folder: run
                                .started
                                .cwd
                                .as_deref()
                                .or(last.cwd.as_deref())
                                .map_or_else(|| "-".into(), cones::fleet::tilde),
                            state,
                            title: format!("◆ {}", job.unwrap_or("run")),
                            age: run
                                .started
                                .fired_at
                                .map_or_else(|| "-".into(), cones::fleet::age),
                            harness,
                            cost,
                            id: run.started.run_id.clone(),
                        });
                        continue;
                    }
                    println!(
                        "{}\t{}\t{}\t{}\t{}\t{}\t{}",
                        run.started.run_id,
                        job.unwrap_or("-"),
                        state,
                        local_time(run.started.fired_at),
                        harness,
                        cost,
                        last.reason.as_deref().unwrap_or("-")
                    );
                }
            }
            // Append unowned fleet sessions using the run table's columns.
            for s in related(cones::tui::fleet_rows(
                &claude,
                &state,
                &ledger.runs()?,
                &config::defaults(&jobs_path),
            )?)?
            .into_iter()
            .filter(|s| {
                job.is_none()
                    && status.as_ref().is_none_or(|st| s.state.as_str() == st)
                    && inside(Some(&s.cwd))
            }) {
                if json {
                    println!(
                        "{}",
                        serde_json::json!({"kind":"session","id":s.session_id,"status":s.state,"session":s})
                    );
                } else if width.is_some() {
                    table.push(Listed {
                        host: None,
                        folder: cones::fleet::tilde(&s.cwd),
                        state: s.state.to_string(),
                        title: list_title(&s),
                        age: s.started.map_or_else(|| "-".into(), cones::fleet::age),
                        harness: s.harness.clone(),
                        cost: cones::cost::display(s.cost_usd, s.cost_info.as_ref()),
                        id: s.session_id.clone(),
                    });
                } else {
                    println!(
                        "{}\t{}\t{}\t{}\t{}\t{}\t{}",
                        s.session_id,
                        cones::fleet::tilde(&s.cwd),
                        s.state,
                        local_time(s.started),
                        s.harness,
                        cones::cost::display(s.cost_usd, s.cost_info.as_ref()),
                        list_detail(&s)
                    );
                }
            }
            let mut unanswered = Vec::new();
            for host in asked {
                let Ok((name, roster)) = host.join() else {
                    continue;
                };
                match roster {
                    Err(e) => unanswered.push(format!("{name}: {e}")),
                    Ok(roster) if json => {
                        for row in &roster.rows {
                            println!("{}", row.value);
                        }
                    }
                    Ok(roster) => {
                        for row in &roster.rows {
                            let (listed, started, last) = remote_row(&name, &roster, row);
                            if width.is_some() {
                                table.push(listed);
                                continue;
                            }
                            println!(
                                "{}\t{}\t{}\t{}\t{}\t{}\t{last}",
                                listed.id,
                                listed.folder,
                                listed.state,
                                local_time(started),
                                listed.harness,
                                listed.cost
                            );
                        }
                    }
                }
            }
            if let Some(width) = width {
                print!("{}", listed_table(table, width));
            }
            // Rows that are missing are named, after the rows that are not.
            for host in unanswered {
                eprintln!("cones: {host}; its sessions are not listed");
            }
            Ok(0)
        }
        Action::Resume { id, take_over } => {
            if let Some((host, id)) = cones::remote::split(&hosts, &id) {
                let verb: &[&str] = if take_over {
                    &["resume", "--take-over"]
                } else {
                    &["resume"]
                };
                let said = cones::remote::act(&state, host, verb, &[id], &[])?;
                return Ok(relay(&said));
            }
            let entry = cones::show::entry(&claude, &id)?;
            let policy = config::defaults(&jobs_path);
            let rows = cones::tui::sessions(&claude, &state, &policy)?;
            let started = if take_over {
                cones::launch::take_over(&claude, &state, &policy, &entry, rows)?
            } else {
                cones::launch::resume(&state, &policy, &entry, &rows)?
            };
            eprintln!("{} running detached", started.harness);
            println!("{}", started.id);
            Ok(0)
        }
        Action::Fork { id } => {
            if let Some((host, id)) = cones::remote::split(&hosts, &id) {
                println!("{}", cones::remote::fork(&state, host, id)?);
                return Ok(0);
            }
            let entry = cones::show::entry(&claude, &id)?;
            let policy = config::defaults(&jobs_path);
            let started = cones::launch::fork(&state, &claude, &policy, &entry)?;
            eprintln!(
                "{} fork running detached, {}",
                started.harness,
                started.identity.describe()
            );
            println!("{}", started.id);
            Ok(0)
        }
        Action::Stop { ids, force } => {
            let ids = targets(ids)?;
            let (ids, away) = by_host(&hosts, ids);
            let verb: &[&str] = if force {
                &["stop", "--force"]
            } else {
                &["stop"]
            };
            let code = on_hosts(&away, |host, ids| {
                cones::remote::act(&state, host, verb, ids, &[])
            });
            if ids.is_empty() {
                return Ok(code);
            }
            let rows = cones::tui::sessions(&claude, &state, &config::defaults(&jobs_path))?;
            Ok(code
                | each(&ids, |id| {
                    let id = full_id(rows.iter().map(|s| s.session_id.clone()), id)?;
                    cones::t3::refuse(&id)?;
                    // An agent that read a worker's report may not know its own later note started a
                    // new turn; stopping would cut that turn off. Only a reported working state refuses.
                    ensure!(
                        force
                            || !rows
                                .iter()
                                .any(|s| s.session_id == id
                                    && s.state == cones::fleet::State::Active),
                        "{id} is working on a turn; wait for it (`cones wait {id}`) or pass --force to \
                     interrupt it"
                    );
                    cones::stop::session(&state, &claude, &id)
                }))
        }
        Action::Wait { ids, timeout } => {
            // Not clap's `required`: its usage error exits 2, which a watcher loop reads as a
            // timeout and re-arms at once. An empty list from a drained id file is an error.
            ensure!(
                !ids.is_empty(),
                "no session ids to wait on; an empty list means nothing is left to watch, so stop \
                 the loop"
            );
            let (here, away) = by_host(&hosts, ids.clone());
            if let Some((host, ids)) = away.first() {
                ensure!(
                    here.is_empty() && away.len() == 1,
                    "one wait watches the sessions of one machine; run one for each"
                );
                let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
                return Ok(match cones::remote::wait(&state, host, &ids, timeout)? {
                    Some(said) => relay(&said),
                    None => {
                        println!("timeout");
                        2
                    }
                });
            }
            match cones::launch::wait(&state, &claude, &jobs_path, &ids, None, timeout)? {
                Some(settled) => print!("{settled}"),
                None => {
                    println!("timeout");
                    return Ok(2);
                }
            }
            Ok(0)
        }
        Action::Send { id, text } => {
            if let Some((host, id)) = cones::remote::split(&hosts, &id) {
                let said = cones::remote::act(&state, host, &["send"], &[id], &[&text])?;
                return Ok(relay(&said));
            }
            let rows = cones::tui::sessions(&claude, &state, &config::defaults(&jobs_path))?;
            let id = listed_id(&rows, &id)?;
            print!(
                "{}",
                cones::coordinator::send_direct(&state, &claude, &rows, &id, &text)?
            );
            Ok(0)
        }
        Action::Rename { id, name } => {
            if let Some((host, id)) = cones::remote::split(&hosts, &id) {
                let said = cones::remote::act(&state, host, &["rename"], &[id], &[&name])?;
                return Ok(relay(&said));
            }
            let rows = cones::tui::sessions(&claude, &state, &config::defaults(&jobs_path))?;
            let id = listed_id(&rows, &id)?;
            let session = rows
                .iter()
                .find(|s| s.session_id == id)
                .with_context(|| format!("no session {id}; `cones ls` lists them"))?;
            harness::rename(session, &harness::home_of(session, &claude), &state, &name)?;
            println!("renamed {id} ({}) to {}", session.harness, name.trim());
            Ok(0)
        }
        Action::Adopt { id, parent, remove } => {
            let rows = cones::tui::sessions(&claude, &state, &config::defaults(&jobs_path))?;
            let id = listed_id(&rows, &id)?;
            let child = rows
                .iter()
                .find(|s| s.session_id == id)
                .with_context(|| format!("no live session {id}; `cones ls` lists them"))?;
            if remove {
                ensure!(
                    cones::relations::forget_launcher(&state, child)?,
                    "{id} is not listed beneath another session by cones"
                );
                println!("{id} ({}) stands alone", child.harness);
                return Ok(0);
            }
            let parent = live_parent(&rows, &parent)?;
            ensure!(id != parent, "a session cannot be its own parent");
            let launcher = rows.iter().find(|s| s.session_id == parent).unwrap();
            // Recorded as a launch, so it nests exactly like one; adopting it again moves it.
            let link = cones::relations::launch(
                &claude,
                &rows,
                launcher,
                &child.harness,
                &id,
                child.pid,
                true,
            );
            cones::relations::record(&state, link)?;
            println!("{id} ({}) is listed beneath {parent}", child.harness);
            Ok(0)
        }
        Action::Place { id, change } => {
            let mut store = cones::places::Places::load(&state);
            let Some(id) = id else {
                for (id, place) in &store.places.0 {
                    println!("{id}\t{place}");
                }
                return Ok(0);
            };
            let rows = cones::tui::sessions(&claude, &state, &config::defaults(&jobs_path))?;
            let id = listed_id(&rows, &id)?;
            let parent = |id: &str| {
                rows.iter()
                    .find(|s| s.session_id == id)
                    .and_then(|s| s.place_parent())
            };
            let to = match change {
                Some(PlaceChange::Set { place }) => Some(cones::places::Place::parse(&place)?),
                Some(PlaceChange::Remove { place }) => {
                    let now = store.of(&id, parent);
                    if let Some(place) = place
                        && cones::places::Place::parse(&place)? != now
                    {
                        anyhow::bail!("{id} is in {now}, not {place}");
                    }
                    Some(cones::places::Place::Folder)
                }
                None => None,
            };
            if let Some(to) = to {
                store.set(&id, to, parent);
                store.save(&state)?;
            }
            println!("{}", store.of(&id, parent));
            Ok(0)
        }
        Action::Btw {
            id,
            question,
            model,
            timeout,
        } => {
            if let Some((host, id)) = cones::remote::split(&hosts, &id) {
                let said = cones::remote::ask_aside(
                    &state,
                    host,
                    id,
                    &question,
                    model.as_deref(),
                    timeout,
                )?;
                return Ok(relay(&said));
            }
            let entry = cones::show::entry(&claude, &id)?;
            let policy = config::defaults(&jobs_path);
            match harness::btw(&entry, &policy, &question, model.as_deref(), timeout)? {
                Some(answer) => println!("{answer}"),
                None => {
                    println!("timeout");
                    return Ok(2);
                }
            }
            Ok(0)
        }
        Action::Compact { id } => {
            if let Some((host, id)) = cones::remote::split(&hosts, &id) {
                let said = cones::remote::act(&state, host, &["compact"], &[id], &[])?;
                return Ok(relay(&said));
            }
            let rows = cones::tui::sessions(&claude, &state, &config::defaults(&jobs_path))?;
            let id = listed_id(&rows, &id)?;
            let session = rows
                .iter()
                .find(|s| s.session_id == id)
                .with_context(|| format!("no session {id}; `cones ls` lists them"))?;
            harness::compact(session, &harness::home_of(session, &claude), &state)?;
            println!("compacted {id} ({})", session.harness);
            Ok(0)
        }
        Action::Rm { targets: list } => {
            let list = targets(list)?;
            let (list, away) = by_host(&hosts, list);
            let code = on_hosts(&away, |host, ids| cones::remote::remove(&state, host, ids));
            if list.is_empty() {
                return Ok(code);
            }
            let ledger = Ledger::new(&state)?;
            let runs = ledger.runs()?;
            let jobs = config::read_jobs(&jobs_path).unwrap_or_default();
            let rows = cones::tui::sessions(&claude, &state, &config::defaults(&jobs_path))?;
            // Jobs and folders rewrite one shared file each, so they go one at a time.
            let serial = std::sync::Mutex::new(());
            Ok(code
                | each(&list, |target| -> Result<String> {
                    cones::t3::refuse(target)?;
                    let target = target.to_owned();
                    // Asked from another machine, where a row was picked: never a job or a folder.
                    let rows_only = std::env::var_os(cones::remote::NO_HOSTS).is_some();
                    if !rows_only && jobs.iter().any(|j| j.name == target) {
                        let _held = serial.lock().unwrap_or_else(|e| e.into_inner());
                        // A running job's row stops its run, as in the dashboard; an idle one is deleted.
                        if let Some(run) = runs.iter().rev().find(|r| {
                            r.started.job.as_deref() == Some(&target) && r.status() == "started"
                        }) {
                            let removed =
                                cones::runner::remove(&ledger, &claude, &run.started.run_id)?;
                            return Ok(removed.unwrap_or_default());
                        }
                        config::write_job(&jobs_path, Some(&target), None)?;
                        launchd::install(
                            &config::read_jobs(&jobs_path)?,
                            &std::env::current_exe()?,
                            &fs::canonicalize(&jobs_path)?,
                            &state,
                            false,
                        )
                        .with_context(|| {
                            format!("job {target} deleted, but reinstalling the schedules failed")
                        })?;
                        return Ok(format!("deleted job {target}; schedules reinstalled\n"));
                    }
                    ensure!(
                        !rows_only || !target.contains('/'),
                        "{target} is not a session or run"
                    );
                    // No id holds a slash, so a path names a folder.
                    if target.contains('/')
                        || target.starts_with('~')
                        || target == "."
                        || target == ".."
                    {
                        let _held = serial.lock().unwrap_or_else(|e| e.into_inner());
                        let dir = match target.strip_prefix('~') {
                            Some(rest) => PathBuf::from(std::env::var("HOME")?)
                                .join(rest.trim_start_matches('/')),
                            None => PathBuf::from(&target),
                        };
                        cones::tui::close_folder(&state, &dir)?;
                        return Ok(format!(
                            "closed {target}; the folder itself and any pin are untouched\n"
                        ));
                    }
                    let ids = rows
                        .iter()
                        .map(|s| s.session_id.clone())
                        .chain(runs.iter().map(|r| r.started.run_id.clone()));
                    let id = full_id(ids, &target)?;
                    // A run is the jobs client's row; every other id is a session.
                    match cones::runner::remove(&ledger, &claude, &id)? {
                        Some(removed) => Ok(removed),
                        None => cones::stop::remove(&state, &claude, &rows, &id),
                    }
                }))
        }
        Action::Skill { name } => {
            let Some(name) = name else {
                for (bundled, _) in cones::harness::skills() {
                    println!("{bundled}");
                }
                return Ok(0);
            };
            let Some((_, text)) = cones::harness::skills().find(|(b, _)| *b == name) else {
                let bundled: Vec<_> = cones::harness::skills().map(|(b, _)| b).collect();
                bail!(
                    "no bundled skill {name}; there is {}",
                    bundled.join(" and ")
                );
            };
            print!("{text}");
            Ok(0)
        }
        Action::Config { check, task } => {
            if let Some(task) = task {
                let (key, value) = match &task {
                    ConfigTask::Set { key, value } => (key, Some(value.as_str())),
                    ConfigTask::Unset { key } => (key, None),
                };
                config::write_setting(&jobs_path, key, value)?;
            } else if check {
                config::read_jobs(&jobs_path)?;
                println!("{} is valid", jobs_path.display());
            } else {
                print!(
                    "{}",
                    CONFIG_GUIDE.replace("__JOBS__", &jobs_path.display().to_string())
                );
                print!("{}", include_str!("../docs/config.md"));
            }
            Ok(0)
        }
        Action::List => {
            cones::cost::init(&state, false);
            print!("{}", cones::tui::list(&jobs_path, &state, &claude)?);
            Ok(0)
        }
        Action::Logs { id, follow, raw } => {
            let ledger = Ledger::new(&state)?;
            if ledger.resolve(&id).is_err()
                && let Some(s) = cones::fleet::find(&claude, &id)?
            {
                let t = s
                    .transcript_path
                    .as_deref()
                    .context("session has no transcript")?;
                cones::fleet::follow(t, follow)?;
                return Ok(0);
            }
            output::logs(&ledger, &id, follow, raw)?;
            Ok(0)
        }
        Action::Attach { id, print_command } => {
            if let Some((host, id)) = cones::remote::split(&hosts, &id) {
                let mut command = cones::remote::attach(host, id)?;
                if print_command {
                    println!("{}", shell_command(cwd.as_os_str(), &command));
                    return Ok(0);
                }
                bail!("ssh could not run here: {}", command.exec());
            }
            // T3 keeps the client, so there is nothing to join: watch its conversation. A
            // dashboard on another machine opens the row through this command.
            if let Some(thread) = cones::t3::locate(&id) {
                if print_command {
                    println!("cones show {} --follow", thread.key.session_id);
                } else {
                    cones::show::follow(&thread, 40)?;
                }
                return Ok(0);
            }
            let ledger = Ledger::new(&state)?;
            // A live session is joined the way the dashboard's Enter joins it; what has ended
            // is resumed below.
            let rows = cones::tui::sessions(&claude, &state, &config::defaults(&jobs_path))?;
            let live = rows
                .iter()
                .find(|s| s.session_id == id || s.native_id.as_deref() == Some(&id));
            if !print_command && let Some(ended) = cones::terminal_host::client(&state, &id, live) {
                return Ok(ended?);
            }
            if let Some(s) = live.filter(|s| {
                s.harness != "claude"
                    || (s.pid.is_some_and(cones::fleet::alive) && ledger.resolve(&id).is_ok())
            }) {
                let mut command = harness::join(s, &harness::home_of(s, &claude), false)?;
                if print_command {
                    println!("{}", shell_command(s.cwd.as_os_str(), &command));
                    return Ok(0);
                }
                attach_real_tty(&mut command);
                bail!("attach failed: {}", command.exec())
            }
            let run = match ledger.resolve(&id) {
                Ok(run) => run,
                Err(e) => {
                    let s = cones::fleet::find(&claude, &id)?.ok_or(e)?;
                    ensure!(
                        s.harness == "claude",
                        "{} sessions are listed but cannot be attached; open them in their own terminal",
                        s.harness
                    );
                    let kind = serde_json::from_value(serde_json::Value::String(s.harness.clone()))
                        .context("unknown harness in fleet state")?;
                    let adapter = harness::adapter(kind)?;
                    let mut command = if s.pid.is_some_and(cones::fleet::alive) {
                        ensure!(
                            !s.own_terminal(),
                            "this claude runs interactively in its own terminal; `claude attach` takes background sessions only"
                        );
                        adapter.attach(&s.session_id, &s.cwd)?
                    } else {
                        adapter.resume(&s.session_id, &s.cwd, &config::defaults(&jobs_path))?
                    };
                    if print_command {
                        println!("{}", shell_command(s.cwd.as_os_str(), &command));
                        return Ok(0);
                    }
                    attach_real_tty(&mut command);
                    let error = command.exec();
                    bail!("native resume failed: {error}")
                }
            };
            let adapter = harness::adapter(run.started.harness.context("run has no harness")?)?;
            let mut command = runner::resume_finished(&run, adapter.as_ref())?;
            let session = run
                .started
                .session_id
                .as_deref()
                .context("run has no session ID")?;
            let cwd = run
                .started
                .cwd
                .as_deref()
                .context("run has no working directory")?;
            let native = adapter.transcript(session, cwd)?;
            if !native.is_file() {
                let archive = run
                    .terminal
                    .as_ref()
                    .and_then(|t| t.transcript.as_ref())
                    .context("native transcript is missing and no archive was recorded")?;
                ensure!(
                    archive.is_file(),
                    "archived transcript is missing: {}",
                    archive.display()
                );
                if !print_command {
                    cones::private_dir(native.parent().context("invalid transcript path")?)?;
                    let mut file = fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .mode(0o600)
                        .custom_flags(libc::O_NOFOLLOW)
                        .open(&native)?;
                    file.write_all(&fs::read(archive)?)?;
                    file.sync_all()?;
                }
            }
            if print_command {
                println!("{}", shell_command(cwd.as_os_str(), &command));
                return Ok(0);
            }
            attach_real_tty(&mut command);
            let error = command.exec();
            bail!("native resume failed: {error}")
        }
        Action::Comms { dir, task } => {
            comms(&folder(&state, &claude, &jobs_path, dir, &cwd)?, task)
        }
        Action::Coordinator { dir, task } => {
            let folder = folder(&state, &claude, &jobs_path, dir, &cwd)?;
            match task {
                CoordinatorTask::Start => {
                    if let Some(status) = harness::coordinator_status(&state, &folder.path) {
                        bail!(
                            "coordinator already running in {} (pid {}, session {})",
                            folder.path.display(),
                            status["pid"],
                            status["session"].as_str().unwrap_or("-")
                        );
                    }
                    let started =
                        harness::coordinator(&folder.path, &state, &config::defaults(&jobs_path))?
                            .status()
                            .context("start claude")?;
                    Ok(started.code().unwrap_or(1))
                }
                CoordinatorTask::Claim { release } => {
                    println!("{}", cones::coordinator::claim(&folder, release)?);
                    Ok(0)
                }
                CoordinatorTask::Tick => {
                    print!("{}", cones::coordinator::tick(&folder)?);
                    Ok(0)
                }
                CoordinatorTask::Comms(task) => comms(&folder, task),
            }
        }
        Action::Show {
            id,
            tail,
            all,
            at,
            context,
            json,
            follow,
            harness,
            home,
        } => {
            cones::history_api::validate_harness(harness.as_deref())?;
            if let Some((host, id)) = cones::remote::split(&hosts, &id) {
                ensure!(
                    !follow,
                    "--follow does not reach remote hosts; open the session in the dashboard"
                );
                let mut flags: Vec<std::ffi::OsString> = vec![];
                flags.extend(tail.map(|n| format!("--tail={n}").into()));
                flags.extend(at.map(|n| format!("--at={n}").into()));
                flags.extend(context.map(|n| format!("--context={n}").into()));
                flags.extend(harness.map(|h| format!("--harness={h}").into()));
                flags.extend(
                    home.map(|h| ["--home".into(), h.into()])
                        .into_iter()
                        .flatten(),
                );
                flags.extend(all.then(|| "--all".into()));
                flags.extend(json.then(|| "--json".into()));
                return Ok(relay(&cones::remote::show(&state, host, id, flags)?));
            }
            let home = home.map(|p| cones::expand_path(&p, &cwd)).transpose()?;
            let located =
                match cones::show::locate_scoped(&claude, &id, harness.as_deref(), home.as_deref())
                {
                    Ok(located) => located,
                    // Not a conversation's own id: a live row is listed by another one.
                    Err(missing) => {
                        ensure!(tail != Some(0), "--tail takes a positive number of lines");
                        match cones::show::live(
                            &state,
                            &claude,
                            &id,
                            harness.as_deref(),
                            home.as_deref(),
                        )? {
                            Some(cones::show::Live::Conversation(located)) => located,
                            Some(cones::show::Live::Screen(screen)) => {
                                ensure!(at.is_none(), "{id} has a screen, not a conversation");
                                ensure!(!follow, "{id} has a screen, not a conversation to follow");
                                if json {
                                    println!("{}", screen.json(tail, all));
                                } else {
                                    print!("{}", screen.render(tail, all));
                                }
                                return Ok(0);
                            }
                            None => return Err(missing),
                        }
                    }
                };
            if follow {
                cones::show::follow(&located, tail.unwrap_or(cones::show::DEFAULT_TAIL))?;
                return Ok(0);
            }
            let export = match at {
                Some(at) => cones::transcript::export_around(
                    &located.source,
                    &located.key.harness,
                    at,
                    context.unwrap_or(cones::show::DEFAULT_CONTEXT),
                )?,
                None => {
                    let tail = (!all).then(|| tail.unwrap_or(cones::show::DEFAULT_TAIL));
                    cones::transcript::export(&located.source, &located.key.harness, tail)?
                }
            };
            if json {
                println!("{}", cones::show::json(&located, &export));
            } else {
                print!("{}", cones::show::render(&export));
            }
            // The export is text on stdout; what is wrong with it belongs on stderr.
            if export.incomplete {
                eprintln!(
                    "cones: {} is being written; its last record is not in this export",
                    located.key.session_id
                );
            }
            Ok(0)
        }
        Action::Search {
            query,
            mode,
            dir,
            harness,
            home,
            since,
            when,
            limit,
            offset,
            wait_seconds,
            json,
            host,
        } => {
            if let Some(host) = host {
                let host = cones::remote::find(&hosts, &host)?;
                let word = |v: Option<clap::builder::PossibleValue>| {
                    v.map(|v| v.get_name().to_owned()).unwrap_or_default()
                };
                let mut flags: Vec<std::ffi::OsString> = vec![
                    format!("--mode={}", word(mode.to_possible_value())).into(),
                    format!("--when={}", word(when.to_possible_value())).into(),
                    format!("--limit={limit}").into(),
                    format!("--offset={offset}").into(),
                    format!("--wait-seconds={wait_seconds}").into(),
                ];
                flags.extend(harness.map(|h| format!("--harness={h}").into()));
                flags.extend(since.map(|t| format!("--since={}", t.to_rfc3339()).into()));
                for (flag, path) in [("--dir", dir), ("--home", home)] {
                    flags.extend(path.map(|p| [flag.into(), p.into()]).into_iter().flatten());
                }
                let limit = std::time::Duration::from_secs(wait_seconds + 30);
                let said = cones::remote::search(&state, host, &query, flags, json, limit)?;
                return Ok(relay(&said));
            }
            let mut service = cones::history_api::Service::discover(&claude, state, cwd);
            let results = service.search(cones::history_api::Search {
                query,
                mode,
                dir,
                harness,
                home,
                since,
                when,
                limit,
                offset,
                wait_seconds,
            })?;
            if json {
                println!("{}", serde_json::to_string(&results)?);
            } else {
                for entry in &results.entries {
                    println!(
                        "{}\t{}\t{}\t{}",
                        entry.key.session_id,
                        entry.key.harness,
                        entry.cwd.display(),
                        cones::transcript::plain(entry.title.as_deref().unwrap_or(""))
                    );
                    if let Some(hit) = &entry.hit
                        && !hit.snippet.is_empty()
                    {
                        println!("  {}", cones::transcript::plain(&hit.snippet));
                    }
                }
                eprintln!(
                    "{} matches; {} returned",
                    results.total,
                    results.entries.len()
                );
                if let Some(next) = results.next_offset {
                    eprintln!("next page: --offset {next}");
                }
                if results.pending {
                    eprintln!("cones: semantic search is incomplete; rerun to continue indexing");
                }
                if let Some(error) = &results.error {
                    eprintln!("cones: semantic search unavailable: {error}");
                }
            }
            Ok(if results.error.is_some() {
                1
            } else if results.pending {
                2
            } else {
                0
            })
        }
        Action::Index {
            timeout,
            json,
            task,
        } => {
            let json = json || matches!(task, Some(IndexTask::Status { json: true }));
            let mut service = cones::history_api::Service::discover(&claude, state, cwd);
            let status = match task {
                Some(IndexTask::Status { .. }) => {
                    let status = service.index_status()?;
                    if json {
                        println!("{}", serde_json::to_string(&status)?);
                    }
                    status
                }
                None => {
                    let bar = !json && std::io::stderr().is_terminal();
                    let status =
                        service.index(timeout.map(std::time::Duration::from_secs), |s| {
                            if json {
                                println!("{}", serde_json::to_string(s).unwrap());
                            } else if bar {
                                eprint!("\r\x1b[2K{}", index_progress(s));
                            } else {
                                eprintln!("{}", index_progress(s));
                            }
                        })?;
                    if bar {
                        eprintln!();
                    }
                    status
                }
            };
            if !json {
                println!("{}", index_summary(&status));
            }
            if let Some(error) = &status.error {
                eprintln!("cones: indexing failed: {error}");
            }
            Ok(match status.phase {
                cones::history_api::Phase::Done => 0,
                cones::history_api::Phase::Failed => 1,
                _ => 2,
            })
        }
        Action::Mcp => {
            // The control tools run this binary against the same configuration and state.
            let control = cones::history_mcp::Control {
                exe: std::env::current_exe().context("locating the cones executable")?,
                global: vec![
                    "--config".into(),
                    jobs_path.clone().into(),
                    "--state-dir".into(),
                    state.clone().into(),
                ],
            };
            let mut service = cones::history_api::Service::discover(&claude, state, cwd);
            cones::history_mcp::serve_with(
                &mut service,
                Some(&control),
                std::io::stdin().lock(),
                std::io::stdout().lock(),
            )?;
            Ok(0)
        }
        Action::Worker { .. } => unreachable!(),
    }
}

/// The folder a coordination command acts on. It must already exist: these commands act on a
/// folder agents are working in, never on one they would create.
fn folder(
    state: &std::path::Path,
    claude: &std::path::Path,
    jobs: &std::path::Path,
    dir: Option<PathBuf>,
    cwd: &std::path::Path,
) -> Result<cones::coordinator::Folder> {
    cones::cost::init(state, false);
    Ok(cones::coordinator::Folder {
        state: state.to_path_buf(),
        claude: claude.to_path_buf(),
        jobs: jobs.to_path_buf(),
        path: cones::expand_path(&dir.unwrap_or_else(|| PathBuf::from(".")), cwd)?
            .canonicalize()
            .context("coordinator directory")?,
    })
}

/// The commands `cones comms` and `cones coordinator` both answer to, on one folder's state.
fn comms(folder: &cones::coordinator::Folder, task: CommsTask) -> Result<i32> {
    match task {
        CommsTask::Wait { ids, timeout } => {
            match cones::coordinator::wait(folder, &ids, timeout) {
                Ok(Some(woken)) => print!("{woken}"),
                Ok(None) => {
                    println!("timeout");
                    return Ok(2);
                }
                // A watch that lost the lease to another watch gets its own code, because that
                // is the refusal a caller may retry: re-arming the moment a wait returns can
                // race the predecessor out of the folder. A peer's claim never clears that way.
                Err(e) if e.is::<cones::coordinator::Armed>() => {
                    eprintln!("cones: {e:#}");
                    return Ok(3);
                }
                Err(e) => return Err(e),
            }
        }
        CommsTask::Mail { ack } => print!("{}", cones::coordinator::mail(folder, ack)?),
        CommsTask::Send { id, text, greet } => {
            print!("{}", cones::coordinator::send(folder, &id, &text, greet)?)
        }
    }
    Ok(0)
}

/// Launchers such as fzf hand children the `/dev/tty` clone device. Bun-based harnesses
/// cannot kqueue that device (EINVAL), so point stdio at the real terminal node instead.
fn attach_real_tty(command: &mut Command) {
    let Ok(out) = Command::new("ps")
        .args(["-o", "tty=", "-p", &std::process::id().to_string()])
        .output()
    else {
        return;
    };
    let name = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if !name.starts_with("tty") {
        return;
    }
    let open = || {
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(format!("/dev/{name}"))
    };
    if let (Ok(i), Ok(o)) = (open(), open()) {
        command.stdin(i).stdout(o);
    }
    // A piped stderr belongs to a caller that wants the error text, such as the dashboard.
    if std::io::IsTerminal::is_terminal(&std::io::stderr())
        && let Ok(e) = open()
    {
        command.stderr(e);
    }
}

/// The command as a line to paste, folder and set variables included. Variables the
/// command clears are left out: a pasted line inherits whatever the shell already has.
fn shell_command(cwd: &std::ffi::OsStr, command: &Command) -> String {
    let env: String = command
        .get_envs()
        .filter_map(|(k, v)| Some(format!("{}={} ", k.to_string_lossy(), quote(v?))))
        .collect();
    format!(
        "cd {} && {env}{} {}",
        quote(cwd),
        quote(command.get_program()),
        command.get_args().map(quote).collect::<Vec<_>>().join(" ")
    )
}

fn quote(s: &std::ffi::OsStr) -> String {
    format!("'{}'", s.to_string_lossy().replace('\'', "'\\''"))
}

fn listed_id(rows: &[cones::fleet::Session], id: &str) -> Result<String> {
    full_id(
        rows.iter().map(|s| s.session_id.clone()),
        cones::t3::canonical(rows, id)?,
    )
}

/// A live session's full id from `--parent`'s value: a full id, or `self` for the session
/// running this command.
fn live_parent(rows: &[cones::fleet::Session], parent: &str) -> Result<String> {
    if parent == "self" {
        return Ok(cones::coordinator::own_session(rows)
            .context("--parent self: no listed session runs this command")?
            .session_id
            .clone());
    }
    let id = listed_id(rows, parent)?;
    ensure!(
        rows.iter().any(|s| s.session_id == id),
        "--parent {parent}: no live session; `cones ls` lists them"
    );
    Ok(id)
}

fn local_time(at: Option<chrono::DateTime<chrono::Utc>>) -> String {
    at.map_or_else(
        || "-".into(),
        |t| {
            t.with_timezone(&chrono::Local)
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
        },
    )
}

/// How wide to draw `ls` for a reader, or `None` when a script takes the rows. Output with no
/// terminal still has a reader when stdout and stderr are one place, as in a Claude Code `!`
/// command: a pipe, a redirect or a capture of stdout alone separates them.
fn table_width() -> Option<usize> {
    use std::os::unix::fs::MetadataExt;
    if std::io::stdout().is_terminal() {
        // A terminal nobody sized reports zero columns.
        let size = crossterm::terminal::size().ok().filter(|(w, _)| *w > 0);
        return Some(size.map_or(80, |(w, _)| w.into()));
    }
    let place = |fd: std::os::fd::BorrowedFd| {
        let file = std::fs::File::from(fd.try_clone_to_owned().ok()?);
        let m = file.metadata().ok()?;
        (m.ino() != 0).then(|| (m.dev(), m.ino()))
    };
    use std::os::fd::AsFd;
    let out = place(std::io::stdout().as_fd())?;
    // What an 80-column terminal leaves inside Claude Code's margin.
    (Some(out) == place(std::io::stderr().as_fd())).then_some(75)
}

/// Print what a host's command said and pass on its exit code.
fn relay(said: &cones::remote::Said) -> i32 {
    print!("{}", said.stdout);
    eprint!("{}", said.stderr);
    said.code
}

type Away<'a> = Vec<(&'a config::Host, Vec<String>)>;

/// The targets on this machine, and those on each host by the ids it knows.
fn by_host(hosts: &[config::Host], ids: Vec<String>) -> (Vec<String>, Away<'_>) {
    let (mut here, mut away) = (Vec::new(), Away::new());
    for id in ids {
        match cones::remote::split(hosts, &id) {
            None => here.push(id),
            Some((host, id)) => match away.iter_mut().find(|(h, _)| h.name == host.name) {
                Some((_, ids)) => ids.push(id.to_owned()),
                None => away.push((host, vec![id.to_owned()])),
            },
        }
    }
    (here, away)
}

/// One request to each host at once, for all its ids. Exits 1 if any failed.
fn on_hosts(
    away: &Away,
    one: impl Fn(&config::Host, &[&str]) -> Result<cones::remote::Said> + Sync,
) -> i32 {
    let done: Vec<_> = std::thread::scope(|scope| {
        let running: Vec<_> = away
            .iter()
            .map(|(host, ids)| {
                let one = &one;
                scope.spawn(move || {
                    let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
                    one(host, &ids)
                })
            })
            .collect();
        running.into_iter().map(|h| h.join()).collect()
    });
    let mut code = 0;
    for result in done {
        code |= match result {
            Ok(Ok(said)) => (relay(&said) != 0) as i32,
            Ok(Err(e)) => {
                eprintln!("cones: {e:#}");
                1
            }
            Err(_) => 1,
        };
    }
    code
}

/// The session ids given to a command that works on this machine alone, with the command's
/// name, to refuse the ones on other machines before anything here is looked up.
fn session_ids(command: &Action) -> Vec<(&'static str, Vec<&str>)> {
    let comms = |task: &CommsTask| match task {
        CommsTask::Send { .. } => "comms send",
        CommsTask::Wait { .. } => "comms wait",
        CommsTask::Mail { .. } => "comms mail",
    };
    fn comms_ids(task: &CommsTask) -> Vec<&str> {
        match task {
            CommsTask::Send { id, .. } => vec![id],
            CommsTask::Wait { ids, .. } => ids.iter().map(String::as_str).collect(),
            CommsTask::Mail { .. } => vec![],
        }
    }
    match command {
        Action::Launch { parent, .. } => vec![(
            "launch --parent",
            parent.iter().map(String::as_str).collect(),
        )],
        Action::Adopt { id, parent, .. } => vec![("adopt", vec![id, parent])],
        Action::Place { id, .. } => vec![("place", id.iter().map(String::as_str).collect())],
        Action::Logs { id, .. } => vec![("show", vec![id])],
        Action::Comms { task, .. }
        | Action::Coordinator {
            task: CoordinatorTask::Comms(task),
            ..
        } => vec![(comms(task), comms_ids(task))],
        Action::Folder { task } => match task {
            FolderTask::Send { to, .. } => vec![("folder send", to.split(',').collect())],
            FolderTask::Wait { ids, .. } => {
                vec![("folder wait", ids.iter().map(String::as_str).collect())]
            }
            FolderTask::Stop { ids } => {
                vec![("folder stop", ids.iter().map(String::as_str).collect())]
            }
            FolderTask::Ask { id, .. } => vec![("folder ask", vec![id])],
            FolderTask::Fork { id, .. } => vec![("folder fork", vec![id])],
            _ => vec![],
        },
        _ => vec![],
    }
}

/// A remote row as `ls` lists it, with its start and what its last column says.
fn remote_row(
    host: &str,
    roster: &cones::remote::Roster,
    row: &cones::remote::Row,
) -> (Listed, Option<chrono::DateTime<chrono::Utc>>, String) {
    let started = &row.value["started"];
    let session = row.session.as_ref();
    let text = |v: &serde_json::Value| v.as_str().map(|s| s.replace(char::is_control, " "));
    let job = text(&row.value["run"]["job"])
        .or_else(|| text(&started["job"]))
        .or_else(|| session.is_none().then(|| "run".into()));
    let dir = session
        .map(|s| s.cwd.clone())
        .or_else(|| started["cwd"].as_str().map(PathBuf::from));
    let at = session
        .and_then(|s| s.started)
        .or_else(|| started["fired_at"].as_str().and_then(|t| t.parse().ok()));
    let listed = Listed {
        host: Some(host.to_owned()),
        folder: dir.map_or_else(
            || format!("{host}:-"),
            |dir| roster.folder(host, &dir).replace(char::is_control, " "),
        ),
        state: row.status.replace(char::is_control, " "),
        title: match (job, session.map(list_title)) {
            (Some(job), _) => format!("◆ {job}"),
            (None, title) => title.unwrap_or_else(|| "-".into()),
        },
        age: at.map_or_else(|| "-".into(), cones::fleet::age),
        harness: session
            .map(|s| s.harness.clone())
            .or_else(|| text(&started["harness"]))
            .unwrap_or_else(|| "-".into()),
        cost: session.map_or_else(
            || "-".into(),
            |s| cones::cost::display(s.cost_usd, s.cost_info.as_ref()),
        ),
        id: row.id.clone(),
    };
    let last = match session {
        Some(s) => list_detail(s),
        None => text(&row.value["terminal"]["reason"]).unwrap_or_else(|| "-".into()),
    };
    (listed, at, last)
}

fn list_title(s: &cones::fleet::Session) -> String {
    let title = s.title.as_deref().unwrap_or("-");
    if s.is_t3() {
        format!("[T3] {title} ({})", s.model.as_deref().unwrap_or("-"))
    } else {
        title.into()
    }
}

fn list_detail(s: &cones::fleet::Session) -> String {
    if s.is_t3() {
        list_title(s).replace(char::is_control, " ")
    } else {
        cones::fleet::tokens(s)
    }
}

/// One row of the table `ls` draws for a reader.
struct Listed {
    /// A remote row's machine, listed after every local folder.
    host: Option<String>,
    folder: String,
    state: String,
    title: String,
    age: String,
    harness: String,
    cost: String,
    id: String,
}

/// Rows under their folders, ids whole because every command refuses a shortened one. The title
/// takes the room left, and the harness then the age go when there is little.
fn listed_table(rows: Vec<Listed>, width: usize) -> String {
    const TITLE: usize = 5;
    if rows.is_empty() {
        return "no sessions\n".into();
    }
    let cells = |r: Listed| {
        // A title is the harness's text: one line, no escapes.
        let title = r.title.replace(char::is_control, " ");
        [r.state, title, r.age, r.harness, r.cost, r.id]
    };
    let mut folders: std::collections::BTreeMap<(Option<String>, String), Vec<[String; 6]>> =
        Default::default();
    for mut row in rows {
        let folder = (row.host.take(), std::mem::take(&mut row.folder));
        folders.entry(folder).or_default().push(cells(row));
    }
    let head = ["state", "title", "age", "harness", "cost", "id"].map(str::to_owned);
    let cell_width = |s: &str| ratatui::text::Span::raw(s).width();
    let mut widths = head.each_ref().map(|h| cell_width(h));
    for row in folders.values().flatten() {
        for (w, cell) in widths.iter_mut().zip(row) {
            *w = (*w).max(cell_width(cell));
        }
    }
    // Every column but the title, each with two spaces before it, and the title's own two.
    let fixed = |cut: &[usize]| {
        (0..6)
            .filter(|i| *i != 1 && !cut.contains(i))
            .map(|i| widths[i] + 2)
            .sum::<usize>()
            + 2
    };
    let cut = [&[][..], &[3], &[3, 2]]
        .into_iter()
        .find(|cut| fixed(cut) + widths[1].min(24) <= width)
        .unwrap_or(&[3, 2]);
    widths[1] = widths[1].min(width.saturating_sub(fixed(cut)).max(TITLE));
    let line = |row: &[String; 6]| {
        let mut out = String::new();
        for (i, cell) in row.iter().enumerate().filter(|(i, _)| !cut.contains(i)) {
            let mut text = String::new();
            let mut used = 0;
            let whole = cell_width(cell) <= widths[i];
            for c in cell.chars() {
                let w = cell_width(c.encode_utf8(&mut [0; 4]));
                if !whole && used + w + 1 > widths[i] {
                    text.push('…');
                    used += 1;
                    break;
                }
                text.push(c);
                used += w;
            }
            out += "  ";
            out += &text;
            out.extend(std::iter::repeat_n(' ', widths[i].saturating_sub(used)));
        }
        out.truncate(out.trim_end().len());
        out + "\n"
    };
    let mut out = line(&head);
    for ((_, folder), rows) in &folders {
        out += &format!("{folder}\n");
        for row in rows {
            out += &line(row);
        }
    }
    out
}

/// The targets as given, or with a lone `-` the first tab-separated field of each stdin line, so
/// `cones ls` rows pipe straight in. Repeats are dropped.
fn targets(args: Vec<String>) -> Result<Vec<String>> {
    let mut list = if args == ["-"] {
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text)?;
        text.lines()
            .filter_map(|line| line.split('\t').next())
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty())
            .collect()
    } else {
        args
    };
    ensure!(!list.is_empty(), "no ids on stdin; nothing was done");
    let mut seen = std::collections::HashSet::new();
    list.retain(|t| seen.insert(t.clone()));
    Ok(list)
}

/// Run `one` on every target at once, then print each outcome in the order given, as it prints
/// alone. Exits 1 if any failed.
fn each(targets: &[String], one: impl Fn(&str) -> Result<String> + Sync) -> i32 {
    let mut code = 0;
    // ponytail: 16 at a time bounds the native CLIs spawned together.
    for chunk in targets.chunks(16) {
        let done: Vec<Result<String>> = std::thread::scope(|scope| {
            let running: Vec<_> = chunk.iter().map(|t| scope.spawn(|| one(t))).collect();
            running
                .into_iter()
                .map(|h| {
                    h.join()
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("panicked")))
                })
                .collect()
        });
        for (target, result) in chunk.iter().zip(done) {
            match result {
                Ok(line) => print!("{line}"),
                Err(e) => {
                    // Alone, the error names its target as it always did.
                    let _ = match targets.len() {
                        1 => writeln!(std::io::stderr(), "cones: {e:#}"),
                        _ => writeln!(std::io::stderr(), "cones: {target}: {e:#}"),
                    };
                    code = 1;
                }
            }
        }
    }
    code
}

fn full_id(ids: impl Iterator<Item = String>, id: &str) -> Result<String> {
    let ids: Vec<String> = ids.collect();
    if !ids.iter().any(|s| s == id) {
        cones::show::refuse_prefix(id, ids.iter().map(String::as_str))?;
    }
    Ok(id.to_owned())
}
