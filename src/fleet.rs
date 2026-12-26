//! Fleet discovery from harness-owned registries and transcripts. Missing reports
//! remain absent; state and usage are never estimated. See docs/harness.md.
use crate::cost::{Adapter, Reader, Reading, Response};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    fs,
    io::{BufRead, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    rc::Rc,
    sync::Mutex,
};

/// A session's normalized state; see docs/harness.md. Rows built from runs carry the ledger's
/// status, and a word no harness rule maps passes through verbatim as `Other`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum State {
    /// A launch cones placed before the harness reported it.
    Started,
    Active,
    Idle,
    /// Asking for input.
    Blocked,
    /// The turn ended with a background shell still running.
    Shell,
    Done,
    Failed,
    Stopped,
    /// The harness reported nothing: `-`.
    #[default]
    Unknown,
    Other(String),
}

impl State {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Started => "started",
            Self::Active => "active",
            Self::Idle => "idle",
            Self::Blocked => "blocked",
            Self::Shell => "shell",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
            Self::Unknown => "-",
            Self::Other(word) => word,
        }
    }

    /// The agent is gone, so it no longer keeps its job run listed. The harness may still
    /// keep the record, as Claude keeps a background job's until `claude rm`.
    pub fn left(&self) -> bool {
        matches!(self.as_str(), "exited" | "done" | "stopped")
    }
}

impl From<&str> for State {
    fn from(word: &str) -> Self {
        match word {
            "started" => Self::Started,
            "active" => Self::Active,
            "idle" => Self::Idle,
            "blocked" => Self::Blocked,
            "shell" => Self::Shell,
            "done" => Self::Done,
            "failed" => Self::Failed,
            "stopped" => Self::Stopped,
            "-" | "" => Self::Unknown,
            other => Self::Other(other.to_owned()),
        }
    }
}

impl From<String> for State {
    fn from(word: String) -> Self {
        word.as_str().into()
    }
}

impl From<State> for String {
    fn from(state: State) -> Self {
        state.as_str().to_owned()
    }
}

#[cfg(test)]
impl PartialEq<&str> for State {
    fn eq(&self, word: &&str) -> bool {
        self.as_str() == *word
    }
}

impl std::fmt::Display for State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Session {
    /// The row's identity, which the harness definition's launch identity decides; see `identify`.
    pub session_id: String,
    /// The conversation a `client_pid` client reports now, when it differs from the row key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_id: Option<String>,
    /// Local attribution only. Never send a worker PID to control or to another client.
    #[serde(skip)]
    pub t3_identity: Option<crate::t3::Identity>,
    #[serde(default = "claude")]
    pub harness: String,
    /// Native kind: Claude `bg`/`interactive`, or Codex `daemon`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// The launch folder: grouping, transcript lookup and resume read it. What the row shows as
    /// its folder, branch and worktree mark comes from `dir()`.
    pub cwd: PathBuf,
    /// Where the session works now, when it moved out of its launch `cwd`: EnterWorktree, or a
    /// plain `cd`, which the worktree mark tells apart by asking git.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moved_to: Option<PathBuf>,
    /// Normalized harness state; see `state` and docs/harness.md.
    pub state: State,
    /// First reported timestamp; rows sort by it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started: Option<DateTime<Utc>>,
    /// The `timestamp` of the last transcript line that carries one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_activity: Option<DateTime<Utc>>,
    /// Model id reported by the harness, verbatim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// A model change the harness reports as applying from the next turn, verbatim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_in: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_out: Option<u64>,
    /// Latest reported prompt size, including cache reads and creation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
    /// Reported window size. Claude requires a saved statusLine payload; see docs/harness.md.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_info: Option<crate::cost::Info>,
    /// Reasoning effort as the harness reports it, verbatim; see docs/harness.md.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// Whether the session runs without permission prompts, from the mode the harness reports
    /// or else its declared skip flag on the live command line; see docs/harness.md.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bypass: Option<bool>,
    /// Kernel-reported process usage, read once per refresh; excluded from JSON output.
    #[serde(skip)]
    pub usage: Option<Usage>,
    /// The kind of each background task the harness reports running, such as a shell or a
    /// monitor, in its own words; `None` when it reports none at all. See docs/harness.md.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tasks: Option<Vec<String>>,
    /// Who serves and bills the session: a cloud such as `bedrock` or `vertex`, the provider
    /// the harness names, or the signed-in account's plan, such as `max`. See docs/harness.md.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<String>,
    /// Matched by pid and folder against the coordinator's own claim, never by title.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub coordinator: bool,
    /// Run by `claude remote-control` for a phone or claude.ai: a client with no terminal.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub remote_control: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forked_from: Option<String>,
    /// The parent's harness when it differs: a cross-harness fork seeded from another transcript.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forked_from_harness: Option<String>,
    /// The listed session that started this one with `cones launch`, by the id it is listed
    /// under, while `launched_under_parent` puts the launch beneath it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launched_by: Option<String>,
    /// Timestamped activity for sparklines; excluded from JSON output.
    #[serde(skip)]
    pub activity: Vec<Activity>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Activity {
    pub at: DateTime<Utc>,
    pub messages: u64,
    pub tools: u64,
    pub tokens_out: u64,
}

impl Activity {
    pub fn at(at: DateTime<Utc>) -> Self {
        Self {
            at,
            ..Self::default()
        }
    }
}

/// Clock-aligned buckets, oldest first, so reloads do not shift their boundaries.
/// Future timestamps count in the newest bucket.
pub fn buckets(
    activity: &[Activity],
    spark: &crate::config::Activity,
    now: DateTime<Utc>,
) -> Vec<u64> {
    let secs = spark.bucket_seconds().unwrap_or(60) as i64;
    let edge = now.timestamp() - now.timestamp().rem_euclid(secs) + secs - 1;
    let mut out = vec![0; spark.bars];
    for a in activity {
        let ago = (edge - a.at.timestamp()).max(0);
        let i = (ago / secs) as usize;
        if i >= spark.bars {
            continue;
        }
        out[spark.bars - 1 - i] += match spark.metric.as_str() {
            "messages" => a.messages,
            "tools" => a.tools,
            "tokens" => a.tokens_out,
            _ => 1,
        };
    }
    out
}

pub fn sparklines(
    sessions: &[Session],
    spark: &crate::config::Activity,
    now: DateTime<Utc>,
) -> HashMap<String, String> {
    let all: Vec<(&Session, Vec<u64>)> = sessions
        .iter()
        .map(|s| (s, buckets(&s.activity, spark, now)))
        .collect();
    let fleet = all
        .iter()
        .flat_map(|(_, b)| b.iter().copied())
        .max()
        .unwrap_or(0);
    all.iter()
        .map(|(s, b)| {
            let (values, bound): (Vec<f64>, f64) = match spark.bound.as_str() {
                "row" => (
                    b.iter().map(|v| *v as f64).collect(),
                    b.iter().copied().max().unwrap_or(0) as f64,
                ),
                "log" => (
                    b.iter().map(|v| (*v as f64).ln_1p()).collect(),
                    (fleet as f64).ln_1p(),
                ),
                "fleet" => (b.iter().map(|v| *v as f64).collect(), fleet as f64),
                _ => (
                    b.iter().map(|v| *v as f64).collect(),
                    spark.fixed_bound().unwrap_or(1.0),
                ),
            };
            (s.session_id.clone(), bars(&values, bound))
        })
        .collect()
}

/// Use ▇ for full bars because █ touches the row above.
pub fn bars(values: &[f64], bound: f64) -> String {
    const BARS: [char; 7] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇'];
    values
        .iter()
        .map(|v| {
            if *v <= 0.0 || bound <= 0.0 {
                BARS[0]
            } else {
                BARS[((v / bound).min(1.0) * 6.999) as usize]
            }
        })
        .collect()
}

impl Session {
    pub fn is_t3(&self) -> bool {
        self.kind.as_deref() == Some("t3")
    }
    pub(crate) fn caller_pid(&self) -> Option<u32> {
        self.pid.or_else(|| self.t3_identity.as_ref()?.worker)
    }

    /// A place saved under the native ID before T3 discovery still applies.
    pub fn place_parent(&self) -> Option<&str> {
        if self.is_t3() {
            self.native_id.as_deref()
        } else {
            self.forked_from.as_deref()
        }
    }

    /// Launch relationships follow a T3 conversation across provider changes.
    pub(crate) fn relation_id(&self) -> &str {
        if self.is_t3() {
            &self.session_id
        } else {
            self.native()
        }
    }

    pub(crate) fn matches_t3(&self, id: &str) -> bool {
        self.is_t3()
            && (self.native() == id
                || self
                    .t3_identity
                    .as_ref()
                    .is_some_and(|t| t.aliases.iter().any(|a| a == id)))
    }

    /// The conversation id the harness reported: what history, forks and transcripts name.
    pub fn native(&self) -> &str {
        self.native_id.as_deref().unwrap_or(&self.session_id)
    }

    /// The harness the `forked_from` id belongs to.
    pub fn parent_harness(&self) -> &str {
        self.forked_from_harness.as_deref().unwrap_or(&self.harness)
    }

    /// The folder the session works in now, which a worktree or `cd` moves away from `cwd`.
    pub fn dir(&self) -> &Path {
        self.moved_to.as_deref().unwrap_or(&self.cwd)
    }

    /// Only Claude background sessions and Codex daemon threads are joinable.
    pub fn own_terminal(&self) -> bool {
        if self.is_t3() {
            return true;
        }
        crate::harness::by_name(&self.harness).is_none_or(|spec| {
            spec.session(self.kind.as_deref()).join == crate::harness::spec::Join::Unavailable
        })
    }
}
fn claude() -> String {
    "claude".into()
}

/// A `client_pid` harness's row is its process. The conversation the client reports is an
/// attribute: pi names none before its first reply, and `/new`, `/resume`, an in-app fork or a
/// second client in the folder change or withdraw it while the process runs on. Keying the row
/// by it would remove and re-add one live client, so the reported id moves to `native_id`.
pub fn identify(s: &mut Session) {
    let Some(pid) = s.pid else {
        return;
    };
    let by_process = crate::harness::by_name(&s.harness)
        .and_then(|spec| spec.launch.as_ref())
        .is_some_and(|launch| launch.identity == crate::harness::spec::LaunchIdentity::ClientPid);
    let key = format!("{}-{pid}", s.harness);
    if !by_process || s.session_id == key {
        return;
    }
    let reported = std::mem::replace(&mut s.session_id, key);
    // A launch placeholder names the launch, not a conversation.
    s.native_id = (!reported.contains(":start:")).then_some(reported);
}

/// Claude's home directory name under the user's home, which also says where a process with
/// no override of its own keeps every harness home beside it.
pub const CLAUDE_DIR: &str = ".claude";

pub fn claude_dir() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os(
        &crate::harness::spec(crate::config::HarnessKind::Claude)
            .home
            .env,
    )
    .filter(|d| !d.is_empty())
    {
        return Ok(PathBuf::from(dir));
    }
    Ok(dirs::home_dir()
        .context("missing home directory")?
        .join(CLAUDE_DIR))
}

/// Live registry sessions, oldest first. Skip malformed entries and mismatched pid/start pairs.
pub fn sessions(claude: &Path) -> Result<Vec<Session>> {
    let mut out = Vec::new();
    // Job records first: one read after the registry could have ended a turn of a process
    // the registry did not list yet, and would list it without that process.
    let jobs = jobs(claude);
    let Ok(entries) = fs::read_dir(
        claude.join(
            crate::harness::spec(crate::config::HarnessKind::Claude)
                .discovery
                .registry
                .as_ref()
                .expect("Claude registry"),
        ),
    ) else {
        return Ok(out);
    };
    let values: Vec<Value> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .filter_map(|p| fs::read(p).ok())
        .filter_map(|b| serde_json::from_slice(&b).ok())
        .collect();
    let starts = process_starts(values.iter().filter_map(|v| v["pid"].as_u64()))?;
    out.extend(
        values
            .iter()
            .filter_map(|v| session(claude, v, &starts, true)),
    );
    let live: HashSet<&str> = out.iter().map(|s| s.session_id.as_str()).collect();
    out.extend(settled_from(claude, jobs, &live, true));
    if out.iter().any(|s| s.plan.as_deref() == Some(ANTHROPIC)) {
        let plan = account_plan(claude);
        for s in out
            .iter_mut()
            .filter(|s| s.plan.as_deref() == Some(ANTHROPIC))
        {
            s.plan = Some(plan.clone());
        }
    }
    sort(&mut out);
    Ok(out)
}

const ANTHROPIC: &str = "anthropic";

/// The endpoint that served a Claude reply, from its id: Bedrock and Vertex mark the ids of
/// the responses they serve, and Anthropic's own are plain `msg_` ids.
fn endpoint(id: &str) -> &'static str {
    match id.split('_').nth(1) {
        Some("bdrk") => "bedrock",
        Some("vrtx") => "vertex",
        _ => ANTHROPIC,
    }
}

/// The plan of the account Claude is signed in to: `oauthAccount.planDisplayName`, the name
/// Claude itself shows, such as `ultra`, else `organizationType` without its `claude_` prefix,
/// which names the tier family (`max` for every Max tier), or `api` when no account is signed in. Claude keeps
/// `.claude.json` inside a custom config folder, else beside the default one, and the default
/// folder can hold a leftover one naming no account, so the first that names one is read.
// ponytail: account-wide; a session started with ANTHROPIC_API_KEY under a signed-in account shows the account's plan.
fn account_plan(claude: &Path) -> String {
    [
        claude.join(".claude.json"),
        claude.with_file_name(".claude.json"),
    ]
    .into_iter()
    .filter_map(|p| serde_json::from_slice::<Value>(&fs::read(p).ok()?).ok())
    .find_map(|config| {
        let account = &config["oauthAccount"];
        if let Some(name) = account["planDisplayName"]
            .as_str()
            .filter(|n| !n.is_empty())
        {
            return Some(name.to_lowercase());
        }
        let kind = account["organizationType"].as_str()?;
        Some(kind.strip_prefix("claude_").unwrap_or(kind).to_owned())
    })
    .unwrap_or_else(|| "api".into())
}

/// A provider id as the plan column shows it: the cloud for a cloud-hosted one, else verbatim.
pub fn provider_plan(provider: &str) -> String {
    match provider {
        "amazon-bedrock" => "bedrock".into(),
        p if p.starts_with("google-vertex") => "vertex".into(),
        p => p.into(),
    }
}

/// Whether a folder holds a path: the same place, or somewhere under it. Both sides are
/// canonicalized, so /var and /private/var compare equal on macOS and a worktree reached
/// through a symlink still belongs to its project. A path that cannot be resolved stays as given.
pub fn contains(folder: &Path, path: &Path) -> bool {
    let real = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let (folder, path) = (real(folder), real(path));
    path == folder || path.starts_with(&folder)
}

/// The locale every `ps` read here runs under: English month names, and a command line's
/// bytes as they are. Under `C`, `ps` escapes a non-ASCII byte as `M-b`, so the table and the
/// environment read under the user's locale spelled one prompt two ways, and a run whose
/// prompt held an em dash looked like a pid whose command line changed and was dropped.
const PS_LOCALE: &str = "C.UTF-8";

/// The whole process table, which is how Codex and pi clients are discovered at all.
///
/// An unreadable table is an error, never an empty one: an empty table means the harness has
/// no client running, so swallowing the failure drops every native row for that read and the
/// rows flicker back on the next one. `ps` is a parameter so a test can point it at one that
/// cannot run.
pub fn process_table(ps: &str) -> Result<String> {
    let out = crate::observe::spawn(
        crate::observe::op::PROCESS_TABLE,
        Command::new(ps)
            .env("TZ", "UTC")
            // lstart is locale text: under a non-English LANG ps prints its own month names,
            // which never match the start a harness recorded, so every live session is dropped.
            .env("LC_ALL", PS_LOCALE)
            .args(["-axww", "-o", "pid=,ppid=,%cpu=,rss=,lstart=,command="])
            .stdin(Stdio::null()),
    )
    .with_context(|| format!("reading the process table with {ps}"))?;
    // Listing every process has no empty case, so a nonzero exit is a failure like any other.
    ensure!(
        out.status.success(),
        "{ps} could not list the process table: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The process table this pass holds, acquired once however many adapters ask for it.
///
/// A refresh runs on its own thread, so the pass is that thread and the table lives no longer
/// than the refresh that read it. A failure is shared too: four adapters retrying an
/// unreadable table within one pass is the retry storm, not a recovery.
pub fn pass_table(ps: &str) -> Result<Rc<String>> {
    /// The pass it was read in, the `ps` it was read with, and the table or why not.
    type Held = Option<(u64, String, std::result::Result<Rc<String>, String>)>;
    thread_local! {
        static HELD: RefCell<Held> = const { RefCell::new(None) };
    }
    HELD.with(|held| {
        let mut held = held.borrow_mut();
        let pass = crate::observe::pass();
        if let Some((at, for_ps, value)) = held.as_ref()
            && *at == pass
            && for_ps == ps
        {
            crate::observe::shared(crate::observe::op::PROCESS_TABLE);
            return value.clone().map_err(|e| anyhow::anyhow!(e));
        }
        let read = process_table(ps).map(Rc::new).map_err(|e| format!("{e:#}"));
        *held = Some((pass, ps.to_owned(), read.clone()));
        read.map_err(|e| anyhow::anyhow!(e))
    })
}

/// pid to argv from a table this pass already holds, so naming a client's home costs no
/// second `ps`. An unreadable table leaves the map empty, which keeps every pid.
fn pass_argv<T>(ps: &str, read: impl Fn(String, DateTime<Utc>) -> T) -> HashMap<u32, T> {
    let Ok(table) = pass_table(ps) else {
        return HashMap::new();
    };
    process_lines(&table)
        .into_iter()
        // `lstart` is padded, so the command starts after spaces the `-E` read does not print.
        .map(|line| {
            (
                line.pid,
                read(line.command.trim_start().to_owned(), line.started),
            )
        })
        .collect()
}

/// How long a hidden environment keeps a pid out. The `/usr/bin/python3` shim is a platform
/// binary for its first moments, so a fixture behind it read as a row whenever both reads landed
/// before it re-executed the real interpreter.
// ponytail: fixed bound; a real client on a platform binary shows this late, none is known.
const HIDDEN_ENVIRONMENT_WAIT: chrono::TimeDelta = chrono::TimeDelta::seconds(10);

/// The pids among `pids` running against `home`. Process discovery names a harness by its
/// program alone, so each client is listed in the pass over the home it runs against, where
/// its state, model and activity are recorded. A client of a home this fleet does not read,
/// such as a capture fixture's, is in no pass: it would arrive as a row with a command line
/// and nothing else. A client whose environment cannot be read, as pi's cannot once it has
/// retitled itself, is in every home's pass: the home holding its records attributes it, and
/// `all_observed` keeps that row over the bare ones.
///
/// The environment is read only for listed pids this process has not read before, because the
/// whole table with environments is several times larger and every refresh would read it. macOS prints no environment for a
/// platform binary or another user's process: a hidden environment keeps the pid once it has
/// run for [`HIDDEN_ENVIRONMENT_WAIT`], because it must never empty the fleet, and so does an
/// environment read that failed outright. A pid that went between the reads, whose command line
/// changed, or whose hidden environment is younger than that is left out of this pass: a test
/// fixture started through the `/usr/bin/python3` shim is a platform binary until it execs the
/// real interpreter, and it showed as a row for one refresh.
///
/// This still finds the machine's real clients, so a test that asserts a whole row set must
/// exclude ids it did not create: a live harness process fails such a test for reasons that have
/// nothing to do with the change under test, and no environment override hides it.
pub fn own_home_processes(
    ps: &str,
    kind: crate::config::HarnessKind,
    of: &Path,
    pids: &[u32],
) -> HashSet<u32> {
    if pids.is_empty() {
        return HashSet::new();
    }
    let home = &crate::harness::spec(kind).home;
    let Ok(read) = claude_dir().map(|dir| home.all(&dir)) else {
        return pids.iter().copied().collect();
    };
    let real = crate::harness::spec::real;
    let read: Vec<PathBuf> = read.iter().map(|p| real(p)).collect();
    let of = &real(of);
    // A home outside the set, which only a caller naming its own root passes, is read alone.
    let alone = !read.contains(of);
    // argv comes from the table this pass already read; only the environment needs its own.
    let argv = pass_argv(ps, |cmd, start| (cmd, start));
    // A process keeps the environment it started with, so the home it names is read once per
    // process and command line. A re-exec keeps the pid and start but changes the command line.
    type Known =
        HashMap<(crate::config::HarnessKind, u32, DateTime<Utc>), (String, Option<PathBuf>)>;
    static KNOWN: Mutex<Option<Known>> = Mutex::new(None);
    let mut known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    let known = known.get_or_insert_with(HashMap::new);
    known.retain(|(_, pid, started), (line, _)| {
        argv.get(pid)
            .is_some_and(|(now, at)| now == line && at == started)
    });
    let list = pids
        .iter()
        .filter(|pid| {
            argv.get(pid)
                .is_some_and(|(_, started)| !known.contains_key(&(kind, **pid, *started)))
        })
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let with_environment = environments(ps, &list);
    let uses = |used: &Option<PathBuf>| match used {
        None => true,
        Some(used) => {
            let used = real(used);
            read.contains(&used) && (alone || used == *of)
        }
    };
    pids.iter()
        .copied()
        .filter(|pid| {
            let Some((argv, started)) = argv.get(pid) else {
                return true;
            };
            if let Some((_, used)) = known.get(&(kind, *pid, *started)) {
                return uses(used);
            }
            match with_environment.as_ref().map(|read| read.get(pid)) {
                None => true,
                Some(None) => false,
                Some(Some(full)) if !full.starts_with(argv.as_str()) => false,
                Some(Some(full)) => match environment(full, argv) {
                    None => Utc::now() - *started >= HIDDEN_ENVIRONMENT_WAIT,
                    Some(env) => {
                        let used = home.of_process(env);
                        let own = uses(&used);
                        known.insert((kind, *pid, *started), (argv.clone(), used));
                        own
                    }
                },
            }
        })
        .collect()
}

/// Note the homes live clients of `kinds` run against, so `Home::all` reads them from now on.
/// Only a client under this user's own `HOME` counts, a `homes` pattern names, or, for Codex,
/// holds a rollout open, and only while nothing pins the harness to one home; see
/// `Home::detects`. A process keeps the environment it started with, so each is read once, in
/// one `ps` for every harness: a refresh with no new client spawns nothing.
pub fn detect_homes(ps: &str, kinds: &[crate::config::HarnessKind]) {
    type Seen = HashSet<(crate::config::HarnessKind, u32, DateTime<Utc>)>;
    static SEEN: Mutex<Option<Seen>> = Mutex::new(None);
    static UNNAMED: Mutex<Option<Seen>> = Mutex::new(None);
    let kinds: Vec<_> = kinds
        .iter()
        .map(|&kind| crate::harness::spec(kind))
        .filter(|spec| spec.home.detects())
        .collect();
    if kinds.is_empty() {
        return;
    }
    let (Some(user), Ok(table)) = (dirs::home_dir(), pass_table(ps)) else {
        return;
    };
    let live: Vec<_> = kinds
        .iter()
        .flat_map(|spec| {
            let program = spec.discovery.process.as_deref().unwrap_or(&spec.name);
            let clients = spec.discovery.clients(program, &table);
            clients
                .into_iter()
                .map(|p| ((spec.kind, p.pid, p.started), p.command.trim_start()))
        })
        .collect();
    let present = |key: &_| live.iter().any(|(id, _)| id == key);
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    let seen = seen.get_or_insert_with(HashSet::new);
    seen.retain(|key| !kinds.iter().any(|spec| spec.kind == key.0) || present(key));
    let mut unnamed = UNNAMED.lock().unwrap_or_else(|e| e.into_inner());
    let unnamed = unnamed.get_or_insert_with(HashSet::new);
    unnamed.retain(present);
    let new: Vec<_> = live.iter().filter(|(key, _)| !seen.contains(key)).collect();
    if new.is_empty() && unnamed.is_empty() {
        return;
    }
    let list = new
        .iter()
        .map(|(key, _)| key.1.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let with_environment = environments(ps, &list).unwrap_or_default();
    let fleet = std::env::var("CONES_TEST_FLEET").ok();
    for (key, argv) in new {
        let env = with_environment
            .get(&key.1)
            .and_then(|full| environment(full, argv));
        // A young process may still be the shim that hides its environment, and a pid that
        // changed between the reads says nothing: both are asked again. One hidden for good
        // names no home.
        if env.is_none() && Utc::now() - key.2 < HIDDEN_ENVIRONMENT_WAIT {
            continue;
        }
        seen.insert(*key);
        let home = &crate::harness::spec(key.0).home;
        let named = |env| home.of_peer(env, &user).or_else(|| home.of_pattern(env));
        match env.and_then(named) {
            Some(found) => home.detected(found),
            // A test's stand-in names its fleet, so a dashboard on the same machine skips it.
            None if key.0 == crate::config::HarnessKind::Codex
                && env.and_then(|env| crate::harness::spec::env_value(env, "CONES_TEST_FLEET"))
                    == fleet.as_deref() =>
            {
                unnamed.insert(*key);
            }
            None => {}
        }
    }
    // A Codex run under another HOME that nothing names: the rollout it holds open says which
    // home it writes. It may not have opened one yet, so ask the kernel again each pass.
    unnamed.retain(|key| {
        let Some(found) = crate::codex::open_home(key.1) else {
            return true;
        };
        crate::harness::spec(key.0).home.detected(found);
        false
    });
}

/// `detect_homes` for every harness, for a command that names one session without listing all.
pub fn detect_all_homes(claude: &Path) {
    if claude_dir().is_ok_and(|own| own == claude) {
        detect_homes("/bin/ps", crate::harness::known());
    }
}

/// `ps` prints the environment after the command line with no separator of its own, so the
/// command line read without `-E` is what says where it ends. Reading the environment from the
/// right of the whole line would let a prompt that names a home variable claim another home.
fn environment<'a>(with_environment: &'a str, argv: &str) -> Option<&'a str> {
    with_environment
        .strip_prefix(argv)
        .filter(|e| !e.is_empty())
}

/// How `ps` prints each command line followed by its environment: `-E` on macOS, the BSD `e`
/// modifier in procps, which rejects `-E`.
#[cfg(target_os = "macos")]
const ENVIRONMENT: &str = "-wwE";
#[cfg(not(target_os = "macos"))]
const ENVIRONMENT: &str = "eww";

/// pid to command line and environment for the listed pids, or `None` when `ps` could not run.
/// `ps` exits nonzero when a pid has gone; the others are still printed.
fn environments(ps: &str, list: &str) -> Option<HashMap<u32, String>> {
    commands(ps, list, ENVIRONMENT, crate::observe::op::PROCESS_ENV)
}

fn commands(ps: &str, list: &str, flags: &str, op: &'static str) -> Option<HashMap<u32, String>> {
    if list.is_empty() {
        return Some(HashMap::new());
    }
    let out = crate::observe::spawn(
        op,
        Command::new(ps)
            .env("LC_ALL", PS_LOCALE)
            .args([flags, "-p", list, "-o", "pid=,command="])
            .stdin(Stdio::null()),
    )
    .ok()?;
    let out = String::from_utf8_lossy(&out.stdout);
    Some(
        out.lines()
            .filter_map(|line| {
                let (pid, rest) = line.trim_start().split_once(' ')?;
                Some((pid.parse().ok()?, rest.to_owned()))
            })
            .collect(),
    )
}

/// Shared parser for the OS command above: pid, parent pid, %cpu, resident KiB, UTC lstart,
/// then the complete argv. Column order and timestamp syntax belong to this OS adapter, not
/// harness definitions.
pub struct ProcessLine<'a> {
    pub pid: u32,
    pub ppid: u32,
    pub cpu: f32,
    /// Resident size in bytes.
    pub rss: u64,
    pub started: DateTime<Utc>,
    pub command: &'a str,
}

/// Harness processes this cones process started only to ask a question, such as `--version`,
/// with when each exited. pi titles itself `pi` before it reads its arguments, so a probe is
/// indistinguishable from a session in the table; cones knows its pid because it spawned it.
/// An exited probe stays listed briefly, since a table read while it ran is parsed later.
static PROBES: Mutex<Vec<(u32, Option<std::time::Instant>)>> = Mutex::new(Vec::new());

/// Run a harness probe that discovery never lists as a session.
pub fn probe(command: &mut Command) -> std::io::Result<std::process::Output> {
    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let pid = child.id();
    let probes = || PROBES.lock().unwrap_or_else(|e| e.into_inner());
    probes().push((pid, None));
    let output = child.wait_with_output();
    let now = std::time::Instant::now();
    let mut list = probes();
    list.retain(|(_, exited)| {
        exited.is_none_or(|at| now - at < std::time::Duration::from_secs(10))
    });
    for entry in list.iter_mut().filter(|(p, _)| *p == pid) {
        entry.1 = Some(now);
    }
    output
}

fn probing(pid: u32) -> bool {
    PROBES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|(p, _)| *p == pid)
}

pub fn process_lines(ps: &str) -> Vec<ProcessLine<'_>> {
    matching_processes(ps, |_| true)
}

/// Reject unrelated programs before parsing their timestamps for each harness.
pub(crate) fn matching_processes(ps: &str, accepts: impl Fn(&str) -> bool) -> Vec<ProcessLine<'_>> {
    ps.lines()
        .filter_map(|line| {
            let mut rest = line;
            let mut field = || {
                let (field, after) = rest.trim_start().split_once(' ')?;
                rest = after;
                Some(field)
            };
            let (pid, ppid, cpu, rss) = (field()?, field()?, field()?, field()?);
            let (start, command) = rest.trim_start().split_at_checked(24)?;
            if !accepts(command) {
                return None;
            }
            Some(ProcessLine {
                pid: pid.parse().ok().filter(|pid| !probing(*pid))?,
                ppid: ppid.parse().ok()?,
                cpu: cpu.parse().ok()?,
                rss: rss.parse::<u64>().ok()? * 1024,
                started: chrono::NaiveDateTime::parse_from_str(start, "%a %b %e %H:%M:%S %Y")
                    .ok()?
                    .and_utc(),
                command,
            })
        })
        .collect()
}

/// The largest pid the kernel hands out: macOS's fixed limit, Linux's `PID_MAX_LIMIT`.
#[cfg(target_os = "macos")]
const PID_MAX: u64 = 99_998;
#[cfg(not(target_os = "macos"))]
const PID_MAX: u64 = 4_194_304;

/// Batch process start times in Claude's UTC format to reject reused pids.
///
/// An unreadable process table is an error, never an empty map: every liveness check reads
/// this, so swallowing the failure would report a machine full of sessions as an empty fleet.
/// `ps` exiting nonzero because no listed pid is alive is a real empty table, not a failure.
fn process_starts(pids: impl Iterator<Item = u64>) -> Result<HashMap<u32, String>> {
    starts_from("/bin/ps", pids)
}

/// Start times for named pids, for a caller that has to agree with what the table reports.
pub fn starts(pids: &[u64]) -> Result<HashMap<u32, String>> {
    process_starts(pids.iter().copied())
}

/// `process_starts` against a named `ps`, so a test can point it at one that cannot run.
fn starts_from(ps: &str, pids: impl Iterator<Item = u64>) -> Result<HashMap<u32, String>> {
    // ps rejects the whole list when one pid is above the kernel's maximum; such a pid runs
    // nothing anyway.
    let list = pids
        .filter(|p| *p <= PID_MAX)
        .map(|p| p.to_string())
        .collect::<Vec<_>>()
        .join(",");
    if list.is_empty() {
        return Ok(HashMap::new());
    }
    let out = crate::observe::spawn(
        crate::observe::op::PROCESS_START,
        Command::new(ps)
            .env("TZ", "UTC")
            // lstart is locale text: under a non-English LANG ps prints its own month names,
            // which never match the start a harness recorded, so every live session is dropped.
            .env("LC_ALL", PS_LOCALE)
            .args(["-o", "pid=,lstart=", "-p", &list])
            .stdin(Stdio::null()),
    )
    .with_context(|| format!("reading the process table with {ps}"))?;
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let (pid, start) = l.trim().split_once(' ')?;
            Some((pid.parse().ok()?, start.trim().to_owned()))
        })
        .collect())
}

fn session(
    dir: &Path,
    v: &Value,
    starts: &HashMap<u32, String>,
    read_transcript: bool,
) -> Option<Session> {
    let pid = v["pid"].as_u64()? as u32;
    let id = v["sessionId"].as_str()?;
    // Unclaimed spare workers are registry entries but not user sessions.
    if v["spare"].as_bool() == Some(true) {
        return None;
    }
    let start = starts.get(&pid)?;
    if v["procStart"].as_str().is_some_and(|s| s.trim() != start) {
        return None;
    }
    if !valid_id(id) {
        return None;
    }
    if unused_remote(dir, id, v) {
        return None;
    }
    let job = job_state(dir, v["jobId"].as_str());
    let mut s = build(dir, id, v, &job, Some(pid), read_transcript);
    if let Some(launched) = launch_id(&job).filter(|l| *l != id) {
        s.native_id = Some(std::mem::replace(&mut s.session_id, launched.into()));
    }
    Some(s)
}

/// `claude remote-control` opens a session in its folder before anyone types in it. Claude
/// marks a session it runs that way with `<id>/remote-control/<id>.jsonl` beside the
/// transcripts, empty at first. One that is idle with no conversation in either file is not
/// the user's work yet; anything else, such as a session started from a phone, is.
fn unused_remote(dir: &Path, id: &str, v: &Value) -> bool {
    let project = project_dir(dir, v["cwd"].as_str().unwrap_or(""));
    v["status"] == "idle"
        && fs::metadata(remote_marker(&project, id)).is_ok_and(|m| m.len() == 0)
        && !project.join(format!("{id}.jsonl")).exists()
}

fn remote_marker(project: &Path, id: &str) -> PathBuf {
    project
        .join(id)
        .join("remote-control")
        .join(format!("{id}.jsonl"))
}

/// Whether a conversation was started through `claude remote-control`, as from a phone.
pub(crate) fn from_remote_control(transcript: &Path, id: &str) -> bool {
    transcript
        .parent()
        .is_some_and(|project| remote_marker(project, id).is_file())
}

/// Claude keeps transcripts under projects/<cwd with every non-alphanumeric byte as '-'>.
fn project_dir(dir: &Path, cwd: &str) -> PathBuf {
    crate::harness::spec(crate::config::HarnessKind::Claude)
        .transcript
        .live_path(dir)
        .join(cwd.replace(|c: char| !c.is_ascii_alphanumeric(), "-"))
}

fn launch_id(job: &Value) -> Option<&str> {
    job["sessionId"].as_str().filter(|id| valid_id(id))
}

/// The id names a transcript file, so it is checked before it becomes a path.
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The background tasks a job record lists: one `fan` entry per task, or, from a record
/// without one, only the `inFlight` count.
fn tasks(job: &Value) -> Option<Vec<String>> {
    if let Some(fan) = job["fan"].as_array() {
        return Some(
            fan.iter()
                .map(|t| t["kind"].as_str().unwrap_or("task").to_owned())
                .collect(),
        );
    }
    let count = job["inFlight"]["tasks"].as_u64()?;
    Some(vec!["task".to_owned(); count as usize])
}

/// A background job's own record. The short job id becomes a directory name, so it is checked first.
fn job_state(dir: &Path, short: Option<&str>) -> Value {
    short
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric()))
        .and_then(|s| fs::read(dir.join("jobs").join(s).join("state.json")).ok())
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// Background jobs with no live process. Their registry entries are gone, and
/// `jobs/<jobId>/state.json` keeps its last report until `claude rm` removes the record;
/// killed jobs leave no record. See docs/harness.md.
fn settled(dir: &Path, live: &HashSet<&str>, read_transcript: bool) -> Vec<Session> {
    settled_from(dir, jobs(dir), live, read_transcript)
}

/// Every job record, by short id.
fn jobs(dir: &Path) -> Vec<(String, Value)> {
    let Ok(entries) = fs::read_dir(dir.join("jobs")) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|e| {
            let short = e.file_name().into_string().ok()?;
            let job = job_state(dir, Some(&short));
            Some((short, job))
        })
        .collect()
}

fn settled_from(
    dir: &Path,
    jobs: Vec<(String, Value)>,
    live: &HashSet<&str>,
    read_transcript: bool,
) -> Vec<Session> {
    let mut out = Vec::new();
    for (short, job) in jobs {
        let short = short.as_str();
        let Some(id) = job["sessionId"].as_str().filter(|id| valid_id(id)) else {
            continue;
        };
        if live.contains(id) {
            continue;
        }
        // `claude agents` lists every record, including one a crash left mid-turn, at its
        // last reported state; list the same rows.
        // The fields a registry entry would carry; the launch cwd comes from the job.
        let registry = serde_json::json!({"kind": "bg", "jobId": short});
        out.push(build(dir, id, &registry, &job, None, read_transcript));
    }
    out
}

/// A row from a registry entry `v`, possibly synthesized, and the job record it names.
fn build(
    dir: &Path,
    id: &str,
    v: &Value,
    job: &Value,
    pid: Option<u32>,
    read_transcript: bool,
) -> Session {
    let cwd = PathBuf::from(
        v["cwd"]
            .as_str()
            .or_else(|| job["cwd"].as_str())
            .unwrap_or(""),
    );
    let transcript = project_dir(dir, &cwd.to_string_lossy()).join(format!("{id}.jsonl"));
    let transcript = if transcript.is_file() {
        Some(transcript)
    } else {
        job["linkScanPath"].as_str().map(PathBuf::from)
    };
    let d = if read_transcript {
        transcript.as_deref().map(details).unwrap_or_default()
    } else {
        Details::default()
    };
    let parent = read_transcript
        .then(|| transcript.as_deref().and_then(|t| transcript_parent(t, id)))
        .flatten();
    let remote_control = v["kind"] == "interactive"
        && transcript
            .as_deref()
            .is_some_and(|t| from_remote_control(t, id));
    let (window, cost, effort, reported_dir) = statusline_values(dir, id);
    let (cost_usd, cost_info) = d.report.costs.report(cost);
    // Keep background jobs grouped by launch cwd when they move into a worktree. The job keeps
    // the launch folder; the current one comes from the statusline, or before its first write,
    // the transcript's latest line.
    let launch = job["cwd"]
        .as_str()
        .map(PathBuf::from)
        .unwrap_or(cwd.clone());
    let now = reported_dir.or(d.report.cwd).unwrap_or(cwd);
    Session {
        session_id: id.into(),
        harness: claude(),
        kind: v["kind"].as_str().map(Into::into),
        moved_to: (now != launch).then_some(now),
        t3_identity: None,
        native_id: None,
        cwd: launch,
        state: state(job, v["status"].as_str().unwrap_or("-")),
        started: d.report.started,
        last_activity: d.report.last_activity,
        next_model: None,
        model: d.report.model,
        pid,
        transcript_path: transcript,
        tokens_in: d.report.tokens_in,
        tokens_out: d.report.tokens_out,
        context_tokens: d.report.context,
        context_window: window,
        cost_usd,
        cost_info,
        effort,
        bypass: d
            .report
            .permission_mode
            .as_deref()
            .map(|m| m == "bypassPermissions"),
        usage: None,
        tasks: tasks(job),
        plan: d.report.plan,
        title: claude_title(
            d.report.custom_title.clone(),
            d.report.title.clone(),
            d.report.ai_titles.clone(),
        )
        .or(d.title)
        .or_else(|| {
            // Claude names a job after its short id until it has a title; that is not a name.
            let named = |n: &&str| !n.is_empty() && Some(*n) != v["jobId"].as_str() && *n != id;
            job["name"]
                .as_str()
                .filter(named)
                .or_else(|| {
                    // The folder and two digits, which tells phone sessions apart by nothing.
                    let derived = remote_control && v["nameSource"] == "derived";
                    v["name"].as_str().filter(named).filter(|_| !derived)
                })
                .map(Into::into)
        })
        .or(d.report.first_prompt),
        // While a job waits on its owner, Claude names what it is asking for; older versions
        // write no such field and keep the job's own detail line.
        last: [&job["needsAsk"]["text"], &job["needs"], &job["detail"]]
            .into_iter()
            .filter_map(Value::as_str)
            .find(|s| !s.trim().is_empty())
            .map(Into::into)
            .or(d.last),
        coordinator: false,
        remote_control,
        forked_from: parent,
        forked_from_harness: None,
        launched_by: None,
        activity: d.report.activity,
    }
}

/// Claude copies the parent's records into a fork, keeping the `session_id` they were written
/// with while the file's own id moves to `sessionId`. The first record that names a session
/// names the parent, and it never changes, so read it once per transcript.
fn transcript_parent(transcript: &Path, id: &str) -> Option<String> {
    static CACHE: Mutex<Option<HashMap<PathBuf, Option<String>>>> = Mutex::new(None);
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let cache = cache.get_or_insert_with(HashMap::new);
    if let Some(parent) = cache.get(transcript) {
        return parent.clone();
    }
    let mut parent = None;
    if let Ok(file) = fs::File::open(transcript) {
        // ponytail: the header is a handful of records; stop at the first that names a session.
        for line in std::io::BufReader::new(file)
            .lines()
            .take(200)
            .map_while(Result::ok)
        {
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if let Some(named) = v["session_id"].as_str() {
                parent = (named != id).then(|| named.to_owned());
                break;
            }
        }
    }
    cache.insert(transcript.to_owned(), parent.clone());
    parent
}

/// Mirror Claude Code 2.1.272 state precedence; see docs/harness.md.
/// Registry busy wins because job state can lag a new turn. Registry `shell` is a turn that
/// ended with a background shell still running. A background job idles only
/// when the registry, tempo and in-flight work all rest; a pending wake counts as resting.
fn state(job: &Value, status: &str) -> State {
    let job_state = job["state"].as_str();
    let tempo = job["tempo"].as_str();
    let waking = !job["routine"].is_null()
        || job["selfWake"].as_bool() == Some(true)
        || job["inFlight"]["kinds"]
            .as_array()
            .is_some_and(|k| k.iter().any(is_wake));
    let finished = tempo != Some("active")
        && match job_state {
            Some("done") => !waking,
            Some("failed" | "stopped") => true,
            _ => false,
        };
    // A wake is not work: a job sleeping until its cron fires or a monitor reports rests.
    // A done job keeps tempo active while its monitor runs, as Claude's own "done · 1 monitor
    // still running" footer shows.
    let in_flight = &job["inFlight"];
    let kinds = in_flight["kinds"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let resting = status == "idle"
        && (tempo == Some("idle") || job_state == Some("done") && !kinds.is_empty())
        && in_flight["queued"].as_u64().unwrap_or(0) == 0
        && if kinds.is_empty() {
            in_flight["tasks"].as_u64().unwrap_or(0) == 0
        } else {
            kinds.iter().all(is_wake)
        };
    match job_state {
        _ if status == "busy" => State::Active,
        _ if status == "shell" => State::Shell,
        Some(done) if finished => done.into(),
        _ if status == "waiting" || tempo == Some("blocked") => State::Blocked,
        Some(_) if resting => State::Idle,
        Some(_) => State::Active,
        None => status.into(),
    }
}

/// In-flight kinds that only wait to start a turn: a scheduled wake, a monitor, or a watch on
/// an Artifact's comments.
fn is_wake(kind: &Value) -> bool {
    matches!(
        kind.as_str(),
        Some("session_cron" | "monitor" | "artifact_watch")
    )
}

/// Read reported values saved by the user's statusLine command.
fn statusline_values(
    claude: &Path,
    id: &str,
) -> (Option<u64>, Option<f64>, Option<String>, Option<PathBuf>) {
    let Some(source) = crate::harness::spec(crate::config::HarnessKind::Claude)
        .transcript
        .statusline
        .as_ref()
    else {
        return (None, None, None, None);
    };
    let values = fs::read(claude.join(&source.directory).join(format!("{id}.json")))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    let window = values
        .as_ref()
        .and_then(|v| v.pointer(&source.window_pointer)?.as_u64());
    let cost = values.as_ref().and_then(|v| statusline_cost(source, v));
    let effort = values.as_ref().and_then(|v| {
        let pointer = source.effort_pointer.as_deref()?;
        Some(v.pointer(pointer)?.as_str()?.to_owned())
    });
    let dir = values.as_ref().and_then(|v| {
        let pointer = source.dir_pointer.as_deref()?;
        Some(PathBuf::from(v.pointer(pointer)?.as_str()?))
    });
    (window, cost, effort, dir)
}

/// Read reported dollars only from the declared statusline source.
pub(crate) fn statusline_cost(
    source: &crate::harness::spec::Statusline,
    value: &Value,
) -> Option<f64> {
    value
        .pointer(source.cost_pointer.as_deref()?)?
        .as_f64()
        .filter(|cost| cost.is_finite() && *cost >= 0.0)
}

#[derive(Default, Clone)]
struct Details {
    title: Option<String>,
    last: Option<String>,
    report: Report,
}

/// Recount when the transcript or its pricing snapshot changes.
fn details(transcript: &Path) -> Details {
    type Cached = (u64, Details, Option<crate::cost::CatalogStamp>);
    static CACHE: Mutex<Option<HashMap<PathBuf, Cached>>> = Mutex::new(None);
    let catalog = crate::cost::snapshot();
    let pricing = catalog.as_ref().map(|c| c.stamp.clone());
    let len = fs::metadata(transcript).map_or(0, |m| m.len());
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let cache = cache.get_or_insert_with(HashMap::new);
    if let Some((seen, d, priced_with)) = cache.get(transcript)
        && *seen == len
        && *priced_with == pricing
    {
        return d.clone();
    }
    let (title, mut last) = tail(transcript, 1);
    let d = Details {
        title,
        last: last.pop(),
        report: report_with_activity(transcript, true, catalog.as_deref()).unwrap_or_default(),
    };
    cache.insert(transcript.to_owned(), (len, d.clone(), pricing));
    d
}

/// Read the title and last `n` assistant headlines from growing tail windows.
pub fn tail(transcript: &Path, n: usize) -> (Option<String>, Vec<String>) {
    use std::io::{Read, Seek, SeekFrom};
    let mut out = (None, Vec::new());
    let Ok(mut file) = fs::File::open(transcript) else {
        return out;
    };
    let len = file.metadata().map_or(0, |m| m.len());
    let mut window: u64 = 256 * 1024;
    loop {
        let mut bytes = Vec::new();
        if file
            .seek(SeekFrom::Start(len.saturating_sub(window)))
            .is_err()
            || file.read_to_end(&mut bytes).is_err()
        {
            return out;
        }
        let text = String::from_utf8_lossy(&bytes);
        // A window that starts mid-file begins with a partial line; skip it.
        let start = if len > window {
            text.find('\n').map_or(text.len(), |i| i + 1)
        } else {
            0
        };
        out = scan(&text[start..]);
        // Large tool results may hide the title or reply; grow the window up to 16 MiB.
        if (out.0.is_some() && out.1.len() >= n) || window >= len || window >= 16 << 20 {
            break;
        }
        window *= 4;
    }
    let keep = out.1.len().saturating_sub(n);
    out.1.drain(..keep);
    out
}

pub fn follow(transcript: &Path, follow: bool) -> Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    use std::sync::atomic::{AtomicBool, Ordering};
    let mut out = std::io::stdout();
    for line in tail(transcript, 20).1 {
        writeln!(out, "· {line}")?;
    }
    if !follow {
        return Ok(());
    }
    let cancelled = std::sync::Arc::new(AtomicBool::new(false));
    let sigint = signal_hook::flag::register(signal_hook::consts::SIGINT, cancelled.clone())?;
    let mut pos = fs::metadata(transcript)?.len();
    let mut pending = String::new();
    while !cancelled.load(Ordering::Relaxed) {
        let mut file = fs::File::open(transcript)?;
        file.seek(SeekFrom::Start(pos))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        pos += bytes.len() as u64;
        pending.push_str(&String::from_utf8_lossy(&bytes));
        if let Some(i) = pending.rfind('\n') {
            for line in scan(&pending[..=i]).1 {
                writeln!(out, "· {line}")?;
            }
            pending.drain(..=i);
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    signal_hook::low_level::unregister(sigint);
    Ok(())
}

/// Render the latest user prompt and reply, excluding tool-result user messages.
pub fn exchange(transcript: &Path) -> Vec<String> {
    exchanges(transcript, 1)
}

/// Render the last `n` exchanges, oldest first, from a bounded tail window.
pub fn exchanges(transcript: &Path, n: usize) -> Vec<String> {
    let bytes = if n <= 1 { 1 << 20 } else { 4 << 20 };
    let Ok(text) = crate::output::tail(transcript, bytes) else {
        return Vec::new();
    };
    let mut turns: Vec<(String, Vec<String>)> = Vec::new();
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let content = &v["message"]["content"];
        let texts: Vec<&str> = match content {
            Value::String(s) => vec![s.as_str()],
            _ => content
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|b| b["text"].as_str())
                .collect(),
        };
        match v["type"].as_str() {
            Some("user") if !texts.concat().trim().is_empty() => {
                turns.push((texts.join("\n"), Vec::new()));
            }
            Some("assistant") => {
                let texts = texts.into_iter().map(str::to_owned);
                // A reply whose prompt lies before the window still shows, under no prompt.
                match turns.last_mut() {
                    Some((_, reply)) => reply.extend(texts),
                    None => turns.push((String::new(), texts.collect())),
                }
            }
            // Codex also stores instructions as user messages; exclude those XML blocks.
            Some("response_item") if v["payload"]["type"] == "message" => {
                let p = &v["payload"];
                let inputs: Vec<&str> = p["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|b| b["type"] == "input_text")
                    .filter_map(|b| b["text"].as_str())
                    .filter(|t| !t.trim_start().starts_with('<'))
                    .collect();
                if p["role"] == "user" && !inputs.concat().trim().is_empty() {
                    turns.push((inputs.join("\n"), Vec::new()));
                }
                let mut replies = crate::codex::assistant_texts(&v).map(|t| t.trim().to_owned());
                match turns.last_mut() {
                    Some((_, reply)) => reply.extend(replies),
                    None => {
                        if let Some(first) = replies.next() {
                            let mut reply = vec![first];
                            reply.extend(replies);
                            turns.push((String::new(), reply));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    let keep = turns.len().saturating_sub(n);
    let mut out = Vec::new();
    for (prompt, reply) in turns.drain(keep..) {
        if !out.is_empty() {
            out.push(String::new());
        }
        out.extend(prompt.trim().lines().map(|l| format!("> {l}")));
        out.push(String::new());
        out.extend(reply.join("\n\n").lines().map(|l| l.replace("**", "")));
    }
    out
}

pub fn headline(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(|l| l.replace("**", ""))
}

/// Where the dashboard saves a pasted clipboard image for the harness to read by path.
pub fn pasted_images_dir() -> PathBuf {
    std::env::temp_dir().join("cones")
}

/// A prompt line with each pasted image's path, which the harness sees as plain text,
/// shown as the `[image]` label native image blocks get.
pub fn label_pasted_images(line: &str) -> String {
    let dir = pasted_images_dir();
    line.split(' ')
        .map(|word| {
            let path = Path::new(word);
            if path.parent() == Some(dir.as_path())
                && path
                    .file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with("pasted-"))
            {
                "[image]"
            } else {
                word
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// User-set titles override generated titles regardless of their order in the transcript.
/// A `custom-title` also outranks a later `agent-name`: a native `/rename` writes both, and a
/// live session re-appends its own `agent-name` every turn, which would otherwise undo a
/// title written for it while it runs.
fn scan(lines: &str) -> (Option<String>, Vec<String>) {
    let mut out = (None, Vec::new());
    let (mut custom, mut agent, mut ai) = (None, None, Vec::new());
    for line in lines.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        match v["type"].as_str() {
            Some("ai-title") => ai.extend(v["aiTitle"].as_str().map(String::from)),
            Some("agent-name") => agent = v["agentName"].as_str().map(Into::into),
            Some("custom-title") => custom = v["customTitle"].as_str().map(Into::into),
            Some("assistant") => out.1.extend(
                v["message"]["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|b| b["text"].as_str().and_then(headline)),
            ),
            Some("response_item") => out
                .1
                .extend(crate::codex::assistant_texts(&v).filter_map(headline)),
            _ => {}
        }
    }
    out.0 = claude_title(custom, agent, ai);
    out
}

static ORIGINAL_TITLES: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(crate::config::ORIGINAL_TITLES);

/// Apply the `original_titles` setting to every Claude title read after this call.
pub fn configure_titles(original: bool) {
    ORIGINAL_TITLES.store(original, std::sync::atomic::Ordering::Relaxed);
}

/// A Claude session's title from its last `custom-title`, its last `agent-name` and every
/// `ai-title` in order. A background job's name is written as an `ai-title` too, over the
/// one generated from the first message, so with `original_titles` on the latest title that
/// is not the job name outranks it. A custom title outranks both either way.
pub(crate) fn claude_title(
    custom: Option<String>,
    agent: Option<String>,
    mut ai: Vec<String>,
) -> Option<String> {
    let generated = ORIGINAL_TITLES
        .load(std::sync::atomic::Ordering::Relaxed)
        .then(|| ai.iter().rposition(|t| Some(t) != agent.as_ref()))
        .flatten()
        .map(|i| ai.swap_remove(i));
    custom.or(generated).or(agent).or_else(|| ai.pop())
}

/// Whether a Claude transcript has recorded a `compact_boundary` since this call, the record
/// Claude Code's own `/compact` writes once it has replaced the context. Each check reads only
/// what was appended since the last, up to the last complete line.
pub fn compaction_after(transcript: &Path) -> impl FnMut() -> bool + use<> {
    let path = transcript.to_owned();
    let mut offset = fs::metadata(&path).map_or(0, |m| m.len());
    move || {
        use std::io::{Read, Seek, SeekFrom};
        let Ok(mut file) = fs::File::open(&path) else {
            return false;
        };
        let mut appended = Vec::new();
        if file.seek(SeekFrom::Start(offset)).is_err() || file.read_to_end(&mut appended).is_err() {
            return false;
        }
        let Some(end) = appended.iter().rposition(|&b| b == b'\n') else {
            return false;
        };
        offset += end as u64 + 1;
        appended[..end].split(|&b| b == b'\n').any(|line| {
            serde_json::from_slice::<Value>(line)
                .is_ok_and(|v| v["type"] == "system" && v["subtype"] == "compact_boundary")
        })
    }
}

/// Append Claude's native `custom-title` record. A live session may overwrite it
/// from memory; its registry entry is left alone.
pub fn rename(session: &Session, name: &str) -> Result<()> {
    use std::io::Write;
    let name = name.trim();
    ensure!(!name.is_empty(), "a title is needed");
    ensure!(
        session.harness == "claude"
            && crate::harness::by_name(&session.harness).is_some_and(|spec| spec.operations.rename),
        "this harness requires its native client to rename"
    );
    let path = session
        .transcript_path
        .as_deref()
        .context("this session has no transcript yet")?;
    let line = serde_json::json!({
        "type": "custom-title", "customTitle": name, "sessionId": session.session_id
    });
    let mut file = fs::OpenOptions::new().append(true).open(path)?;
    writeln!(file, "{line}")?;
    Ok(())
}

#[derive(Default, Clone)]
struct Report {
    /// The user's first instruction, used while Claude has not supplied a descriptive name.
    first_prompt: Option<String>,
    custom_title: Option<String>,
    title: Option<String>,
    /// Every `ai-title` in order, for [`claude_title`].
    ai_titles: Vec<String>,
    last: Option<String>,
    tokens_in: Option<u64>,
    tokens_out: Option<u64>,
    context: Option<u64>,
    model: Option<String>,
    /// The latest response's endpoint, from its message id; first-party is `anthropic`.
    plan: Option<String>,
    started: Option<DateTime<Utc>>,
    last_activity: Option<DateTime<Utc>>,
    /// The folder the latest line reports, which EnterWorktree and ExitWorktree move.
    cwd: Option<PathBuf>,
    /// The latest `permissionMode`, which Claude writes on each prompt.
    permission_mode: Option<String>,
    activity: Vec<Activity>,
    costs: crate::cost::Accounting<CostAdapter>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct CostAdapter;

impl Adapter for CostAdapter {
    fn read<'a>(&'a mut self, event: &'a Value) -> Reading<'a> {
        let message = &event["message"];
        if event["type"] != "assistant" || message["model"] == "<synthetic>" {
            return Reading::Ignore;
        }
        let usage = claude_usage(&message["usage"]);
        Reading::Response(Response {
            id: message["id"].as_str(),
            reported_usd: None, // Claude's dollar report is the saved session total.
            empty: [
                "input_tokens",
                "output_tokens",
                "cache_read_input_tokens",
                "cache_creation_input_tokens",
            ]
            .iter()
            .all(|k| usage[k].as_u64() == Some(0)),
            usage: (|| {
                // Never infer the endpoint from the model or local settings. Claude writes no
                // provider, but the reply's id names the endpoint that served it. Bedrock and
                // Vertex key their prices by their own model ids, which the transcript lacks.
                let provider = message["provider"]
                    .as_str()
                    .or_else(|| {
                        let id = message["id"].as_str()?;
                        (id.starts_with("msg_") && endpoint(id) == ANTHROPIC).then_some(ANTHROPIC)
                    })
                    .ok_or("missing_provider_or_model")?;
                let model = message["model"]
                    .as_str()
                    .ok_or("missing_provider_or_model")?;
                if !matches!(usage["service_tier"].as_str(), None | Some("standard")) {
                    return Err("unsupported_service_tier");
                }
                // Fast mode and regional inference bill multiples the catalog does not carry.
                if !matches!(usage["speed"].as_str(), None | Some("standard")) {
                    return Err("unsupported_speed");
                }
                if !matches!(usage["inference_geo"].as_str(), None | Some("" | "global")) {
                    return Err("unsupported_inference_geo");
                }
                Ok(crate::cost::Usage {
                    provider,
                    model,
                    input: usage["input_tokens"].as_u64().ok_or("missing_counters")?,
                    output: usage["output_tokens"].as_u64().ok_or("missing_counters")?,
                    cache_read: usage["cache_read_input_tokens"]
                        .as_u64()
                        .ok_or("missing_counters")?,
                    cache_write: usage["cache_creation_input_tokens"]
                        .as_u64()
                        .ok_or("missing_counters")?,
                    // Claude Code writes its cache for an hour; older replies have no split.
                    cache_write_1h: usage["cache_creation"]["ephemeral_1h_input_tokens"]
                        .as_u64()
                        .unwrap_or(0),
                })
            })(),
            gap: None,
        })
    }
}

/// Claude Code 2.1.278 wrote some replies with every top-level counter at 0 and the counts only
/// in `usage.iterations`, which add up; those replies read as the iterations' sum.
fn claude_usage(usage: &Value) -> std::borrow::Cow<'_, Value> {
    const COUNTERS: [&str; 4] = [
        "input_tokens",
        "output_tokens",
        "cache_read_input_tokens",
        "cache_creation_input_tokens",
    ];
    let Some(iterations) = usage["iterations"].as_array().filter(|i| !i.is_empty()) else {
        return std::borrow::Cow::Borrowed(usage);
    };
    if !COUNTERS.iter().all(|k| usage[k].as_u64() == Some(0)) {
        return std::borrow::Cow::Borrowed(usage);
    }
    let sum = |at: &dyn Fn(&Value) -> &Value| -> Value {
        iterations
            .iter()
            .map(|i| at(i).as_u64().unwrap_or(0))
            .sum::<u64>()
            .into()
    };
    let mut summed = usage.clone();
    for k in COUNTERS {
        summed[k] = sum(&|i| &i[k]);
    }
    for k in ["ephemeral_1h_input_tokens", "ephemeral_5m_input_tokens"] {
        summed["cache_creation"][k] = sum(&|i| &i["cache_creation"][k]);
    }
    std::borrow::Cow::Owned(summed)
}

/// History hydrates only requested rows and never takes the live fleet's cache mutex.
#[cfg(test)]
pub(crate) fn history_columns(transcript: &Path) -> Result<crate::history::Columns> {
    let catalog = crate::cost::snapshot();
    history_columns_priced(transcript, catalog.as_deref())
}

pub(crate) fn history_columns_priced(
    transcript: &Path,
    catalog: Option<&crate::cost::Catalog>,
) -> Result<crate::history::Columns> {
    let report = report_with_activity(transcript, false, catalog)?;
    let (cost_usd, cost_info) = report.costs.report(None);
    Ok(crate::history::Columns {
        title: claude_title(report.custom_title, report.title, report.ai_titles)
            .or(report.first_prompt),
        model: report.model,
        tokens_in: report.tokens_in,
        tokens_out: report.tokens_out,
        context_tokens: report.context,
        last: report.last,
        cost_usd,
        cost_info,
        ..crate::history::Columns::default()
    })
}

/// Run output uses Claude's native JSON messages. Cache scalar summaries separately
/// from live activity, and read the context window only from the saved status line.
pub(crate) fn run_columns(
    transcript: Option<&Path>,
    claude: &Path,
    session_id: Option<&str>,
) -> crate::history::Columns {
    use std::os::unix::fs::MetadataExt;
    type Cached = (
        (u64, u64, i64, i64),
        crate::history::Columns,
        Option<crate::cost::CatalogStamp>,
    );
    static CACHE: Mutex<Option<HashMap<PathBuf, Cached>>> = Mutex::new(None);
    let mut columns = crate::history::Columns::default();
    let catalog = crate::cost::snapshot();
    let pricing = catalog.as_ref().map(|c| c.stamp.clone());
    if let Some(path) = transcript
        && let Ok(meta) = fs::metadata(path)
    {
        let stamp = (meta.ino(), meta.len(), meta.mtime(), meta.mtime_nsec());
        let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        let cache = cache.get_or_insert_with(HashMap::new);
        if let Some((seen, saved, priced_with)) = cache.get(path)
            && *seen == stamp
            && *priced_with == pricing
        {
            columns = saved.clone();
        } else if let Ok(saved) = history_columns_priced(path, catalog.as_deref()) {
            if cache.len() >= 200 {
                cache.clear();
            }
            cache.insert(path.to_owned(), (stamp, saved.clone(), pricing));
            columns = saved;
        }
    }
    if let Some(id) = session_id {
        let (window, cost, _, _) = statusline_values(claude, id);
        columns.context_window = window;
        (columns.cost_usd, columns.cost_info) =
            crate::cost::prefer_native(cost, (columns.cost_usd, columns.cost_info));
    }
    columns
}

/// Count streaming usage once per message id; skip `<synthetic>` placeholder messages.
#[cfg(test)]
fn report(transcript: &Path) -> Result<Report> {
    report_with_activity(transcript, true, None)
}

fn report_with_activity(
    transcript: &Path,
    activity: bool,
    catalog: Option<&crate::cost::Catalog>,
) -> Result<Report> {
    let mut seen = HashSet::new();
    let (mut input, mut output) = (0, 0);
    let mut r = Report::default();
    let (mut input_counted, mut output_counted) = (false, false);
    for line in std::io::BufReader::new(fs::File::open(transcript)?).lines() {
        let Ok(event) = serde_json::from_str::<Value>(&line?) else {
            continue;
        };
        r.costs.observe(&event, catalog);
        if let Some(cwd) = event["cwd"].as_str().filter(|c| !c.is_empty()) {
            r.cwd = Some(cwd.into());
        }
        if let Some(mode) = event["permissionMode"].as_str() {
            r.permission_mode = Some(mode.into());
        }
        if let Some(t) = event["timestamp"]
            .as_str()
            .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
            .map(DateTime::<Utc>::from)
        {
            r.started.get_or_insert(t);
            r.last_activity = Some(t);
            if activity {
                r.activity.push(Activity::at(t));
            }
        }
        let message = &event["message"];
        if event["type"] == "system" && event["subtype"] == "init" {
            r.model = event["model"].as_str().map(Into::into).or(r.model);
        }
        // The full pass keeps every title record: the tail window can miss the generated
        // title, written near the top before a background job's name replaces it.
        match event["type"].as_str() {
            Some("custom-title") => {
                r.custom_title = event["customTitle"].as_str().and_then(headline);
            }
            Some("agent-name") => {
                r.title = event["agentName"].as_str().and_then(headline);
            }
            Some("ai-title") => r
                .ai_titles
                .extend(event["aiTitle"].as_str().and_then(headline)),
            _ => {}
        }
        // Live discovery already has its tail scan; only history needs the last reply here.
        if !activity
            && event["type"] == "assistant"
            && let Some(last) = message["content"].as_array().and_then(|blocks| {
                blocks
                    .iter()
                    .filter_map(|b| b["text"].as_str().and_then(headline))
                    .next_back()
            })
        {
            r.last = Some(last);
        }
        // Tool calls are content blocks on assistant lines; streaming repeats a message's
        // usage per block but writes each block once.
        if event["type"] == "assistant"
            && let Some(blocks) = message["content"].as_array()
            && let Some(a) = r.activity.last_mut()
        {
            a.tools += blocks.iter().filter(|b| b["type"] == "tool_use").count() as u64;
        }
        if r.first_prompt.is_none() {
            r.first_prompt = crate::harness::spec(crate::config::HarnessKind::Claude)
                .transcript
                .messages
                .user
                .headline_with_attachments(&event, true);
        }
        let Some(u) = message.get("usage").filter(|u| u.is_object()) else {
            continue;
        };
        let u = &*claude_usage(u);
        let model = message["model"].as_str();
        if model == Some("<synthetic>") {
            continue;
        }
        if let Some(id) = message["id"].as_str() {
            // Bedrock and Vertex mark the ids of the responses they serve.
            r.plan = Some(endpoint(id).into());
            if !seen.insert(id.to_owned()) {
                continue;
            }
        }
        let n = |k: &str| u[k].as_u64().unwrap_or(0);
        let prompt =
            n("input_tokens") + n("cache_creation_input_tokens") + n("cache_read_input_tokens");
        input += prompt;
        output += n("output_tokens");
        let has_input = [
            "input_tokens",
            "cache_creation_input_tokens",
            "cache_read_input_tokens",
        ]
        .iter()
        .any(|k| u[k].is_u64());
        input_counted |= has_input;
        output_counted |= u["output_tokens"].is_u64();
        if has_input {
            r.context = Some(prompt);
        }
        r.model = model.map(Into::into);
        if let Some(a) = r.activity.last_mut()
            && event["type"] == "assistant"
        {
            a.messages += 1;
            a.tokens_out += n("output_tokens");
        }
    }
    if input_counted {
        r.tokens_in = Some(input);
    }
    if output_counted {
        r.tokens_out = Some(output);
    }
    Ok(r)
}

/// What the kernel charges a session: its process and every command it spawns, so a session
/// running a heavy search shows that cost.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Usage {
    /// Percent of one core summed over the process tree, as `ps` reports each process.
    pub cpu: f32,
    /// Resident set size in bytes, summed over the process tree.
    pub rss: u64,
    /// Processes running under the session's own, such as shells, searches and tool servers.
    pub children: u32,
}

/// Usage for the listed pids from a fresh read of the process table.
pub fn usage(pids: impl Iterator<Item = u32>) -> HashMap<u32, Usage> {
    let pids: Vec<u32> = pids.collect();
    if pids.is_empty() {
        return HashMap::new();
    }
    usage_in(
        &process_table("/bin/ps").unwrap_or_default(),
        pids.into_iter(),
    )
}

/// Usage for the listed pids from the table this observation pass already read for discovery,
/// so the cpu column costs no second listing of every process.
pub fn pass_usage(pids: impl Iterator<Item = u32>) -> HashMap<u32, Usage> {
    let mut pids = pids.peekable();
    if pids.peek().is_none() {
        return HashMap::new();
    }
    pass_table("/bin/ps").map_or_else(|_| HashMap::new(), |table| usage_in(&table, pids))
}

/// Processor share of every process outside the listed pids' trees: load on the machine that
/// no session row shows, such as a dev server an agent detached or a harness's spare process.
pub fn pass_outside_cpu(pids: impl Iterator<Item = u32>) -> Option<f32> {
    let table = pass_table("/bin/ps").ok()?;
    let inside: f32 = usage_in(&table, pids).values().map(|u| u.cpu).sum();
    let all: f32 = process_lines(&table)
        .iter()
        .map(|l| recent_cpu(l.pid, l.cpu))
        .sum();
    Some((all - inside).max(0.0))
}

fn usage_in(table: &str, pids: impl Iterator<Item = u32>) -> HashMap<u32, Usage> {
    let wanted: std::collections::HashSet<u32> = pids.collect();
    if wanted.is_empty() {
        return HashMap::new();
    }
    let mut own = HashMap::new();
    let mut below: HashMap<u32, Vec<u32>> = HashMap::new();
    for line in process_lines(table) {
        own.insert(line.pid, (line.cpu, line.rss));
        below.entry(line.ppid).or_default().push(line.pid);
    }
    wanted
        .iter()
        .filter_map(|&pid| {
            let &(cpu, mut rss) = own.get(&pid)?;
            let mut cpu = recent_cpu(pid, cpu);
            let mut children = 0;
            let mut stack = below.get(&pid).cloned().unwrap_or_default();
            while let Some(child) = stack.pop() {
                // A listed session under another one is charged to its own row, not twice.
                if wanted.contains(&child) {
                    continue;
                }
                if let Some(&(c, r)) = own.get(&child) {
                    cpu += recent_cpu(child, c);
                    rss += r;
                    children += 1;
                }
                stack.extend(below.get(&child).into_iter().flatten());
            }
            Some((pid, Usage { cpu, rss, children }))
        })
        .collect()
}

/// macOS's `ps` prints a decaying recent %cpu, so its figure stands.
#[cfg(not(target_os = "linux"))]
fn recent_cpu(_pid: u32, ps: f32) -> f32 {
    ps
}

/// procps prints %cpu averaged over the process's whole life, which flattens a burst in a
/// long session to nothing. Linux instead measures the share since the previous pass from
/// `/proc/<pid>/stat`; a pid seen for the first time, or reused, keeps the `ps` figure.
#[cfg(target_os = "linux")]
fn recent_cpu(pid: u32, ps: f32) -> f32 {
    use std::time::{Duration, Instant};
    /// When each pid was sampled, its cpu ticks then, and the share computed then.
    type Sample = (Instant, u64, f32);
    static SEEN: Mutex<Option<HashMap<u32, Sample>>> = Mutex::new(None);
    let Some(ticks) = fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| {
            // utime and stime, the 14th and 15th fields, after the parenthesized name.
            let (_, after) = stat.rsplit_once(')')?;
            let mut fields = after.split_whitespace().skip(11);
            Some(fields.next()?.parse::<u64>().ok()? + fields.next()?.parse::<u64>().ok()?)
        })
    else {
        return ps;
    };
    let now = Instant::now();
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    let seen = seen.get_or_insert_with(HashMap::new);
    seen.retain(|_, (at, ..)| now - *at < Duration::from_secs(60));
    let cpu = match seen.get(&pid) {
        // A second read within the same refresh repeats the first rather than divide by
        // a few milliseconds.
        Some(&(at, before, cpu)) if ticks >= before && now - at < Duration::from_secs(1) => {
            return cpu;
        }
        Some(&(at, before, _)) if ticks >= before => {
            let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f32;
            (ticks - before) as f32 / hz / (now - at).as_secs_f32() * 100.0
        }
        _ => ps,
    };
    seen.insert(pid, (now, ticks, cpu));
    cpu
}

pub fn alive(pid: u32) -> bool {
    // Signal 0 checks existence; EPERM means it exists under another user.
    (unsafe { libc::kill(pid as i32, 0) } == 0)
        || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Every harness, for callers with no configuration to consult.
pub fn all(claude: &Path) -> Result<Vec<Session>> {
    all_observed(
        claude,
        &crate::config::Policy::default(),
        false,
        |_, _, _, _| {},
    )
}

/// A harness config does not offer is not scanned at all, so its native home is never read.
pub(crate) fn all_observed(
    claude: &Path,
    offered: &crate::config::Policy,
    measure: bool,
    mut observe: impl FnMut(&str, &Path, std::time::Duration, &Result<Vec<Session>>),
) -> Result<Vec<Session>> {
    // The shared fleet boundary is where an observation pass begins: what the adapters below
    // acquire is acquired once and shared between them, and nothing older is reused.
    crate::observe::reset();
    let mut out = Vec::new();
    let mut argv = None;
    let kinds: Vec<_> = crate::harness::known()
        .iter()
        .copied()
        .filter(|&kind| offered.enabled_for(kind))
        .collect();
    // Only the machine's own fleet looks for clients of other homes.
    if claude_dir().is_ok_and(|own| own == claude) {
        detect_homes("/bin/ps", &kinds);
    }
    // A pinned registry already names every pid. Without CPU/RSS columns or
    // process-based discovery there is no reason to list the whole machine.
    let single = kinds.len() == 1 && !measure;
    for kind in kinds {
        let spec = crate::harness::spec(kind);
        // Each home is its own pass over the harness. Saved daemon threads are supplied
        // separately by the dashboard.
        let mut found = Vec::new();
        let homes = spec.home.all(claude);
        let passes = homes.len();
        for (i, home) in homes.iter().enumerate() {
            let started = std::time::Instant::now();
            let result = spec.discovery.handler.sessions_in(home, &homes);
            observe(&spec.name, home, started.elapsed(), &result);
            match result {
                Ok(rows) => found.extend(rows),
                // The harness's own home failing is the refresh failing. Another home, which
                // a task may have removed since, costs its own rows only.
                Err(e) if i == 0 => return Err(e),
                Err(_) => {}
            }
        }
        if passes > 1 {
            one_row_per_client(&mut found);
        }
        let skip = spec
            .launch
            .as_ref()
            .map_or(&[][..], |l| &l.skip_permissions[..]);
        if single && spec.discovery.registry.is_some() && !spec.home.detects() {
            let list = found
                .iter()
                .filter_map(|s| s.pid)
                .map(|p| p.to_string())
                .collect::<Vec<_>>()
                .join(",");
            argv = Some(
                commands("/bin/ps", &list, "-ww", crate::observe::op::PROCESS_TABLE)
                    .unwrap_or_default(),
            );
        }
        let codex = kind == crate::config::HarnessKind::Codex;
        for mut s in found {
            let need_argv = !spec.discovery.unsaved.is_empty()
                || (s.bypass.is_none() && !skip.is_empty())
                || (codex && s.model.is_none());
            let command = s.pid.filter(|_| need_argv).and_then(|pid| {
                argv.get_or_insert_with(|| pass_argv("/bin/ps", |cmd, _| cmd))
                    .get(&pid)
            });
            if command.is_some_and(|command| {
                spec.discovery
                    .unsaved
                    .iter()
                    .any(|flag| launched_with(command, std::slice::from_ref(flag)))
            }) {
                continue;
            }
            identify(&mut s);
            // A harness that reports no mode still shows the skip flag it was launched with.
            // Without the flag the mode is unknown, not prompting: its own config may skip them.
            if s.bypass.is_none()
                && !skip.is_empty()
                && command.is_some_and(|command| launched_with(command, skip))
            {
                s.bypass = Some(true);
            }
            if codex && s.model.is_none() {
                s.model = command.and_then(|command| crate::codex::launched_model(command));
            }
            out.push(s);
        }
    }
    sort(&mut out);
    Ok(out)
}

/// Keep one row for a client that several homes' passes listed. A client whose home could not
/// be read is in every pass: the home that holds its conversation names it, and the others
/// saw only a process. With no home naming it, the first pass's row stands.
fn one_row_per_client(found: &mut Vec<Session>) {
    let named: HashSet<u32> = found
        .iter()
        .filter(|s| s.transcript_path.is_some())
        .filter_map(|s| s.pid)
        .collect();
    let mut seen = HashSet::new();
    found.retain(|s| match s.pid {
        Some(pid) if s.transcript_path.is_none() => !named.contains(&pid) && seen.insert(pid),
        _ => true,
    });
}

/// Whether `command` carries the harness's `skip` arguments in order before a `--`, after
/// which the words are prompt text.
// ponytail: whitespace words; an option value spelling the flag reads as the flag.
fn launched_with(command: &str, skip: &[String]) -> bool {
    let words: Vec<&str> = command
        .split_whitespace()
        .take_while(|w| *w != "--")
        .collect();
    words.windows(skip.len()).any(|w| w == skip)
}

/// Sort by oldest start, unknown starts last, then id.
pub fn sort(out: &mut [Session]) {
    out.sort_by(|a, b| {
        (a.started.is_none(), a.started, &a.session_id).cmp(&(
            b.started.is_none(),
            b.started,
            &b.session_id,
        ))
    });
}

pub fn find(claude: &Path, session_id: &str) -> Result<Option<Session>> {
    Ok(all(claude)?
        .into_iter()
        .find(|s| s.session_id == session_id || s.native() == session_id))
}

/// Validate current pid/start identity without loading every transcript.
pub(crate) fn control_session(claude: &Path, session_id: &str) -> Result<Option<Session>> {
    // Control is not observation: begin a pass so no adapter answers from a table read for an
    // earlier one. A pid that has been reused since must not be signalled on an old reading.
    crate::observe::reset();
    detect_all_homes(claude);
    let registry = crate::harness::spec(crate::config::HarnessKind::Claude);
    for home in registry.home.all(claude) {
        if let Some(s) = control_claude(&home, session_id)? {
            return Ok(Some(s));
        }
    }
    for &kind in crate::harness::known() {
        let spec = crate::harness::spec(kind);
        if spec.discovery.registry.is_some() {
            continue;
        }
        let homes = spec.home.all(claude);
        for home in &homes {
            if let Some(session) = spec
                .discovery
                .handler
                .sessions_in(home, &homes)?
                .into_iter()
                .map(|mut s| {
                    identify(&mut s);
                    s
                })
                .find(|s| s.session_id == session_id || s.native() == session_id)
            {
                return Ok(Some(session));
            }
        }
    }
    Ok(None)
}

/// `control_session` in one Claude home: its registry, then its settled job records.
fn control_claude(claude: &Path, session_id: &str) -> Result<Option<Session>> {
    match fs::read_dir(
        claude.join(
            crate::harness::spec(crate::config::HarnessKind::Claude)
                .discovery
                .registry
                .as_ref()
                .expect("Claude registry"),
        ),
    ) {
        Ok(entries) => {
            for path in entries.filter_map(|e| e.ok().map(|e| e.path())) {
                if path.extension().is_none_or(|e| e != "json") {
                    continue;
                }
                let Some(value) = fs::read(path)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                else {
                    continue;
                };
                if value["sessionId"].as_str() == Some(session_id)
                    || launch_id(&job_state(claude, value["jobId"].as_str())) == Some(session_id)
                {
                    let starts = process_starts(value["pid"].as_u64().into_iter())?;
                    if let Some(s) = session(claude, &value, &starts, false) {
                        return Ok(Some(s));
                    }
                    // A dead pid leaves a stale entry; the job record may still answer below.
                    break;
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    if let Some(s) = settled(claude, &HashSet::new(), false)
        .into_iter()
        .find(|s| s.session_id == session_id)
    {
        return Ok(Some(s));
    }
    Ok(None)
}

/// Verify process identity before signalling; return false when already gone.
pub fn stop(claude: &Path, session_id: &str) -> Result<bool> {
    let session = control_session(claude, session_id)?.context("no such run or session")?;
    // Use `claude rm`: the daemon respawns killed workers, and `stop` leaves a job record.
    // The transcript remains resumable.
    let spec = crate::harness::by_name(&session.harness).context("unknown session harness")?;
    if spec.session(session.kind.as_deref()).remove == crate::harness::spec::Remove::Native {
        remove_native(claude, &session)?;
        return Ok(true);
    }
    let pid = session.pid.context("session has no harness pid")?;
    terminate(pid, &session.harness)
}

/// The harness's own remove, `operations.remove`, which takes the session off its own list.
/// Its transcript remains resumable.
pub fn remove_native(claude: &Path, session: &Session) -> Result<()> {
    let session_id = session.session_id.as_str();
    let spec = crate::harness::by_name(&session.harness).context("unknown session harness")?;
    crate::harness::check_operation(spec, &spec.operations.remove, "remove")?;
    let home = spec.session_home(claude, session);
    let claude = crate::harness::executable(&spec.name, &crate::harness::launch_path())
        .with_context(|| format!("{} not found", spec.name))?;
    let short = session_id.get(..8).context("invalid session id")?;
    let args = crate::harness::spec::args(
        &spec.commands.remove,
        &[("id", session_id.as_ref()), ("short_id", short.as_ref())],
    )?;
    let rm = |extra: &[&str]| {
        let mut command = Command::new(&claude);
        spec.home.set_command_home(&mut command, &home);
        command
            .args(&args)
            .args(extra)
            .stdin(Stdio::null())
            .output()
    };
    let mut out = rm(&[])?;
    let refusal = String::from_utf8_lossy(&out.stderr).into_owned();
    let kept_worktree = refusal.contains("--discard-unpushed ");
    if !out.status.success()
        && let Some(token) = merged_discard(&refusal)
    {
        out = rm(&["--discard-unpushed", &token])?;
    }
    if !out.status.success() {
        let native = anyhow::anyhow!(
            "claude rm: {}{}",
            String::from_utf8_lossy(&out.stdout).trim(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
        return Err(if kept_worktree {
            native.context("worktree has unmerged work; merge it, then delete again")
        } else {
            native
        });
    }
    Ok(())
}

/// The discard token from a `claude rm` refusal to delete a worktree with unpushed commits,
/// when discarding loses nothing: the worktree is clean and another local or remote branch
/// already holds its head, as after merging the branch into main.
fn merged_discard(refusal: &str) -> Option<String> {
    let worktree = refusal
        .split_once("worktree is still at “")?
        .1
        .split_once('”')?
        .0;
    let token = refusal
        .split_once("--discard-unpushed ")?
        .1
        .split_whitespace()
        .next()?;
    let head = token.split_once('@')?.0;
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(worktree)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    };
    if !git(&["status", "--porcelain"])?.trim().is_empty() {
        return None;
    }
    let own = git(&["symbolic-ref", "-q", "HEAD"]).unwrap_or_default();
    let holders = git(&[
        "for-each-ref",
        "--format=%(refname)",
        "--contains",
        head,
        "refs/heads",
        "refs/remotes",
    ])?;
    holders
        .lines()
        .any(|r| r != own.trim())
        .then(|| token.to_owned())
}

/// SIGTERM a harness client by pid, for sessions no registry lists.
pub fn terminate(pid: u32, harness: &str) -> Result<bool> {
    ensure!(pid > 1, "invalid harness pid");
    let output = std::process::Command::new("/bin/ps")
        .args(["-ww", "-p", &pid.to_string(), "-o", "command="])
        .output()?;
    let command = String::from_utf8_lossy(&output.stdout);
    let Some(program) = command.split_whitespace().next() else {
        return Ok(false);
    };
    // `claude remote-control` runs its sessions from `claude/versions/2.1.358`, not `claude`.
    let path = Path::new(program);
    let versioned = path.parent().filter(|d| d.ends_with("versions"));
    ensure!(
        [Some(path), versioned.and_then(Path::parent)]
            .into_iter()
            .flatten()
            .any(|p| p.file_name().is_some_and(|f| f == harness)),
        "pid {pid} is not a {harness} process; refusing to signal a reused pid"
    );
    ensure!(
        unsafe { libc::kill(pid as i32, libc::SIGTERM) } == 0,
        "unable to signal pid {pid}"
    );
    Ok(true)
}

/// SIGTERM a client and wait for it to go. Two clients writing one transcript would fork it,
/// so whoever resumes the conversation elsewhere waits for this.
pub fn end_client(pid: u32, harness: &str) -> Result<()> {
    terminate(pid, harness)?;
    // ponytail: 10s for a client to exit on SIGTERM; one that ignores it is refused.
    let gone = (0..100).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(100));
        !alive(pid)
    });
    ensure!(gone, "{harness} (pid {pid}) is still running after SIGTERM");
    Ok(())
}

pub fn stale_hook(settings: &Path) -> bool {
    let Ok(Ok(root)) = fs::read(settings).map(|b| serde_json::from_slice::<Value>(&b)) else {
        return false;
    };
    root["hooks"].as_object().is_some_and(|events| {
        events
            .values()
            .flat_map(|l| l.as_array().into_iter().flatten())
            .flat_map(|e| e["hooks"].as_array().into_iter().flatten())
            .any(|h| {
                h["command"]
                    .as_str()
                    .is_some_and(|c| c.ends_with(" hook $PPID"))
            })
    })
}

pub fn age(since: DateTime<Utc>) -> String {
    let s = (Utc::now() - since).num_seconds().max(0);
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m", s / 60),
        3600..86400 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86400),
    }
}

pub fn cost(usd: f64) -> String {
    if usd < 0.01 {
        format!("${usd:.4}")
    } else {
        format!("${usd:.2}")
    }
}

/// Show reported prompt/window sizes; omit the denominator when no window was reported.
pub fn context(s: &Session) -> String {
    context_values(s.context_tokens, s.context_window)
}

pub(crate) fn context_values(tokens: Option<u64>, window: Option<u64>) -> String {
    match (tokens, window) {
        (Some(t), Some(w)) => format!("{}/{}", short(t), short(w)),
        (Some(t), None) => short(t),
        (None, _) => "-".into(),
    }
}

pub fn tokens(s: &Session) -> String {
    token_values(s.tokens_in, s.tokens_out)
}

pub(crate) fn token_values(input: Option<u64>, output: Option<u64>) -> String {
    match (input, output) {
        (None, None) => "-".into(),
        (i, o) => format!("{}/{}", short(i.unwrap_or(0)), short(o.unwrap_or(0))),
    }
}
/// Resident size in the same compact style as token counts.
pub fn bytes(n: u64) -> String {
    match n {
        0..1_048_576 => format!("{}K", n / 1024),
        1_048_576..1_073_741_824 => format!("{}M", n / 1_048_576),
        _ => format!("{:.1}G", n as f64 / 1_073_741_824.0),
    }
}

fn short(n: u64) -> String {
    match n {
        0..1000 => n.to_string(),
        1000..1_000_000 => format!("{}k", n / 1000),
        _ => format!("{:.1}M", n as f64 / 1e6),
    }
}

/// Every model Bedrock serves, under the name it presents it by, from
/// `aws bedrock list-foundation-models` on 2026-12-16. Keyed by [`stem`], so one
/// row answers for the id in every region and every `-v1:0` revision of it.
/// Regenerate when a provider ships a model cones should name.
const NAMES: [(&str, &str); 93] = [
    ("claude-fable-5", "Claude Fable 5"),
    ("claude-fable-5-1", "Claude Fable 5.1"),
    ("claude-fable-5-2", "Claude Fable 5.2"),
    ("claude-haiku-4-5-20251001", "Claude Haiku 4.5"),
    ("claude-haiku-5-5", "Claude Haiku 5.5"),
    ("claude-mythos-5-1", "Claude Mythos 5.1"),
    ("claude-mythos-5-2", "Claude Mythos 5.2"),
    ("claude-opus-4-1-20250805", "Claude Opus 4.1"),
    ("claude-opus-4-5-20251101", "Claude Opus 4.5"),
    ("claude-opus-4-6", "Claude Opus 4.6"),
    ("claude-opus-4-7", "Claude Opus 4.7"),
    ("claude-opus-4-8", "Claude Opus 4.8"),
    ("claude-opus-5", "Claude Opus 5"),
    ("claude-opus-5-5", "Claude Opus 5.5"),
    ("claude-sonnet-4-20250514", "Claude Sonnet 4"),
    ("claude-sonnet-4-5-20250929", "Claude Sonnet 4.5"),
    ("claude-sonnet-4-6", "Claude Sonnet 4.6"),
    ("claude-sonnet-5", "Claude Sonnet 5"),
    ("claude-sonnet-5-5", "Claude Sonnet 5.5"),
    ("devstral-2-123b", "Devstral 2 123B"),
    ("gemma-3-12b-it", "Gemma 3 12B IT"),
    ("gemma-3-4b-it", "Gemma 3 4B IT"),
    ("glm-4.7", "GLM 4.7"),
    ("glm-4.7-flash", "GLM 4.7 Flash"),
    ("glm-5", "GLM 5"),
    ("glm-5.3", "GLM 5.3"),
    ("glm-5.4", "GLM 5.4"),
    ("gpt-5.6-luna", "GPT-5.6 Luna"),
    ("gpt-5.6-sol", "GPT-5.6 Sol"),
    ("gpt-5.6-terra", "GPT-5.6 Terra"),
    ("gpt-6-astra", "GPT-6 Astra"),
    ("gpt-6-luna", "GPT-6 Luna"),
    ("gpt-6-sol", "GPT-6 Sol"),
    ("gpt-6.1-sol", "GPT-6.1 Sol"),
    ("gpt-6.1-terra", "GPT-6.1 Terra"),
    ("gpt-6.2-astra", "GPT-6.2 Astra"),
    ("gpt-6.2-sol", "GPT-6.2 Sol"),
    ("gpt-6.3-astra", "GPT-6.3 Astra"),
    ("gpt-daybreak-blue-5.6-sol", "Daybreak Blue GPT-5.6 Sol"),
    ("gpt-daybreak-blue-6-luna", "Daybreak Blue GPT-6 Luna"),
    ("gpt-daybreak-blue-6-sol", "Daybreak Blue GPT-6 Sol"),
    ("gpt-oss-120b-1", "gpt-oss-120b"),
    ("gpt-oss-20b-1", "gpt-oss-20b"),
    ("gpt-oss-safeguard-120b", "GPT OSS Safeguard 120B"),
    ("gpt-oss-safeguard-20b", "GPT OSS Safeguard 20B"),
    ("grok-4.6", "Grok 4.6"),
    ("grok-4.7", "Grok 4.7"),
    ("kimi-k2-thinking", "Kimi K2 Thinking"),
    ("kimi-k2.5", "Kimi K2.5"),
    ("kimi-k3", "Kimi K3"),
    ("kimi-k3.1", "Kimi K3.1"),
    ("llama3-1-70b-instruct", "Llama 3.1 70B Instruct"),
    ("llama3-1-8b-instruct", "Llama 3.1 8B Instruct"),
    ("llama3-3-70b-instruct", "Llama 3.3 70B Instruct"),
    ("llama3-70b-instruct", "Llama 3 70B Instruct"),
    ("llama3-8b-instruct", "Llama 3 8B Instruct"),
    (
        "llama4-maverick-17b-instruct",
        "Llama 4 Maverick 17B Instruct",
    ),
    ("llama4-scout-17b-instruct", "Llama 4 Scout 17B Instruct"),
    ("magistral-small-2509", "Magistral Small 2509"),
    ("minimax-m2", "MiniMax M2"),
    ("minimax-m2.1", "MiniMax M2.1"),
    ("minimax-m2.5", "MiniMax M2.5"),
    ("ministral-3-14b-instruct", "Ministral 14B 3.0"),
    ("ministral-3-3b-instruct", "Ministral 3B"),
    ("ministral-3-8b-instruct", "Ministral 3 8B"),
    ("mistral-7b-instruct", "Mistral 7B Instruct"),
    ("mistral-large-2402", "Mistral Large (24.02)"),
    ("mistral-large-2407", "Mistral Large (24.07)"),
    ("mistral-large-3-675b-instruct", "Mistral Large 3"),
    ("mixtral-8x7b-instruct", "Mixtral 8x7B Instruct"),
    ("nemotron-nano-3-30b", "Nemotron Nano 3 30B"),
    ("nova-2-5-sonic", "Nova 2.5 Sonic"),
    ("nova-2-lite", "Nova 2 Lite"),
    ("nova-2-sonic", "Nova 2 Sonic"),
    ("nova-lite", "Nova Lite"),
    ("nova-micro", "Nova Micro"),
    ("nova-pro", "Nova Pro"),
    ("palmyra-x4", "Palmyra X4"),
    ("palmyra-x5", "Palmyra X5"),
    ("pegasus-1-2", "Pegasus v1.2"),
    ("pegasus-1-5", "Pegasus v1.5"),
    ("pixtral-large-2502", "Pixtral Large (25.02)"),
    ("qwen3-235b-a22b-2507", "Qwen3 235B A22B 2507"),
    ("qwen3-32b", "Qwen3 32B (dense)"),
    ("qwen3-coder-30b-a3b", "Qwen3-Coder-30B-A3B-Instruct"),
    ("qwen3-coder-480b-a35b", "Qwen3 Coder 480B A35B Instruct"),
    ("qwen3-next-80b-a3b", "Qwen3 Next 80B A3B"),
    ("qwen3-vl-235b-a22b", "Qwen3 VL 235B A22B"),
    ("r1", "DeepSeek-R1"),
    ("v3", "DeepSeek-V3.1"),
    ("v3.2", "DeepSeek V3.2"),
    ("voxtral-mini-3b-2507", "Voxtral Mini 3B 2507"),
    ("voxtral-small-24b-2507", "Voxtral Small 24B 2507"),
];

/// The part of a model id that names the model: no region, no provider, no
/// revision. `us.anthropic.claude-sonnet-4-5-20250929-v1:0` is
/// `claude-sonnet-4-5-20250929`.
fn stem(id: &str) -> &str {
    let id = bare(id);
    id.rsplit_once("-v")
        .filter(|(_, rev)| !rev.is_empty() && rev.bytes().all(|b| b.is_ascii_digit()))
        .map_or(id, |(head, _)| head)
}

/// A model id without its provider path, region and provider words, or `:` suffix:
/// `amazon-bedrock/us.meta.llama3-3-70b-instruct-v1:0:128k` is
/// `llama3-3-70b-instruct-v1`.
fn bare(id: &str) -> &str {
    // OpenCode leads with its provider: `amazon-bedrock/us.moonshotai.kimi-k3.1`.
    let mut id = id.rsplit('/').next().unwrap_or(id);
    // Region and provider lead in dotted words; a version carries digits.
    while let Some((word, rest)) = id.split_once('.')
        && word.chars().all(|c| c.is_ascii_alphabetic())
    {
        id = rest;
    }
    id.split(':').next().unwrap_or(id)
}

/// Name a model the way it is presented: `claude-fable-5-1` is Fable 5.1 and
/// `us.openai.gpt-5.6-sol` is GPT-5.6 Sol. [`NAMES`] answers first. An id it does
/// not carry is spelled from its own words, so a model newer than the table is
/// named too, and the vendor word leads only when the id does not say the family.
/// An id of no family cones knows shows its [`bare`] words, without the region and
/// provider words, and a bare alias a job writes by hand stands as written.
pub fn model(id: &str) -> String {
    let (base, window) = id
        .split_once("[1m]")
        .map_or((id, ""), |(b, _)| (b, " (1M)"));
    let base = stem(base);
    if let Some((_, name)) = NAMES.iter().find(|(k, _)| *k == base) {
        // The row already shows the harness, so the column need not say Claude twice.
        return name.strip_prefix("Claude ").unwrap_or(name).to_owned() + window;
    }
    let capitalize = |w: &str| match w.chars().next() {
        Some(c) => c.to_uppercase().to_string() + &w[c.len_utf8()..],
        None => String::new(),
    };
    let (mut family, mut version, mut rest) = (None, Vec::new(), Vec::new());
    for word in base.split('-').filter(|w| !w.is_empty()) {
        let digits = |w: &str| w.bytes().all(|b| b.is_ascii_digit());
        match word {
            "claude" => {}
            "fable" | "opus" | "sonnet" | "haiku" | "gpt" => family = Some(word),
            // A release date is not a version.
            _ if word.len() == 8 && digits(word) => {}
            // `5`, `4o` and `5.6` are versions; `0613` and `16k` are names, and a
            // version leads, so the `1` of `gpt-oss-120b-1` is a revision.
            _ if rest.is_empty()
                && word.starts_with(|c: char| c.is_ascii_digit())
                && (word.len() <= 2 || word.contains('.')) =>
            {
                version.push(word);
            }
            _ => rest.push(word),
        }
    }
    // A family word on its own is an alias, not a model: `sonnet` stays `sonnet`.
    let Some(family) = family.filter(|_| !version.is_empty() || !rest.is_empty()) else {
        // `-v2` is the model's own generation when no table row says otherwise.
        return bare(id.split("[1m]").next().unwrap_or(id)).to_owned() + window;
    };
    let version = version.join(".");
    // Claude spaces its version off the family, GPT carries it in the name.
    let head = match (family, version.is_empty()) {
        ("gpt", true) => "GPT".to_owned(),
        ("gpt", false) => format!("GPT-{version}"),
        (_, true) => capitalize(family),
        (_, false) => format!("{} {version}", capitalize(family)),
    };
    [head]
        .into_iter()
        .chain(rest.into_iter().map(capitalize))
        .collect::<Vec<_>>()
        .join(" ")
        + window
}

/// The row's model, and a pending change as `running → next` without the words both share.
pub fn row_model(s: &Session) -> String {
    let Some(now) = s.model.as_deref().map(model) else {
        return "-".into();
    };
    let Some(next) = s.next_model.as_deref().map(model) else {
        return now;
    };
    let same = now
        .char_indices()
        .zip(next.chars())
        .take_while(|((_, a), b)| a == b)
        .filter(|((_, c), _)| matches!(c, ' ' | '-'))
        .last()
        .map_or(0, |((i, _), _)| i + 1);
    format!("{now} → {}", &next[same..])
}

pub fn tilde(path: &Path) -> String {
    dirs::home_dir()
        .and_then(|h| path.strip_prefix(h).ok())
        .map_or_else(
            || path.display().to_string(),
            |rest| format!("~/{}", rest.display()),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// pi retitles itself and its environment can no longer be read, so an end to end test of
    /// a pi client in a second home would need a process whose home nobody can read: it would
    /// wait out `HIDDEN_ENVIRONMENT_WAIT` and show on every dashboard on the machine meanwhile.
    /// The ways merging the passes can go wrong, each asserted below:
    /// the bare row from a home without the client's records survives beside the named one;
    /// the named row is dropped because a bare one came first;
    /// a client no home names loses every row, or keeps one per home;
    /// a row with no process, such as a daemon thread or a settled session, is dropped;
    /// two clients are merged because their rows look alike.
    #[test]
    fn a_client_listed_by_several_homes_keeps_the_row_of_the_home_that_names_it() {
        let row = |id: &str, pid: Option<u32>, transcript: Option<&str>| -> Session {
            serde_json::from_value(serde_json::json!({
                "session_id": id, "harness": "pi", "cwd": "/src/one", "state": "-",
                "pid": pid, "transcript_path": transcript,
            }))
            .unwrap()
        };
        let mut found = vec![
            row("pi-7", Some(7), None),
            row("pi-8", Some(8), None),
            row("thread", None, None),
            row("named", Some(7), Some("/task/sessions/a.jsonl")),
            row("pi-8", Some(8), None),
            row("settled", None, Some("/task/sessions/b.jsonl")),
            row("pi-9", Some(9), None),
        ];
        one_row_per_client(&mut found);
        let ids: Vec<_> = found.iter().map(|s| s.session_id.as_str()).collect();
        assert_eq!(ids, ["pi-8", "thread", "named", "settled", "pi-9"]);
    }

    #[test]
    fn statusline_effort_follows_the_declared_pointer_and_is_absent_without_one() {
        let source = crate::harness::spec(crate::config::HarnessKind::Claude)
            .transcript
            .statusline
            .as_ref()
            .expect("claude declares a statusline source");
        assert_eq!(source.effort_pointer.as_deref(), Some("/effort/level"));
        let d = tempfile::tempdir().unwrap();
        let home = d.path();
        fs::create_dir(home.join(&source.directory)).unwrap();
        let write = |id: &str, body: &str| {
            fs::write(
                home.join(&source.directory).join(format!("{id}.json")),
                body,
            )
            .unwrap();
        };
        write("reported", r#"{"effort":{"level":"high"}}"#);
        write(
            "silent",
            r#"{"context_window":{"context_window_size":200000}}"#,
        );
        write("wrong-shape", r#"{"effort":{"level":7}}"#);
        assert_eq!(
            statusline_values(home, "reported").2.as_deref(),
            Some("high")
        );
        assert_eq!(statusline_values(home, "silent").2, None);
        assert_eq!(
            statusline_values(home, "wrong-shape").2,
            None,
            "a level that is not a string is not an effort"
        );
        assert_eq!(statusline_values(home, "never-written").2, None);

        // Entering a worktree mid-session moves only the reported folder, not the registry.
        write(
            "entered",
            r#"{"workspace":{"current_dir":"/repo/.claude/worktrees/w"}}"#,
        );
        let registry = serde_json::json!({"kind": "bg", "cwd": "/repo"});
        let job = serde_json::json!({"cwd": "/repo"});
        let s = build(home, "entered", &registry, &job, None, false);
        assert_eq!(s.cwd, Path::new("/repo"), "it keeps its launch heading");
        assert_eq!(s.dir(), Path::new("/repo/.claude/worktrees/w"));
        let s = build(home, "silent", &registry, &job, None, false);
        assert_eq!(s.moved_to, None, "no reported folder, no move");
    }

    #[test]
    fn before_a_statusline_write_the_transcript_places_a_session_in_its_worktree() {
        use std::io::Write;
        let d = tempfile::tempdir().unwrap();
        let home = d.path();
        let (repo, tree) = ("/repo", "/repo/.claude/worktrees/w");
        let id = "0a0a0a0a-0a0a-4a0a-8a0a-0a0a0a0a0a0a";
        let line = |cwd: &str| {
            format!(r#"{{"type":"user","cwd":"{cwd}","timestamp":"2026-09-23T13:44:00Z"}}"#)
        };
        // Claude 2.1.280 lines as EnterWorktree writes them: the markers carry no cwd.
        let entered = [
            line(repo),
            format!(r#"{{"type":"relocated","sessionId":"{id}","relocatedCwd":"{tree}"}}"#),
            format!(r#"{{"type":"worktree-state","worktreeSession":{{"originalCwd":"{repo}","worktreePath":"{tree}"}}}}"#),
            line(tree),
        ]
        .join("\n");
        let transcript = |cwd: &str| {
            let folder = crate::harness::spec(crate::config::HarnessKind::Claude)
                .transcript
                .live_path(home)
                .join(cwd.replace(|c: char| !c.is_ascii_alphanumeric(), "-"));
            fs::create_dir_all(&folder).unwrap();
            let path = folder.join(format!("{id}.jsonl"));
            fs::write(&path, format!("{entered}\n")).unwrap();
            path
        };
        let job = serde_json::json!({"cwd": repo});
        let folders = |registry: &str| {
            let v = serde_json::json!({"kind": "bg", "cwd": registry});
            let s = build(home, id, &v, &job, None, true);
            (s.cwd.clone(), s.dir().to_owned())
        };

        // The registry follows the relocated transcript into the worktree.
        let relocated = transcript(tree);
        assert_eq!(folders(tree), (repo.into(), tree.into()));
        // A registry left at the launch folder still finds the worktree in the transcript.
        let unmoved = transcript(repo);
        assert_eq!(folders(repo), (repo.into(), tree.into()));

        // ExitWorktree writes the launch folder again, and the move ends.
        for path in [relocated, unmoved] {
            let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
            writeln!(file, "{}", line(repo)).unwrap();
        }
        assert_eq!(folders(tree), (repo.into(), repo.into()));
        assert_eq!(folders(repo), (repo.into(), repo.into()));
    }

    #[test]
    fn a_model_id_is_shown_under_the_name_it_is_presented_by() {
        for (id, shown) in [
            // Bedrock's own name for it, in any region and any revision.
            ("claude-fable-5-1", "Fable 5.1"),
            ("claude-opus-5", "Opus 5"),
            ("claude-opus-5[1m]", "Opus 5 (1M)"),
            ("claude-haiku-4-5-20251001", "Haiku 4.5"),
            ("us.anthropic.claude-sonnet-4-5-20250929-v1:0", "Sonnet 4.5"),
            ("openai.gpt-6-astra", "GPT-6 Astra"),
            ("us.openai.gpt-5.6-sol", "GPT-5.6 Sol"),
            ("amazon-bedrock/us.moonshotai.kimi-k3.1", "Kimi K3.1"),
            (
                "meta.llama3-3-70b-instruct-v1:0:128k",
                "Llama 3.3 70B Instruct",
            ),
            ("amazon.nova-pro-v1:0", "Nova Pro"),
            ("deepseek.r1-v1:0", "DeepSeek-R1"),
            ("openai.gpt-oss-120b-1:0", "gpt-oss-120b"),
            // Bedrock's own name loses to the id here, so the id's own words stand.
            ("google.gemma-3-27b-it", "gemma-3-27b-it"),
            ("nvidia.nemotron-nano-9b-v2", "nemotron-nano-9b-v2"),
            // A model newer than the table and of no family cones spells.
            ("amazon-bedrock/us.moonshotai.kimi-k4", "kimi-k4"),
            ("openrouter/z-ai/glm-6", "glm-6"),
            // Not a model Bedrock serves: spelled from the id's own words.
            ("gpt-5-codex", "GPT-5 Codex"),
            ("claude-opus-6", "Opus 6"),
            ("claude-3-5-sonnet-20241022", "Sonnet 3.5"),
            ("claude-3-7-sonnet-latest", "Sonnet 3.7 Latest"),
            ("gpt-4o", "GPT-4o"),
            // A snapshot and a window are names, not versions, and never join one.
            ("gpt-4-0613", "GPT-4 0613"),
            ("gpt-3.5-turbo-16k", "GPT-3.5 Turbo 16k"),
            // Nothing to name: the harness's own word for it stands.
            ("o3", "o3"),
            ("sonnet", "sonnet"),
            ("gpt", "gpt"),
        ] {
            assert_eq!(model(id), shown, "{id}");
        }
    }

    #[test]
    fn the_sparkline_counts_what_the_transcript_wrote_and_scales_to_its_bound() {
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("t.jsonl");
        fs::write(&transcript, concat!(
            "{\"type\":\"user\",\"timestamp\":\"2026-09-15T10:00:00Z\",\"message\":{\"content\":\"go\"}}\n",
            "{\"type\":\"assistant\",\"timestamp\":\"2026-09-15T10:00:05Z\",\"message\":{\"id\":\"m1\",\"model\":\"claude-fable-5-1\",\"usage\":{\"input_tokens\":10,\"output_tokens\":40},\"content\":[{\"type\":\"text\",\"text\":\"ok\"}]}}\n",
            "{\"type\":\"assistant\",\"timestamp\":\"2026-09-15T10:00:06Z\",\"message\":{\"id\":\"m1\",\"model\":\"claude-fable-5-1\",\"usage\":{\"input_tokens\":10,\"output_tokens\":40},\"content\":[{\"type\":\"tool_use\",\"name\":\"Read\"},{\"type\":\"tool_use\",\"name\":\"Grep\"}]}}\n",
            "{\"type\":\"user\",\"timestamp\":\"2026-09-15T10:04:00Z\",\"message\":{\"content\":[{\"type\":\"tool_result\"}]}}\n",
        )).unwrap();
        let r = report(&transcript).unwrap();
        let sum = |f: fn(&Activity) -> u64| r.activity.iter().map(f).sum::<u64>();
        assert_eq!(r.activity.len(), 4, "one entry per timestamped line");
        assert_eq!(sum(|a| a.messages), 1, "a streamed message counts once");
        assert_eq!(sum(|a| a.tools), 2, "each tool_use block counts");
        assert_eq!(sum(|a| a.tokens_out), 40);

        let now = "2026-09-15T10:05:00Z".parse::<DateTime<Utc>>().unwrap();
        let spark = |metric: &str, bound: &str| crate::config::Activity {
            bars: 6,
            bucket: "1m".into(),
            metric: metric.into(),
            bound: bound.into(),
        };
        assert_eq!(
            buckets(&r.activity, &spark("lines", "fleet"), now),
            [3, 0, 0, 0, 1, 0]
        );
        assert_eq!(
            buckets(&r.activity, &spark("tools", "fleet"), now),
            [2, 0, 0, 0, 0, 0]
        );
        assert_eq!(
            buckets(&r.activity, &spark("tokens", "fleet"), now),
            [40, 0, 0, 0, 0, 0]
        );
        let at = |s: &str| s.parse::<DateTime<Utc>>().unwrap();
        assert_eq!(
            buckets(
                &r.activity,
                &spark("lines", "fleet"),
                at("2026-09-15T10:05:59Z")
            ),
            [3, 0, 0, 0, 1, 0],
            "the edges do not slide with the reload"
        );
        assert_eq!(
            buckets(
                &r.activity,
                &spark("lines", "fleet"),
                at("2026-09-15T10:06:00Z")
            ),
            [0, 0, 0, 1, 0, 0]
        );

        assert_eq!(bars(&[0.0, 1.0, 2.0, 4.0, 8.0], 8.0), "▁▁▂▄▇");
        assert_eq!(
            bars(&[3.0, 30.0], 10.0),
            "▃▇",
            "over a fixed bound draws full, and full stops short of the row above"
        );

        let session = |id: &str| -> Session {
            serde_json::from_value(serde_json::json!({
                "session_id": id, "cwd": "/x", "state": "idle"
            }))
            .unwrap()
        };
        let mut a = session("a");
        a.activity = r.activity.clone();
        let mut b = session("b");
        b.activity = vec![Activity::at("2026-09-15T10:04:30Z".parse().unwrap()); 30];
        let rows = |bound: &str| {
            let s = sparklines(&[a.clone(), b.clone()], &spark("lines", bound), now);
            (s["a"].clone(), s["b"].clone())
        };
        assert_eq!(
            rows("fleet"),
            ("▁▁▁▁▁▁".into(), "▁▁▁▁▇▁".into()),
            "one scale: a's few lines are a sliver of b's 30"
        );
        assert_eq!(
            rows("row"),
            ("▇▁▁▁▃▁".into(), "▁▁▁▁▇▁".into()),
            "each row to its own peak"
        );
        assert_eq!(
            rows("4"),
            ("▆▁▁▁▂▁".into(), "▁▁▁▁▇▁".into()),
            "a fixed count fills a bar"
        );
        assert_eq!(
            rows("log").0,
            "▃▁▁▁▂▁",
            "log lifts the quiet row above the sliver fleet gave it"
        );
    }

    #[test]
    fn an_unnamed_claude_session_uses_its_first_instruction_until_named() {
        let dir = tempfile::tempdir().unwrap();
        let registry = dir.path().join("sessions");
        let project = dir.path().join("projects/-src-example");
        fs::create_dir_all(&registry).unwrap();
        fs::create_dir_all(&project).unwrap();
        let id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        let path = registry.join("session.json");
        let mut entry = serde_json::json!({
            "pid": std::process::id(), "sessionId": id, "cwd": "/src/example",
            "kind": "bg", "name": "aaaaaaaa", "jobId": "aaaaaaaa", "status": "idle"
        });
        fs::write(&path, entry.to_string()).unwrap();
        let transcript = project.join(format!("{id}.jsonl"));
        fs::write(&transcript, concat!(
            "{\"type\":\"user\",\"isMeta\":true,\"message\":{\"content\":\"environment instructions\"}}\n",
            "{\"type\":\"user\",\"message\":{\"content\":[{\"type\":\"tool_result\",\"text\":\"tool output\"}]}}\n",
            "{\"type\":\"user\",\"message\":{\"content\":\"\\ninstall push clear worktrees\\nextra detail\"}}\n"
        )).unwrap();
        assert_eq!(
            sessions(dir.path()).unwrap()[0].title.as_deref(),
            Some("install push clear worktrees")
        );
        entry["name"] = Value::String("Publish the dashboard".into());
        fs::write(&path, entry.to_string()).unwrap();
        assert_eq!(
            sessions(dir.path()).unwrap()[0].title.as_deref(),
            Some("Publish the dashboard")
        );
    }

    /// A fork Claude made on its own, with no cones fork operation behind it, still reports its
    /// parent: the records it copied keep the session they were written with.
    #[test]
    fn a_claude_fork_reports_the_parent_its_copied_records_name() {
        let dir = tempfile::tempdir().unwrap();
        let registry = dir.path().join("sessions");
        let project = dir.path().join("projects/-src-example");
        fs::create_dir_all(&registry).unwrap();
        fs::create_dir_all(&project).unwrap();
        let parent = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        let child = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
        for id in [parent, child] {
            fs::write(
                registry.join(format!("{id}.json")),
                serde_json::json!({
                    "pid": std::process::id(), "sessionId": id, "cwd": "/src/example",
                    "kind": "interactive", "status": "idle"
                })
                .to_string(),
            )
            .unwrap();
        }
        let record = |named: &str, text: &str| {
            format!(
                "{{\"type\":\"user\",\"session_id\":\"{named}\",\"message\":{{\"content\":\"{text}\"}}}}\n"
            )
        };
        fs::write(
            project.join(format!("{parent}.jsonl")),
            record(parent, "first prompt"),
        )
        .unwrap();
        fs::write(
            project.join(format!("{child}.jsonl")),
            record(parent, "first prompt") + &record(child, "a new turn"),
        )
        .unwrap();
        let rows = sessions(dir.path()).unwrap();
        let parentage: Vec<(&str, Option<&str>)> = rows
            .iter()
            .map(|s| (s.session_id.as_str(), s.forked_from.as_deref()))
            .collect();
        assert_eq!(parentage, [(parent, None), (child, Some(parent))]);
    }

    #[test]
    fn control_lookup_does_not_read_a_blocked_transcript() {
        use std::{ffi::CString, os::unix::ffi::OsStrExt, sync::mpsc, time::Duration};
        let dir = tempfile::tempdir().unwrap();
        let registry = dir.path().join("sessions");
        let job = dir.path().join("jobs/aaaaaaaa");
        fs::create_dir_all(&registry).unwrap();
        fs::create_dir_all(&job).unwrap();
        let pipe = dir.path().join("transcript.fifo");
        let raw = CString::new(pipe.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(raw.as_ptr(), 0o600) }, 0);
        let id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        fs::write(
            registry.join("entry.json"),
            serde_json::json!({
                "pid": std::process::id(), "sessionId": id, "cwd": "/src/example",
                "kind": "bg", "jobId": "aaaaaaaa", "status": "idle"
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            job.join("state.json"),
            serde_json::json!({"linkScanPath": pipe}).to_string(),
        )
        .unwrap();
        let root = dir.path().to_owned();
        let (tx, rx) = mpsc::channel();
        let task = std::thread::spawn(move || {
            tx.send(control_session(&root, id).unwrap().unwrap().session_id)
                .unwrap();
        });
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), id);
        task.join().unwrap();
    }

    /// The daemon settles a finished background session and drops its registry entry, while
    /// the job record keeps reporting the terminal state until `claude rm`. The row stays.
    #[test]
    fn a_settled_background_job_keeps_a_row_without_a_process() {
        let dir = tempfile::tempdir().unwrap();
        let registry = dir.path().join("sessions");
        let job = dir.path().join("jobs/aaaaaaaa");
        fs::create_dir_all(&registry).unwrap();
        fs::create_dir_all(&job).unwrap();
        fs::write(dir.path().join("jobs/pins.json"), "[]").unwrap();
        let id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        let record = |state: &str| {
            serde_json::json!({
                "state": state, "tempo": "idle", "sessionId": id, "cwd": "/src/example",
                "name": "model bars", "detail": "opened the report",
            })
            .to_string()
        };
        fs::write(job.join("state.json"), record("done")).unwrap();
        let rows = sessions(dir.path()).unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        let s = &rows[0];
        assert_eq!(
            (s.state.as_str(), s.pid, s.kind.as_deref()),
            ("done", None, Some("bg"))
        );
        assert_eq!(s.cwd, Path::new("/src/example"));
        assert_eq!(s.session_id, id);
        assert_eq!(s.title.as_deref(), Some("model bars"));
        assert_eq!(s.last.as_deref(), Some("opened the report"));
        assert_eq!(
            control_session(dir.path(), id).unwrap().map(|s| s.pid),
            Some(None),
            "an action finds it by id, so `claude rm` can remove the record"
        );
        // While the session lives, its registry row is the only one.
        let entry = registry.join("entry.json");
        fs::write(
            &entry,
            serde_json::json!({
                "pid": std::process::id(), "sessionId": id, "cwd": "/src/example",
                "kind": "bg", "jobId": "aaaaaaaa", "status": "idle"
            })
            .to_string(),
        )
        .unwrap();
        let rows = sessions(dir.path()).unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert!(rows[0].pid.is_some(), "the live row, not the record");
        fs::remove_file(&entry).unwrap();
        // A record a crash left mid-turn stays listed at its last report, as `claude agents`
        // lists it.
        let blocked = serde_json::json!({
            "state": "blocked", "tempo": "blocked", "sessionId": id, "cwd": "/src/example",
        });
        fs::write(job.join("state.json"), blocked.to_string()).unwrap();
        let rows = sessions(dir.path()).unwrap();
        assert_eq!(
            (rows.len(), rows[0].state.as_str(), rows[0].pid),
            (1, "blocked", None)
        );
        for terminal in ["failed", "stopped"] {
            fs::write(job.join("state.json"), record(terminal)).unwrap();
            assert_eq!(sessions(dir.path()).unwrap()[0].state, terminal);
        }
        // `claude rm` removes the record and the row with it.
        fs::remove_dir_all(&job).unwrap();
        assert!(sessions(dir.path()).unwrap().is_empty());
    }

    #[test]
    fn a_job_still_taking_turns_is_working_however_the_registry_rests() {
        let word = |job: Value, status| super::state(&job, status);
        let job = |state, tempo| serde_json::json!({"state": state, "tempo": tempo});
        assert_eq!(
            word(job("working", "idle"), "idle"),
            "idle",
            "a job that says working while nothing runs is waiting on someone else"
        );
        let mut tasked = job("working", "idle");
        tasked["inFlight"] = serde_json::json!({"tasks": 1, "queued": 0, "kinds": ["bash"]});
        assert_eq!(
            word(tasked, "idle"),
            "active",
            "in-flight work keeps it working"
        );
        assert_eq!(word(job("working", "idle"), "busy"), "active");
        assert_eq!(word(job("working", "active"), "idle"), "active");
        assert_eq!(
            word(job("blocked", "active"), "idle"),
            "active",
            "a job's own blocked is not needs input; the tempo and the registry say that"
        );
        assert_eq!(word(job("blocked", "blocked"), "idle"), "blocked");
        assert_eq!(word(job("working", "active"), "waiting"), "blocked");
        assert_eq!(word(job("done", "idle"), "idle"), "done");
        assert_eq!(word(job("failed", "idle"), "idle"), "failed");
        assert_eq!(
            word(job("done", "active"), "idle"),
            "active",
            "a tempo still active means the turn goes on, whatever the state says"
        );
        let mut waking = job("done", "idle");
        waking["selfWake"] = true.into();
        assert_eq!(
            word(waking.clone(), "idle"),
            "idle",
            "a job that wakes itself has another turn coming, so it is not done"
        );
        assert_eq!(word(waking, "busy"), "active");
        let mut routine = job("done", "idle");
        routine["routine"] = serde_json::json!({"id": "nightly"});
        assert_eq!(word(routine, "idle"), "idle");
        // Claude Code 2.1.280's record for a finished job sleeping on a fallback wake.
        let mut sleeping = job("done", "idle");
        sleeping["inFlight"] = serde_json::json!({
            "tasks": 1, "queued": 0, "kinds": ["session_cron"], "drainableMonitors": 0,
            "wake": {"at": 1790146440000u64, "reason": "fallback", "fires": 0}
        });
        assert_eq!(
            word(sleeping.clone(), "idle"),
            "idle",
            "a scheduled wake is not work"
        );
        sleeping["inFlight"]["kinds"] = serde_json::json!(["session_cron", "bash"]);
        assert_eq!(word(sleeping.clone(), "idle"), "active");
        // Claude Code 2.1.280's record for a finished job whose monitor still runs.
        let mut watching = job("done", "active");
        watching["inFlight"] = serde_json::json!({
            "tasks": 1, "queued": 0, "kinds": ["monitor"], "drainableMonitors": 0
        });
        assert_eq!(
            word(watching.clone(), "idle"),
            "idle",
            "a monitor waiting to report is not a turn"
        );
        // Claude Code 2.1.332's record for a finished job watching an Artifact's comments.
        let mut commenting = job("done", "idle");
        commenting["inFlight"] = serde_json::json!({
            "tasks": 1, "queued": 0, "kinds": ["artifact_watch"], "drainableMonitors": 1
        });
        assert_eq!(
            word(commenting, "idle"),
            "idle",
            "a watch on Artifact comments is not a turn"
        );
        assert_eq!(word(watching.clone(), "busy"), "active");
        watching["state"] = "working".into();
        assert_eq!(
            word(watching, "idle"),
            "active",
            "an active job mid-turn beside its monitor is working"
        );
        sleeping["inFlight"]["kinds"] = serde_json::json!(["session_cron"]);
        sleeping["inFlight"]["queued"] = 1.into();
        assert_eq!(
            word(sleeping, "idle"),
            "active",
            "a queued prompt is a turn coming now"
        );
        let mut stopped = job("stopped", "idle");
        stopped["selfWake"] = true.into();
        assert_eq!(
            word(stopped, "idle"),
            "stopped",
            "the wake only spares a job that finished well"
        );
        assert_eq!(
            word(Value::Null, "idle"),
            "idle",
            "a session with no job of its own is the registry's word"
        );
        assert_eq!(word(Value::Null, "waiting"), "blocked");
        assert_eq!(word(Value::Null, "surprising"), "surprising");
    }

    #[test]
    fn a_title_the_user_set_beats_the_generated_one_and_rename_writes_it() {
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("t.jsonl");
        fs::write(
            &transcript,
            concat!(
                "{\"type\":\"custom-title\",\"customTitle\":\"Mine\"}\n",
                "{\"type\":\"ai-title\",\"aiTitle\":\"Generated later\"}\n"
            ),
        )
        .unwrap();
        assert_eq!(tail(&transcript, 1).0.as_deref(), Some("Mine"));
        let session = Session {
            session_id: "s1".into(),
            harness: "claude".into(),
            kind: None,
            cwd: dir.path().to_owned(),
            state: "idle".into(),
            started: None,
            last_activity: None,
            next_model: None,
            model: None,
            pid: None,
            transcript_path: Some(transcript.clone()),
            tokens_in: None,
            tokens_out: None,
            context_tokens: None,
            context_window: None,
            cost_usd: None,
            cost_info: None,
            title: Some("Mine".into()),
            last: None,
            effort: None,
            bypass: None,
            usage: None,
            tasks: None,
            plan: None,
            coordinator: false,
            remote_control: false,
            forked_from: None,
            forked_from_harness: None,
            launched_by: None,
            activity: Vec::new(),
            moved_to: None,
            t3_identity: None,
            native_id: None,
        };
        assert!(rename(&session, "  ").is_err(), "a blank title is refused");
        rename(&session, " Ours ").unwrap();
        assert_eq!(tail(&transcript, 1).0.as_deref(), Some("Ours"));
        let codex = Session {
            harness: "codex".into(),
            ..session
        };
        assert!(
            rename(&codex, "x").is_err(),
            "codex threads are named in codex"
        );
    }

    /// A client started against another home is another fleet's. The README capture starts
    /// twelve of them, and without this they arrive as rows with a command line and nothing else:
    /// no state, model or activity, because those records live in a home cones never opens.
    #[test]
    fn a_client_in_a_foreign_home_is_not_this_fleet() {
        let kind = crate::config::HarnessKind::Codex;
        let home = &crate::harness::spec(kind).home;
        assert_eq!(
            home.of_process(
                "codex -C /tmp/capture/projects/api Deduplicate events \
                 HOME=/tmp/capture CODEX_HOME=/tmp/capture/.codex TERM=xterm"
            )
            .as_deref(),
            Some(Path::new("/tmp/capture/.codex")),
            "the home the process names, not this machine's"
        );
        // With no override the home sits beside the Claude directory of that process's own home.
        assert_eq!(
            home.of_process("codex HOME=/tmp/capture TERM=xterm")
                .as_deref(),
            Some(Path::new("/tmp/capture/.codex"))
        );
        // A prompt that names the variable cannot claim a home: the command line read without
        // `-E` says where the environment begins.
        let argv = "codex -C /tmp/capture CODEX_HOME=/spoofed";
        assert_eq!(
            environment(&format!("{argv} HOME=/tmp/capture"), argv)
                .and_then(|env| home.of_process(env))
                .as_deref(),
            Some(Path::new("/tmp/capture/.codex"))
        );
        assert_eq!(
            home.of_process("codex --remote unix:///run/s prompt"),
            None,
            "an environment ps did not print names no home"
        );
        // Each definition states its own home, so the rule needs no per-harness code.
        assert_eq!(
            crate::harness::spec(crate::config::HarnessKind::Opencode)
                .home
                .of_process("opencode HOME=/tmp/capture XDG_DATA_HOME=/tmp/capture/xdg")
                .as_deref(),
            Some(Path::new("/tmp/capture/xdg/opencode"))
        );
        // Against the live table: this process runs against the home this fleet reads, and
        // launchd is a platform binary whose environment macOS hides. A hidden environment
        // keeps the process, because it must never empty the fleet.
        let me = std::process::id();
        let first = home.resolve(&claude_dir().unwrap());
        assert!(own_home_processes("/bin/ps", kind, &first, &[me]).contains(&me));
        assert!(own_home_processes("/bin/ps", kind, &first, &[1]).contains(&1));
    }

    // A test fixture started through the `/usr/bin/python3` shim is a platform binary until it
    // execs the real interpreter, and its hidden environment kept it: two fixture pi
    // clients flickered through the owner's dashboard for one refresh during another gate.
    // The table pads `lstart`, and an untrimmed command line never matched the `-E` read, so
    // no environment was ever consulted.
    #[test]
    fn a_pid_that_changed_or_went_between_the_reads_waits_for_the_next_pass() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let ps = dir.path().join("ps");
        let now = Utc::now().format("%a %b %e %H:%M:%S %Y");
        fs::write(
            &ps,
            format!(
                "#!/bin/sh\ncase \"$1\" in\n\
                 -axww) printf '%s\\n' \
                 '4201 1 0.0 0 Wed Sep 23 16:00:00 2026    python3 /x/pi -- words' \
                 '4202 1 0.0 0 Wed Sep 23 16:00:00 2026    pi' \
                 '4203 1 0.0 0 Wed Sep 23 16:00:00 2026    pi' \
                 '4204 1 0.0 0 {now}    pi' ;;\n\
                 *) printf '%s\\n' '4201 Python /x/pi -- words' '4203 pi' '4204 pi' ;;\nesac\n"
            ),
        )
        .unwrap();
        fs::set_permissions(&ps, fs::Permissions::from_mode(0o755)).unwrap();
        let own = own_home_processes(
            ps.to_str().unwrap(),
            crate::config::HarnessKind::Pi,
            &crate::pi::home(&claude_dir().unwrap()),
            &[4201, 4202, 4203, 4204],
        );
        assert_eq!(
            own,
            HashSet::from([4203]),
            "re-exec'd, gone and freshly hidden pids wait; a hidden environment that has run \
             for a while still keeps its pid"
        );
        // The only pid listed went: `ps` printed nothing, which is not a failed read. A fixture
        // OpenCode client that exited this way flickered through the owner's dashboard.
        let alone = own_home_processes(
            ps.to_str().unwrap(),
            crate::config::HarnessKind::Pi,
            &crate::pi::home(&claude_dir().unwrap()),
            &[4202],
        );
        assert!(alone.is_empty(), "{alone:?}");
    }

    /// `lstart` is locale text. Under a non-English `LANG` ps prints its own month names, so
    /// `Fri Sep 18 17:07:16 2026` arrives as something the harness's recorded start can never
    /// equal, `session` drops every row and the whole fleet reads empty. The suite itself runs
    /// under C, so only a ps that reports the locale it was handed can catch this.
    #[test]
    fn the_process_table_is_read_in_one_locale_whatever_the_machine_speaks() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let ps = dir.path().join("ps");
        fs::write(&ps, "#!/bin/sh\necho \"1 $LC_ALL $TZ\"\n").unwrap();
        fs::set_permissions(&ps, fs::Permissions::from_mode(0o755)).unwrap();
        let ps = ps.to_str().unwrap();
        assert_eq!(
            process_table(ps).unwrap().trim(),
            format!("1 {PS_LOCALE} UTC"),
            "the whole table is read in one locale and one timezone"
        );
        assert_eq!(
            environments(ps, "1").unwrap().get(&1).map(|e| e.trim()),
            Some(PS_LOCALE),
            "and so is the environment read, or a non-ASCII command line is spelled two ways"
        );
        assert_eq!(
            starts_from(ps, [1u64].into_iter())
                .unwrap()
                .get(&1)
                .map(String::as_str),
            Some(format!("{PS_LOCALE} UTC").as_str()),
            "and so are the starts of named pids"
        );
    }

    // The aggregate cost of a refresh is the point of the shared table: four native adapters
    // once cost four whole-table reads each pass, and several dashboards multiplied that.
    #[test]
    fn a_pass_reads_the_whole_table_once_and_shares_the_failure_too() {
        crate::observe::reset();
        let first = pass_table("/bin/ps").unwrap();
        for _ in 0..5 {
            let again = pass_table("/bin/ps").unwrap();
            assert_eq!(*again, *first, "every adapter sees the same observation");
        }
        let counts = crate::observe::snapshot()[crate::observe::op::PROCESS_TABLE];
        assert_eq!(
            (counts.spawns, counts.shared, counts.failures),
            (1, 5, 0),
            "one acquisition, five reuses"
        );

        crate::observe::reset();
        assert!(pass_table("/bin/ps").is_ok(), "a new pass reads again");
        assert_eq!(
            crate::observe::spawns_of(crate::observe::op::PROCESS_TABLE),
            1
        );

        crate::observe::reset();
        for _ in 0..4 {
            assert!(
                pass_table("/nonexistent/ps").is_err(),
                "an unreadable table stays an error for every adapter in the pass"
            );
        }
        let counts = crate::observe::snapshot()[crate::observe::op::PROCESS_TABLE];
        assert_eq!(
            (counts.spawns, counts.shared, counts.failures),
            (1, 3, 1),
            "a failure is shared as well, so four adapters are not four retries"
        );
        crate::observe::reset();
    }

    // An empty table is how a pid is reported dead, so a table that could not be read must not
    // become one: it would report every session on the machine as gone, and harness.md's rule is
    // that an unreported value is absent rather than guessed.
    #[test]
    fn an_unreadable_process_table_is_an_error_not_an_empty_fleet() {
        let me = u64::from(std::process::id());
        assert!(
            starts_from("/nonexistent/ps", [me].into_iter()).is_err(),
            "a ps that cannot run is an error, not an empty table"
        );
        assert!(
            starts_from("/bin/ps", [me].into_iter())
                .unwrap()
                .contains_key(&std::process::id()),
            "the real ps still reports this live process"
        );
        // The other half of the invariant: an empty table is what marks a session dead, which is
        // why the error above must never arrive as one.
        let dir = tempfile::tempdir().unwrap();
        let value = serde_json::json!({
            "pid": std::process::id(), "sessionId": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
            "cwd": "/src/example", "kind": "bg", "status": "idle"
        });
        assert!(
            session(dir.path(), &value, &HashMap::new(), false).is_none(),
            "a pid absent from the table is dropped as dead"
        );
        assert!(
            session(
                dir.path(),
                &value,
                &starts_from("/bin/ps", [me].into_iter()).unwrap(),
                false
            )
            .is_some(),
            "the same entry is live when the table reports its pid"
        );
    }

    /// pi titles itself `pi` before it reads `--version`, so the probe cones runs before every
    /// launch has a session's shape in the table; only who started it tells them apart.
    #[test]
    fn a_probe_cones_runs_is_never_listed_as_a_session() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let pi = dir.path().join("pi");
        let hold = dir.path().join("pi.wait");
        fs::write(&hold, "").unwrap();
        fs::write(
            &pi,
            "#!/usr/bin/python3\nimport os,time\nwhile os.path.exists(__file__+'.wait'): time.sleep(.01)\n",
        )
        .unwrap();
        fs::set_permissions(&pi, fs::Permissions::from_mode(0o755)).unwrap();
        let discovery = &crate::harness::spec(crate::config::HarnessKind::Pi).discovery;
        // Both run against the tempdir as HOME, so the machine's own fleet never lists them.
        let home = dir.path().to_owned();
        let mut session = Command::new(&pi)
            .arg("--version")
            .env("HOME", &home)
            .spawn()
            .unwrap();
        let probe = {
            let pi = pi.clone();
            std::thread::spawn(move || {
                probe(Command::new(pi).arg("--version").env("HOME", home)).unwrap()
            })
        };
        let path = pi.to_string_lossy().into_owned();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let (listed, probe_pid) = loop {
            let table = process_table("/bin/ps").unwrap();
            // The raw table, since the parsed lines are what leave the probe out.
            let probe_pid = table.lines().find_map(|line| {
                let (pid, rest) = line.trim_start().split_once(' ')?;
                let pid: u32 = pid.parse().ok()?;
                (rest.contains(&path) && pid != session.id()).then_some(pid)
            });
            let listed: Vec<_> = discovery.processes(&table).iter().map(|p| p.pid).collect();
            if let Some(pid) = probe_pid
                && listed.contains(&session.id())
            {
                break (listed, pid);
            }
            assert!(std::time::Instant::now() < deadline, "{table}");
        };
        assert!(
            !listed.contains(&probe_pid),
            "the probe cones started is not a session, while the same client started by \
             anyone else is"
        );
        fs::remove_file(hold).unwrap();
        assert!(probe.join().unwrap().status.success());
        assert!(session.wait().unwrap().success());
    }

    // The signal itself is covered end to end by the runner suite, which spawns a
    // harness-named process. Keep this one process-free so it cannot flake.
    #[test]
    fn terminate_refuses_a_pid_that_runs_something_else() {
        assert!(
            terminate(std::process::id(), "codex")
                .unwrap_err()
                .to_string()
                .contains("refusing to signal a reused pid"),
            "a reused pid is left alone"
        );
        assert!(terminate(1, "codex").is_err(), "launchd is never a client");
    }
}
