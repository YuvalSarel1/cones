//! Piece 4: the files under `~/agents`, one pass at a time.
//!
//! Every file but `log` and `inbox` is written whole beside its place and renamed in, so a reader
//! never sees half of one. Nothing is written, read or removed through a symlink: the root is
//! canonical and every call refuses a link anywhere in its path (`*_NOFOLLOW_ANY`). A folder or
//! file is ours only while its owner attribute names its own inode, so a planted or copied one is
//! never adopted, and anything we did not make is left alone, also in place of one of ours.
use super::{Note, Phase, Sender};
use crate::{
    fleet::{Session, State},
    show, transcript,
};
use anyhow::{Context, Result, bail};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::{self, File, Metadata, OpenOptions},
    hash::{DefaultHasher, Hash, Hasher},
    io::{self, Read, Seek, SeekFrom, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, SystemTime},
};

/// A `log` longer than this loses its oldest half.
const CAP: u64 = 1 << 20;
/// Finished agents stay in `done/` this long, and at most this many.
const RECENT: Duration = Duration::from_secs(24 * 3600);
const MOST: usize = 30;
/// `ps` is written at least this often, so its last line says whether anybody still writes it.
const PS_EVERY: Duration = Duration::from_secs(60);
/// In the root of a folder that is ours. `claim` refuses a non-empty folder without it.
pub const MARKER: &str = ".cones-folder";
/// Names at the top that are ours: no agent or draft can have them.
const OURS: [&str; 10] = [
    "help", "ps", "send", "wait", "start", "stop", "ask", "fork", "done", "all",
];
/// What a draft is set up with. `limits` and `allow` are refused, never ignored.
pub const SETTINGS: [&str; 5] = ["folder", "tool", "model", "limits", "allow"];
const FILES: [&str; 5] = ["status", "log", "result", "mail", UNSENT];
pub(super) const UNSENT: &str = "inbox.unsent";

const HELP: &str = "\
Each agent has a numbered folder. Local numbers come first in ps, then HOST/NUMBER.

  cat ~/agents/ps                               who is here
  cat ~/agents/4211/status                      what it is doing; `log` and `result` are there too
  echo \"rebase on main\" >> ~/agents/4211/inbox       tell it something

An `inbox` note is anonymous: the agent can't tell who wrote it, so say so in the note if it
matters. `wait` can miss its answer.

NEED THE ANSWER? Use `send`, which signs the note, and then `wait`. DON'T SLEEP OR POLL: `wait`
ends the moment the answer is there and prints it. Files never wait: while an agent works, its
`result` only says so. Always give the path, ~/agents/wait: plain `wait` is the shell's own.

  ~/agents/send 4211 \"run the tests\" && ~/agents/wait 4211       ask for something, get the answer
  ~/agents/start ~/code/app \"fix the login\"     a new agent; prints its number, for `wait`
  ~/agents/wait                                 waits for local agents you started
  ~/agents/wait -t 600 4211 4305                waits for these, 600 seconds at most
  ~/agents/ask 4211 \"why that fix?\"             asks a copy, without interrupting the agent
  ~/agents/fork 4211 \"try it another way\"       a second agent that knows all the first one knows
  ~/agents/send all \"pull before you push\"      local agents in or under your current folder
  ~/agents/stop 4211                            ends it; its conversation stays

On a host in the settings, run cones folder install there too. Files such as home/4198/status
can lag by a few seconds. If ps says unreachable, check the age before trusting them.
  ~/agents/start home:~/src/app \"fix the flaky test\"
  ~/agents/send home/4198 \"rebase when tests pass\" && ~/agents/wait home/4198
Use HOST/NUMBER for ask, fork and stop too. If a connection breaks during delivery, check
HOST/NUMBER/inbox.unsent and mail before sending again.

A long wait? Run it in the background, if you can, and end your turn: its exit wakes you.
`wait` exits with 0 when done; 1 if the agent failed, is gone, was interrupted or needs its user;
3 if the folder is not installed; 124 when -t ran out.

  ps            every agent in one table            review      a name leads to the number
  4211/status   first line: starting, working, idle, needs you, failed, gone or draft
  4211/log      the conversation so far. It grows: tail -f
  4211/result   the last answer                     4211/mail   who wrote to it, and what
  4211/inbox    append a note; it is picked up within about a second
  4211/inbox.unsent    notes that may not have arrived. Nobody sends them again but you
  done/4198/    finished ones. Sending one a note wakes it up
  review/       made with mkdir: a draft. Write folder, tool and model in it, then a note to
                its inbox starts it
";

/// `STATE_DIR/folder/agents.json`: every agent the folder knows, by session id.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Agents {
    pub agents: BTreeMap<String, Agent>,
    /// Eviction removes the files, never the reservation.
    #[serde(default)]
    retired: BTreeMap<String, u32>,
    /// A stopped job can stay in Claude's roster long after eviction.
    #[serde(default)]
    retired_at: BTreeMap<String, SystemTime>,
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Agent {
    /// Kept for good once given: its pid then, or 100000 and up.
    pub number: Option<u32>,
    pub name: Option<String>,
    pub harness: String,
    /// A client can change conversations without changing processes.
    pub conversation: Option<(PathBuf, String)>,
    pub cwd: PathBuf,
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub t3: bool,
    pub transcript: Option<PathBuf>,
    /// The session that started it, by session id.
    pub parent: Option<String>,
    /// When the folder last saw it in the roster, once it is not there.
    pub ended: Option<SystemTime>,
    /// Transcript bytes shown in `log`, the log's length and inode then.
    pub log: Option<(u64, u64, u64)>,
}

impl Agents {
    /// The agent `id` names: a number, or a name, a live agent's before a finished one's.
    pub fn find(&self, id: &str) -> Option<(&str, &Agent)> {
        let mut all: Vec<_> = self
            .agents
            .iter()
            .filter(|(_, a)| {
                a.number.is_some_and(|n| n.to_string() == id) || a.name.as_deref() == Some(id)
            })
            .collect();
        all.sort_by_key(|(_, a)| a.ended.is_some());
        all.first().map(|(s, a)| (s.as_str(), *a))
    }

    pub fn number(&self, session_id: &str) -> Option<u32> {
        self.agents.get(session_id)?.number
    }
}

fn dir(state: &Path) -> PathBuf {
    state.join("folder")
}

pub fn load(state: &Path) -> Result<Agents> {
    match fs::read(dir(state).join("agents.json")) {
        Ok(bytes) => serde_json::from_slice(&bytes).context("agents.json"),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Agents::default()),
        Err(e) => Err(e).context("agents.json"),
    }
}

/// Change `agents.json` under its lock; written only when `change` changed it.
pub fn update<T>(state: &Path, change: impl FnOnce(&mut Agents) -> Result<T>) -> Result<T> {
    let at = dir(state);
    fs::create_dir_all(&at)?;
    let lock = OpenOptions::new()
        .create(true)
        .append(true)
        .open(at.join("agents.lock"))?;
    lock.lock_exclusive()?;
    let old = load(state)?;
    let mut agents = old.clone();
    let out = change(&mut agents)?;
    if agents != old {
        save(&at, &agents)?;
    }
    Ok(out)
}

fn save(at: &Path, agents: &Agents) -> Result<()> {
    let mut new = tempfile::NamedTempFile::new_in(at)?;
    new.write_all(&serde_json::to_vec_pretty(agents)?)?;
    new.as_file().sync_all()?;
    new.persist(at.join("agents.json"))?;
    Ok(File::open(at)?.sync_all()?)
}

/// Publication and commands allocate from the same map, even before the first pass.
fn remember(root: &Path, agents: &mut Agents, row: &Session) -> Result<u32> {
    let sid = &row.session_id;
    let number = match agents.number(sid).or_else(|| agents.retired.remove(sid)) {
        Some(n) => n,
        None => fresh(root, agents, row)?,
    };
    let a = agents.agents.entry(sid.clone()).or_default();
    if let Some(ended) = agents.retired_at.remove(sid) {
        a.ended = Some(ended);
    }
    a.number = Some(number);
    a.t3 = row.is_t3();
    a.harness.clone_from(&row.harness);
    if !row.is_t3()
        && let Some(native) = &row.native_id
    {
        let home = crate::harness::home_of(row, &crate::fleet::claude_dir()?);
        a.conversation = Some((home, native.clone()));
    }
    a.cwd = row.dir().to_owned();
    a.title.clone_from(&row.title);
    a.transcript = row.transcript_path.clone().or(a.transcript.take());
    a.parent = row.launched_by.clone().or(a.parent.take());
    if row.harness == "claude" && !super::command::live(row) {
        a.ended.get_or_insert_with(SystemTime::now);
    } else {
        a.ended = None;
    }
    Ok(number)
}

pub(super) fn register(state: &Path, row: &Session, name: Option<&str>) -> Result<u32> {
    let root = super::command::root()?.canonicalize()?;
    update(state, |agents| {
        let n = remember(&root, agents, row)?;
        if let Some(name) = name {
            for (sid, a) in &mut agents.agents {
                if sid == &row.session_id {
                    a.name = Some(name.to_owned());
                } else if a.name.as_deref() == Some(name) {
                    a.name = None;
                }
            }
        }
        Ok(n)
    })
}

/// Whether `name` can stand beside our own files at the top.
pub fn fits(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 100
        && !name.starts_with(['.', '=', '-'])
        && !name.contains(['/', '\0', '\n'])
        && !name.bytes().all(|b| b.is_ascii_digit())
        && !OURS.contains(&name)
}

/// Make `root` ours, or refuse a folder that has something in it and is not.
pub fn claim(root: &Path) -> Result<()> {
    match root.symlink_metadata() {
        Ok(m) if !m.is_dir() => bail!("{} is not a folder of its own", root.display()),
        Ok(_) => {}
        Err(_) => fs::DirBuilder::new()
            .recursive(true)
            .create(root)
            .and_then(|_| fs::set_permissions(root, fs::Permissions::from_mode(0o700)))?,
    }
    let marker = root.canonicalize()?.join(MARKER);
    if marker.symlink_metadata().is_ok_and(|m| m.is_file()) {
        return Ok(());
    }
    if let Some(other) = fs::read_dir(root)?
        .flatten()
        .find(|e| e.file_name() != ".DS_Store")
    {
        bail!(
            "{} is not empty and was not made by cones (it has {}): move it away first",
            root.display(),
            other.file_name().display()
        );
    }
    open(&marker, OpenOptions::new().write(true).create_new(true))?;
    Ok(())
}

/// What a draft folder is set to start with.
#[derive(Debug, PartialEq)]
pub struct Draft {
    pub folder: PathBuf,
    pub tool: String,
    pub model: Option<String>,
}

/// The settings of draft `name`, or every one that is wrong, one line each.
pub fn draft(root: &Path, name: &str) -> Result<Draft, String> {
    let at = root.canonicalize().map_err(|e| e.to_string())?.join(name);
    let get = |file: &str| {
        read(&at.join(file), 64 << 10)
            .ok()
            .map(|t| String::from_utf8_lossy(&t).trim().to_owned())
            .filter(|t| !t.is_empty())
    };
    let home = dirs::home_dir().unwrap_or_default();
    let folder = get("folder").map_or(home.clone(), |f| {
        crate::expand_path(Path::new(&f), &home).unwrap_or_else(|_| f.into())
    });
    let tool = get("tool").unwrap_or_else(|| "claude".into());
    let mut wrong = vec![];
    if !folder.is_dir() {
        wrong.push(format!("folder: {} is not a folder", folder.display()));
    }
    if crate::harness::by_name(&tool).is_none() {
        wrong.push(format!("tool: {tool} is no tool cones knows"));
    }
    for (file, why) in [
        ("limits", "cones puts no limits on an agent"),
        ("allow", "restricted agents are not part of cones' folder"),
    ] {
        if get(file).is_some() {
            wrong.push(format!("{file}: {why}; remove the file"));
        }
    }
    match wrong.is_empty() {
        true => Ok(Draft {
            folder,
            tool,
            model: get("model"),
        }),
        false => Err(wrong.join("\n")),
    }
}

/// What one pass remembers for the next: what it left in each file, so an unchanged one is not
/// written again, and what it read from each transcript and ledger.
#[derive(Default)]
struct Seen {
    t3: HashMap<String, show::T3Feed>,
    files: HashMap<PathBuf, (u64, Stat)>,
    /// Per session: transcript length and the last answer in it.
    answers: HashMap<String, (u64, String)>,
    /// Per session: the ledger folder's time, and the notes then.
    notes: HashMap<String, (Option<SystemTime>, Vec<Note>)>,
    ps: Option<SystemTime>,
    said: HashSet<String>,
}

static SEEN: Mutex<Option<Seen>> = Mutex::new(None);

/// What a file was when we last left it: inode, size, modification time.
type Stat = (u64, u64, i64, i64);

fn stat_of(m: &Metadata) -> Stat {
    (m.ino(), m.len(), m.mtime(), m.mtime_nsec())
}

pub fn publish(root: &Path, state: &Path, rows: &[Session]) -> Result<()> {
    publish_while_serving(root, state, rows, &HashSet::new(), &Default::default())
}

pub(super) fn publish_while_serving(
    root: &Path,
    state: &Path,
    rows: &[Session],
    in_flight: &HashSet<String>,
    mirrors: &super::peer::Mirrors,
) -> Result<()> {
    claim(root)?;
    let root = root.canonicalize()?;
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    let seen = seen.get_or_insert_with(Seen::default);
    update(state, |agents| {
        pass(&root, state, rows, agents, seen, in_flight, mirrors)
    })
}

fn pass(
    root: &Path,
    state: &Path,
    rows: &[Session],
    agents: &mut Agents,
    seen: &mut Seen,
    in_flight: &HashSet<String>,
    mirrors: &super::peer::Mirrors,
) -> Result<()> {
    let now = SystemTime::now();
    match fs::DirBuilder::new().mode(0o700).create(root.join("done")) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e.into()),
        _ => {}
    }
    let live: HashMap<&str, &Session> = rows
        .iter()
        .filter(|r| r.harness != "claude" || super::command::live(r))
        .map(|r| (r.session_id.as_str(), r))
        .collect();
    for (sid, a) in agents.agents.iter_mut() {
        if !live.contains_key(sid.as_str()) {
            a.ended.get_or_insert(now);
        }
    }
    let mut assigned = false;
    for row in rows {
        if !live.contains_key(row.session_id.as_str())
            && agents.retired.contains_key(&row.session_id)
            || super::command::unlisted(row) && agents.number(&row.session_id).is_none()
        {
            continue;
        }
        let new = agents.number(&row.session_id).is_none();
        assigned |= new;
        remember(root, agents, row)?;
        if new
            && let Some(name) = super::command::starting(state, row)
            && let Some(a) = agents.agents.get_mut(&row.session_id)
        {
            a.name.get_or_insert(name);
        }
    }
    // A reader can act on the number the instant its inbox appears.
    if assigned {
        save(&dir(state), agents)?;
    }
    let numbers: HashMap<String, u32> = agents
        .agents
        .iter()
        .filter_map(|(s, a)| Some((s.clone(), a.number?)))
        .collect();
    // The finished ones to keep in `done/`, newest first.
    let mut ended: Vec<(&String, SystemTime)> = agents
        .agents
        .iter()
        .filter_map(|(s, a)| a.number.is_some().then_some((s, a.ended?)))
        .filter(|(_, at)| now.duration_since(*at).unwrap_or_default() < RECENT)
        .collect();
    ended.sort_by_key(|(_, at)| std::cmp::Reverse(*at));
    let done: HashSet<String> = ended.iter().take(MOST).map(|(s, _)| (*s).clone()).collect();
    // A name leads to its live agent before a finished one.
    let mut names: BTreeMap<String, (bool, PathBuf)> = BTreeMap::new();

    let mut gone = vec![];
    for (sid, a) in agents.agents.iter_mut() {
        let Some(n) = a.number else {
            // Named before the roster listed it; forgotten if it never is.
            if a.ended
                .is_some_and(|at| now.duration_since(at).unwrap_or_default() > RECENT)
            {
                gone.push(sid.clone());
            }
            continue;
        };
        let (here, there) = (
            root.join(n.to_string()),
            root.join("done").join(n.to_string()),
        );
        let row = live.get(sid.as_str()).copied();
        let (want, other) = match (row, done.contains(sid)) {
            (Some(_), _) => (Some(&here), &there),
            (None, true) => (Some(&there), &here),
            (None, false) => (None, &here),
        };
        let Some(want) = want else {
            for path in [&here, &there] {
                if owner(path).as_deref() == Some(sid) {
                    evacuate(path, state, sid);
                }
            }
            // Kept while a note is still in its folder, so its inbox is taken under its id.
            if owner(&here).is_none() && owner(&there).is_none() {
                gone.push(sid.clone());
            }
            continue;
        };
        if let Err(e) = place(want, other, state, sid) {
            complain(seen, want, e);
            continue;
        }
        if let Err(e) = files(root, want, state, (sid, n), a, row, &numbers, seen) {
            complain(seen, want, e);
        }
        if let Some(name) = a.name.clone().filter(|n| fits(n)) {
            let to = want.strip_prefix(root).unwrap_or(want).to_owned();
            let entry = names.entry(name).or_insert((row.is_none(), to.clone()));
            if entry.0 && row.is_some() {
                *entry = (false, to);
            }
        }
    }
    for sid in gone {
        if let Some(a) = agents.agents.remove(&sid)
            && let Some(n) = a.number
        {
            if let Some(ended) = a.ended {
                agents.retired_at.insert(sid.clone(), ended);
            }
            agents.retired.insert(sid, n);
        }
    }
    // What was remembered of agents and files that are gone.
    seen.answers.retain(|s, _| agents.agents.contains_key(s));
    seen.notes.retain(|s, _| agents.agents.contains_key(s));
    seen.files.retain(|p, _| p.symlink_metadata().is_ok());

    for (path, meta) in list(root) {
        let Some(name) = path.file_name().and_then(|n| n.to_str()).map(str::to_owned) else {
            continue;
        };
        let who = owner(&path);
        if meta.is_symlink() {
            if who.as_deref() == Some("link") && !names.contains_key(&name) {
                let _ = remove(&path, false);
            }
        } else if meta.is_dir() && fits(&name) {
            if mirrors
                .hosts
                .iter()
                .any(|h| h.name.eq_ignore_ascii_case(&name))
                || who.as_deref().is_some_and(super::peer::is_host)
            {
                continue;
            }
            // A launcher still answering is not an interrupted draft.
            if who.as_ref().is_some_and(|id| in_flight.contains(id)) {
                continue;
            }
            let busy = names.contains_key(&name);
            if let Err(e) = drafts(&path, &name, who.as_deref(), busy, state, seen) {
                complain(seen, &path, e);
            }
        } else if meta.is_dir() && name.bytes().all(|b| b.is_ascii_digit()) {
            // Ours, for an agent the folder no longer knows: from before a restart.
            if let Some(sid) =
                who.filter(|s| !super::peer::is_host(s) && !agents.agents.contains_key(s))
            {
                evacuate(&path, state, &sid);
            }
        }
    }
    for (path, _) in list(&root.join("done")) {
        if let Some(sid) = owner(&path).filter(|s| !done.contains(s)) {
            evacuate(&path, state, &sid);
        }
    }
    for (name, (_, to)) in &names {
        let at = root.join(name);
        let make = match fs::read_link(&at) {
            Ok(old) => old != *to && owner(&at).as_deref() == Some("link"),
            Err(_) => at.symlink_metadata().is_err(),
        };
        if make {
            let new = temporary(root);
            let made = std::os::unix::fs::symlink(to, &new)
                .and_then(|_| mark(&new, "link"))
                .and_then(|_| rename(&new, &at, 0));
            if let Err(e) = made {
                let _ = remove(&new, false);
                complain(seen, &at, e.into());
            }
        }
    }

    let width = mirrors.width();
    let mut table = ps_row(
        width,
        ["NUMBER", "STATE", "TOOL", "NAME", "PARENT", "FOLDER"],
    );
    for row in rows
        .iter()
        .filter(|r| live.contains_key(r.session_id.as_str()))
    {
        // An unlisted row has no number yet.
        let Some(a) = agents.agents.get(&row.session_id) else {
            continue;
        };
        let name: String = first_line(a.name.as_deref().or(a.title.as_deref()).unwrap_or(""))
            .chars()
            .take(24)
            .collect();
        let name = if row.is_t3() {
            format!("[T3] {name} ({})", row.model.as_deref().unwrap_or("-"))
        } else {
            name
        };
        let parent = a.parent.as_ref().and_then(|p| numbers.get(p));
        table += &ps_row(
            width,
            [
                &a.number.unwrap_or_default().to_string(),
                word(&row.state, row.last.as_deref())
                    .split(':')
                    .next()
                    .unwrap_or_default(),
                &a.harness,
                &name,
                &parent.map(u32::to_string).unwrap_or_default(),
                &a.cwd.display().to_string(),
            ],
        );
    }
    table += &mirrors.table;
    let stale = seen
        .ps
        .is_none_or(|at| now.duration_since(at).unwrap_or_default() >= PS_EVERY);
    if stale {
        seen.files.remove(&root.join("ps"));
    }
    let written = format!("written {}, at least once a minute\n", clock(now));
    if put(seen, &root.join("ps"), table.as_bytes(), &written, 0o600)? {
        seen.ps = Some(now);
    }
    let home = dirs::home_dir().map(|h| h.join("agents"));
    let help = match home.and_then(|h| h.canonicalize().ok()) == Some(root.to_owned()) {
        true => HELP.to_owned(),
        false => HELP.replace("~/agents", &root.to_string_lossy()),
    };
    put(seen, &root.join("help"), help.as_bytes(), "", 0o600)?;
    Ok(())
}

/// A number for a new agent: its pid, unless an agent has it or a folder of somebody else's
/// stands there; else the next one from 100000.
fn fresh(root: &Path, agents: &Agents, row: &Session) -> Result<u32> {
    let used: HashSet<u32> = agents
        .agents
        .values()
        .filter_map(|a| a.number)
        .chain(agents.retired.values().copied())
        .collect();
    let pid = row.pid.filter(|p| *p < 100_000);
    'candidate: for n in pid.into_iter().chain(100_000..=u32::MAX) {
        if used.contains(&n) {
            continue;
        }
        for path in [
            root.join(n.to_string()),
            root.join("done").join(n.to_string()),
        ] {
            match path.symlink_metadata() {
                Ok(m) if m.is_dir() && owner(&path).as_deref() == Some(&row.session_id) => {}
                Ok(_) => continue 'candidate,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        return Ok(n);
    }
    bail!("no free agent number")
}

/// Have the agent's folder at `want`: moved from `other` when it was there, else new.
fn place(want: &Path, other: &Path, state: &Path, sid: &str) -> Result<()> {
    let mine = |p: &Path| owner(p).as_deref() == Some(sid);
    if mine(want) {
        if mine(other) {
            evacuate(other, state, sid);
        }
        return Ok(());
    }
    match want.symlink_metadata() {
        // A folder of ours for an agent that had this number before, or a planted link.
        Ok(m) if m.is_symlink() => remove(want, false)?,
        Ok(_) if owner(want).is_some() => {
            let old = owner(want).unwrap();
            evacuate(want, state, &old);
        }
        Ok(_) => bail!("something else has this number"),
        Err(_) => {}
    }
    if mine(other) {
        // The mark names the inode, which a rename keeps.
        return Ok(rename(other, want, EXCL)?);
    }
    let new = temporary(want.parent().unwrap());
    fs::DirBuilder::new().create(&new)?;
    fs::set_permissions(&new, fs::Permissions::from_mode(0o700))?;
    mark(&new, sid)?;
    open(
        &new.join("inbox"),
        OpenOptions::new().write(true).create_new(true),
    )?;
    if let Err(e) = rename(&new, want, EXCL) {
        let _ = remove(&new.join("inbox"), false);
        let _ = remove(&new, true);
        return Err(e.into());
    }
    Ok(())
}

/// Take our files out of a folder, and the folder if that was all. Its inbox goes to `taken/`
/// even when empty, as somebody may have it open.
fn evacuate(path: &Path, state: &Path, owner: &str) {
    let _ = super::inbox::take(path, state, owner, false);
    for name in FILES.map(|n| path.join(n)) {
        if self::owner(&name).as_deref() == Some(FILE) {
            let _ = remove(&name, false);
        }
    }
    let _ = remove(path, true);
}

pub(super) fn ps_row(
    width: usize,
    [number, state, tool, name, parent, folder]: [&str; 6],
) -> String {
    let p = width.max(9);
    format!("{number:<width$}{state:<11}{tool:<8}{name:<25} {parent:<p$}{folder}\n")
}

/// What `status` says first: the agent's state in the folder's words.
fn word(state: &State, last: Option<&str>) -> String {
    let why = || first_line(last.unwrap_or("")).to_owned();
    match state {
        State::Started => "starting".into(),
        State::Active => "working".into(),
        State::Idle | State::Shell | State::Done => "idle".into(),
        State::Blocked => format!("needs you: {}", why()),
        State::Failed => format!("failed: {}", why()),
        State::Stopped => "gone".into(),
        State::Unknown => "unknown: its tool reports no state".into(),
        State::Other(w) => w.clone(),
    }
}

#[allow(clippy::too_many_arguments)]
fn files(
    root: &Path,
    at: &Path,
    state: &Path,
    (sid, n): (&str, u32),
    a: &mut Agent,
    row: Option<&Session>,
    numbers: &HashMap<String, u32>,
    seen: &mut Seen,
) -> Result<()> {
    inbox(at)?;
    if !a.t3 {
        log(at, a)?;
    } else if row.is_some() {
        // Keep the last good log on a busy or temporarily unavailable database.
        if t3_log(at, sid, a, seen).is_err() {
            seen.t3.remove(sid);
        }
    } else {
        seen.t3.remove(sid);
    }
    let notes = notes(state, sid, seen)?;
    let working = row.is_some_and(|r| matches!(r.state, State::Active | State::Started));
    let result = match working {
        true => format!(
            "working: to wait for the answer run: {} {n}\n",
            root.join("wait").display()
        ),
        false if a.t3 => seen
            .t3
            .get(sid)
            .map(|feed| format!("{}\n", feed.answer))
            .unwrap_or_default(),
        false => answer(a, sid, seen).map_or(String::new(), |t| format!("{t}\n")),
    };
    if !a.t3 || seen.t3.contains_key(sid) {
        put(seen, &at.join("result"), result.as_bytes(), "", 0o600)?;
    }

    let unsent = super::notes::unsent(&notes);
    let path = at.join(UNSENT);
    match unsent.is_empty() {
        // Rebuilt from the ledger, which keeps every note: nothing is lost by removing it.
        true if owner(&path).as_deref() == Some(FILE) => remove(&path, false)?,
        true => {}
        false => drop(put(seen, &path, unsent.as_bytes(), "", 0o600)?),
    }
    let mut status = match row {
        Some(r) => word(&r.state, r.last.as_deref()),
        None => "gone".into(),
    };
    let parent = a.parent.as_ref().and_then(|p| numbers.get(p));
    status += &format!(
        "\nname    {}\ntool    {}\nfolder  {}\nparent  {}\n",
        first_line(a.name.as_deref().or(a.title.as_deref()).unwrap_or("")),
        a.harness,
        a.cwd.display(),
        parent.map(|p| p.to_string()).unwrap_or_default()
    );
    if let Some(row) = row.filter(|r| r.is_t3()) {
        status += &format!(
            "source  T3 Code\nmodel   {}\nthread  {sid}\n",
            row.model.as_deref().unwrap_or("-")
        );
    }
    if let Some(why) = super::notes::trouble(&notes) {
        status += &format!("trouble {}, it is in {UNSENT}\n", first_line(why));
    }
    if row.is_none() && super::inbox::taken_for(state, sid) {
        status += "trouble a note waits for this agent to wake\n";
    }
    let updated = format!("updated {}\n", clock(SystemTime::now()));
    put(seen, &at.join("status"), status.as_bytes(), &updated, 0o600)?;

    let mut mail = String::new();
    for note in &notes {
        let from = match &note.from {
            Sender::User => "you".to_owned(),
            Sender::Agent { number, .. } => number.to_string(),
            Sender::Other(who) => who.clone(),
        };
        let phase = match &note.phase {
            Phase::Queued | Phase::Delivering { .. } => "being delivered".to_owned(),
            Phase::Sent { .. } if note.held => {
                "held: the agent waits for you to approve it".to_owned()
            }
            Phase::Sent { .. } => "delivered".to_owned(),
            Phase::Unsent { why } => format!("may not have arrived: {}", first_line(why)),
        };
        mail += &format!("{} from {from}, {phase}\n{}\n\n", clock(note.at), note.text);
    }
    put(seen, &at.join("mail"), mail.as_bytes(), "", 0o600)?;
    Ok(())
}

/// An inbox to write to, whoever removed it.
fn inbox(at: &Path) -> Result<()> {
    let path = at.join("inbox");
    match path.symlink_metadata() {
        Ok(m) if m.is_file() => return Ok(()),
        Ok(m) if m.is_dir() => bail!("inbox is a folder"),
        Ok(_) => remove(&path, false)?,
        Err(_) => {}
    }
    match open(&path, OpenOptions::new().write(true).create_new(true)) {
        // The shell may be quicker, and then it may hold a note.
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => Err(e.into()),
        _ => Ok(()),
    }
}

/// Every note to `sid`, read again only when its ledger folder changed.
fn notes(state: &Path, sid: &str, seen: &mut Seen) -> Result<Vec<Note>> {
    let at = dir(state).join("notes").join(sid);
    let time = at.symlink_metadata().and_then(|m| m.modified()).ok();
    if let Some((was, notes)) = seen.notes.get(sid)
        && *was == time
        && time.is_some()
    {
        return Ok(notes.clone());
    }
    let notes = super::notes(state, sid)?;
    seen.notes.insert(sid.to_owned(), (time, notes.clone()));
    Ok(notes)
}

/// Add what is new in the transcript to `log`, in place, so `tail -f` stays with it. Rebuilt in
/// place too, from the transcript's end, when it would pass `CAP` or is not what we left.
fn log(at: &Path, a: &mut Agent) -> Result<()> {
    let path = at.join("log");
    let Some(transcript) = a.transcript.clone().filter(|_| a.harness != "opencode") else {
        // ponytail: OpenCode keeps a database, not a file that grows; its log is a pointer.
        let text = format!(
            "(the conversation is in {}'s own store: cones show ID)\n",
            a.harness
        );
        return replace_if(&path, text.as_bytes());
    };
    let Ok(size) = transcript.metadata().map(|m| m.len()) else {
        return Ok(());
    };
    let file = path.symlink_metadata().ok();
    let ours = |shown: u64, len: u64, ino: u64| {
        file.as_ref().is_some_and(|m| {
            m.is_file() && m.nlink() == 1 && m.ino() == ino && m.len() == len && shown <= size
        })
    };
    if let Some((shown, len, ino)) = a.log
        && ours(shown, len, ino)
    {
        if shown == size {
            return Ok(());
        }
        let bytes = whole_lines(&transcript, shown, size)?;
        if bytes.is_empty() {
            return Ok(());
        }
        let text = render(&a.harness, &bytes);
        if len + text.len() as u64 <= CAP {
            let mut f = open(&path, OpenOptions::new().append(true))?;
            a.log = None;
            f.write_all(text.as_bytes())?;
            a.log = Some((shown + bytes.len() as u64, f.metadata()?.len(), ino));
            return Ok(());
        }
    }
    a.log = None;
    let (from, bytes) = tail(&transcript, size, CAP / 2, &a.harness)?;
    let mut text = render(&a.harness, &bytes);
    if text.len() as u64 > CAP / 2 {
        let mut cut = text.len() - (CAP / 2) as usize;
        while !text.is_char_boundary(cut) {
            cut += 1;
        }
        let line = text[cut..].find('\n').map_or(text.len(), |i| cut + i + 1);
        text.drain(..line);
    }
    if from > 0 || text.len() < render(&a.harness, &bytes).len() {
        text.insert_str(
            0,
            &format!(
                "(cut: the whole conversation is in {})\n",
                transcript.display()
            ),
        );
    }
    rebuild(&path, a, from + bytes.len() as u64, &text)
}

fn t3_log(at: &Path, sid: &str, a: &mut Agent, seen: &mut Seen) -> Result<()> {
    let Some(transcript::Source::T3 { database, .. }) = crate::t3::source(sid) else {
        return Ok(());
    };
    let path = at.join("log");
    if let Some(feed) = seen.t3.get_mut(sid)
        && let Some((_, len, ino)) = a.log
        && let Ok(m) = path.symlink_metadata()
        && m.is_file()
        && m.nlink() == 1
        && m.ino() == ino
        && m.len() == len
    {
        let text = feed.poll(&database, sid, 256)?;
        if text.is_empty() {
            return Ok(());
        }
        if len + text.len() as u64 <= CAP && writable(&path) {
            let mut f = open(&path, OpenOptions::new().append(true))?;
            f.write_all(text.as_bytes())?;
            a.log = Some((0, f.metadata()?.len(), ino));
            return Ok(());
        }
    }
    let mut feed = show::T3Feed::default();
    let mut text = feed.poll(&database, sid, 256)?;
    if text.len() as u64 > CAP {
        let cut = text.ceil_char_boundary(text.len() - (CAP / 2) as usize);
        text.replace_range(..cut, "[earlier text omitted]\n");
    }
    rebuild(&path, a, 0, &text)?;
    seen.t3.insert(sid.to_owned(), feed);
    Ok(())
}

fn rebuild(path: &Path, a: &mut Agent, shown: u64, text: &str) -> Result<()> {
    // Somebody else's, put there since: left alone.
    if !writable(path) {
        return Ok(());
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true);
    let mut f = open(path, &options);
    // Not a plain file, or also known elsewhere under another name: not the one we made.
    if !f
        .as_ref()
        .is_ok_and(|f| f.metadata().is_ok_and(|m| m.is_file() && m.nlink() == 1))
    {
        remove(path, false)?;
        f = open(path, &options);
    }
    let mut f = f?;
    mark(path, FILE)?;
    f.set_len(0)?;
    f.write_all(text.as_bytes())?;
    let m = f.metadata()?;
    a.log = Some((shown, m.len(), m.ino()));
    Ok(())
}

fn render(harness: &str, bytes: &[u8]) -> String {
    show::render(&transcript::Export {
        messages: transcript::parse(harness, bytes).messages,
        ..Default::default()
    })
}

/// The last assistant text in the transcript, read again only when it grew.
fn answer(a: &Agent, sid: &str, seen: &mut Seen) -> Option<String> {
    let path = a.transcript.as_ref()?;
    let size = path.metadata().ok()?.len();
    if let Some((was, text)) = seen.answers.get(sid)
        && *was == size
    {
        return Some(text.clone()).filter(|t| !t.is_empty());
    }
    let (_, bytes) = tail(path, size, 256 << 10, &a.harness).ok()?;
    let text = transcript::parse(&a.harness, &bytes)
        .messages
        .into_iter()
        .rev()
        .find(|m| m.role == transcript::Role::Assistant && !m.text.trim().is_empty())
        .map(|m| m.text.trim_end().to_owned())
        .unwrap_or_default();
    seen.answers.insert(sid.to_owned(), (size, text.clone()));
    Some(text).filter(|t| !t.is_empty())
}

/// `path`'s bytes from `from` up to its last newline before `to`.
fn whole_lines(path: &Path, from: u64, to: u64) -> io::Result<Vec<u8>> {
    // The harness's own file, wherever its home is: no rule about links here.
    let mut f = File::open(path)?;
    f.seek(SeekFrom::Start(from))?;
    let mut bytes = vec![];
    f.take(to - from).read_to_end(&mut bytes)?;
    bytes.truncate(bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1));
    Ok(bytes)
}

/// The whole lines in about the last `most` bytes of `path`, and where they start: at least
/// back to the last answer, however long.
fn tail(path: &Path, size: u64, mut most: u64, harness: &str) -> io::Result<(u64, Vec<u8>)> {
    loop {
        let from = size.saturating_sub(most);
        let mut bytes = whole_lines(path, from, size)?;
        let mut start = from;
        if from > 0 {
            let line = bytes
                .iter()
                .position(|b| *b == b'\n')
                .map_or(bytes.len(), |i| i + 1);
            bytes.drain(..line);
            start += line as u64;
        }
        // Claude writes records after its answer, which alone would show no answer at all.
        let answered = transcript::parse(harness, &bytes)
            .messages
            .iter()
            .any(|m| m.role == transcript::Role::Assistant && !m.text.trim().is_empty());
        if answered || from == 0 {
            return Ok((start, bytes));
        }
        most *= 4;
    }
}

/// A folder somebody made at the top with a name: a draft, once it holds only what a draft can.
/// Once an agent has the name it is taken apart: what it was is that agent now.
fn drafts(
    path: &Path,
    name: &str,
    who: Option<&str>,
    started: bool,
    state: &Path,
    seen: &mut Seen,
) -> Result<()> {
    let me;
    let allowed = |p: &PathBuf| {
        let n = p.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        SETTINGS.contains(&n) || ["status", "inbox", UNSENT, ".DS_Store"].contains(&n)
    };
    match who {
        Some(w) if super::inbox::draft_name(w) == Some(name) => me = w.to_owned(),
        None if !started && list(path).iter().all(|(p, _)| allowed(p)) => {
            me = format!("={}.{name}", uuid::Uuid::new_v4());
            mark(path, &me)?;
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        }
        _ => return Ok(()),
    }
    if let Some(launch) = super::inbox::launch(state, &me)? {
        if launch.session.is_none() {
            let status = format!(
                "draft\nname    {name}\ntrouble agent may have started, check ps and {UNSENT}\n"
            );
            put(
                seen,
                &path.join(UNSENT),
                format!("{}\n", launch.text).as_bytes(),
                "",
                0o600,
            )?;
            put(seen, &path.join("status"), status.as_bytes(), "", 0o600)?;
            return Ok(());
        }
        let empty = path
            .join("inbox")
            .symlink_metadata()
            .is_ok_and(|m| m.len() == 0);
        if empty && !super::inbox::taken_for(state, &me) {
            for file in SETTINGS {
                let _ = remove(&path.join(file), false);
            }
            // `status` goes only when it is still ours: evacuate checks.
            evacuate(path, state, &me);
        }
        return Ok(());
    }
    inbox(path)?;
    let status = match draft(path.parent().unwrap(), name) {
        Ok(d) => format!(
            "draft\nname    {name}\ntool    {}\nfolder  {}\nmodel   {}\n",
            d.tool,
            d.folder.display(),
            d.model.unwrap_or_default()
        ),
        Err(wrong) => format!(
            "draft\nname    {name}\nwrong   {}\n",
            wrong.replace('\n', "\nwrong   ")
        ),
    };
    put(seen, &path.join("status"), status.as_bytes(), "", 0o600)?;
    Ok(())
}

fn complain(seen: &mut Seen, path: &Path, e: anyhow::Error) {
    let line = format!("{}: {e:#}", path.display());
    if seen.said.len() > 1000 {
        seen.said.clear();
    }
    if seen.said.insert(line.clone()) {
        eprintln!("{line}");
    }
}

/// Write `path` whole when `text` is new or the file is not what we left. `end` alone is no
/// reason to write. Whether it was written: never over a file somebody else put there.
fn put(seen: &mut Seen, path: &Path, text: &[u8], end: &str, mode: u32) -> Result<bool> {
    if !writable(path) {
        return Ok(false);
    }
    let mut h = DefaultHasher::new();
    text.hash(&mut h);
    let hash = h.finish();
    if let Some((old, stat)) = seen.files.get(path)
        && *old == hash
        && path.symlink_metadata().is_ok_and(|m| stat_of(&m) == *stat)
    {
        return Ok(false);
    }
    let stat = replace(path, &[text, end.as_bytes()].concat(), mode)?;
    seen.files.insert(path.to_owned(), (hash, stat));
    Ok(true)
}

/// `put` for a file no pass compares: written when it is not already this.
pub(super) fn replace_if(path: &Path, text: &[u8]) -> Result<()> {
    if writable(path) && read(path, text.len() as u64 + 1).ok().as_deref() != Some(text) {
        replace(path, text, 0o600)?;
    }
    Ok(())
}

static NEXT: AtomicU64 = AtomicU64::new(0);

/// A name beside `dir`'s own that nothing else uses: a dot hides it, the pid and a count make it
/// ours alone.
pub(super) fn temporary(dir: &Path) -> PathBuf {
    dir.join(format!(
        ".t{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Relaxed)
    ))
}

/// Whose a file is that we made: what `owner` says of it.
pub(super) const FILE: &str = "file";

/// Whether we may write or remove `path`: nothing is there, the file we made, or a symlink, which
/// holds nobody's data and is replaced, never followed.
pub(super) fn writable(path: &Path) -> bool {
    path.symlink_metadata()
        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
        || path.symlink_metadata().is_ok_and(|m| m.is_symlink())
        || owner(path).as_deref() == Some(FILE)
}

/// Write a file whole, beside its place, and move it in. Never through a symlink, and never over
/// a file we did not make: what was there is swapped out and checked again, so a replacement
/// made after the first check goes back in place.
pub(super) fn replace(path: &Path, text: &[u8], mode: u32) -> Result<Stat> {
    let refused = || anyhow::anyhow!("{} is not a file cones made: left alone", path.display());
    if !writable(path) {
        return Err(refused());
    }
    let new = temporary(path.parent().context("no folder")?);
    let mut file = open(&new, OpenOptions::new().write(true).create_new(true))?;
    let done = file
        .write_all(text)
        .and_then(|_| file.set_permissions(fs::Permissions::from_mode(mode)))
        .and_then(|_| mark(&new, FILE))
        .and_then(|_| match rename(&new, path, SWAP) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                rename(&new, path, EXCL).map(|_| false)
            }
            other => other.map(|_| true),
        });
    let swapped = match done {
        Ok(swapped) => swapped,
        Err(e) => {
            let _ = remove(&new, false);
            return Err(e).with_context(|| path.display().to_string());
        }
    };
    if swapped {
        if !writable(&new) {
            rename(&new, path, SWAP).with_context(|| path.display().to_string())?;
            let _ = remove(&new, false);
            return Err(refused());
        }
        remove(&new, false).with_context(|| path.display().to_string())?;
    }
    Ok(stat_of(&file.metadata()?))
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or("")
}

fn clock(at: SystemTime) -> String {
    chrono::DateTime::<chrono::Local>::from(at)
        .format("%Y-%m-%d %H:%M:%S")
        .to_string()
}

pub(super) fn list(dir: &Path) -> Vec<(PathBuf, Metadata)> {
    let found = fs::read_dir(dir).into_iter().flatten().flatten();
    found
        .filter_map(|e| Some((e.path(), e.path().symlink_metadata().ok()?)))
        .collect()
}

// The calls below refuse a path with a symlink anywhere in it: somebody may have put one where a
// folder of ours was, and we would write, or delete, wherever it leads. macOS only, as the folder
// is; elsewhere they fail.
#[cfg(target_os = "macos")]
const OWNER: &std::ffi::CStr = c"dev.cones.folder.owner";

#[cfg(target_os = "macos")]
fn c(path: &Path) -> io::Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    Ok(std::ffi::CString::new(path.as_os_str().as_bytes())?)
}

#[cfg(target_os = "macos")]
fn check(result: i32) -> io::Result<()> {
    match result < 0 {
        true => Err(io::Error::last_os_error()),
        false => Ok(()),
    }
}

#[cfg(target_os = "macos")]
mod sys {
    pub const OPEN: i32 = libc::O_NOFOLLOW_ANY | libc::O_NONBLOCK;
    pub const RENAME: u32 = 0x10; // RENAME_NOFOLLOW_ANY
    pub const UNLINK: i32 = 0x800; // AT_SYMLINK_NOFOLLOW_ANY
    pub const EXCL: u32 = libc::RENAME_EXCL;
    pub const SWAP: u32 = libc::RENAME_SWAP;
}
#[cfg(not(target_os = "macos"))]
mod sys {
    pub const OPEN: i32 = libc::O_NOFOLLOW | libc::O_NONBLOCK;
    pub const EXCL: u32 = 0;
    pub const SWAP: u32 = 0;
}
pub(super) use sys::{EXCL, SWAP};

pub(super) fn open(path: &Path, options: &OpenOptions) -> io::Result<File> {
    options
        .clone()
        .mode(0o600)
        .custom_flags(sys::OPEN)
        .open(path)
}

/// The first `most` bytes of a plain file.
pub(super) fn read(path: &Path, most: u64) -> io::Result<Vec<u8>> {
    let file = open(path, OpenOptions::new().read(true))?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("not a plain file"));
    }
    let mut text = vec![];
    file.take(most).read_to_end(&mut text)?;
    Ok(text)
}

#[cfg(target_os = "macos")]
pub(super) fn rename(from: &Path, to: &Path, how: u32) -> io::Result<()> {
    let (from, to) = (c(from)?, c(to)?);
    check(unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), how | sys::RENAME) })
}

#[cfg(target_os = "macos")]
pub(super) fn remove(path: &Path, dir: bool) -> io::Result<()> {
    let how = sys::UNLINK | if dir { libc::AT_REMOVEDIR } else { 0 };
    check(unsafe { libc::unlinkat(libc::AT_FDCWD, c(path)?.as_ptr(), how) })
}

/// Of the symlink itself, when it is one. Attributes survive a rename and show in no listing.
#[cfg(target_os = "macos")]
fn attribute(path: &Path, value: &[u8]) -> io::Result<()> {
    let (path, how) = (c(path)?, libc::XATTR_NOFOLLOW);
    let (at, len) = (value.as_ptr().cast(), value.len());
    check(unsafe { libc::setxattr(path.as_ptr(), OWNER.as_ptr(), at, len, 0, how) })
}

#[cfg(target_os = "macos")]
fn value(path: &Path) -> Option<String> {
    let (path, mut value) = (c(path).ok()?, vec![0u8; 1024]);
    let (at, size) = (value.as_mut_ptr().cast(), value.len());
    let how = libc::XATTR_NOFOLLOW;
    let len = unsafe { libc::getxattr(path.as_ptr(), OWNER.as_ptr(), at, size, 0, how) };
    value.truncate(usize::try_from(len).ok()?);
    String::from_utf8(value).ok()
}

#[cfg(not(target_os = "macos"))]
pub(super) fn rename(_: &Path, _: &Path, _: u32) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}
#[cfg(not(target_os = "macos"))]
pub(super) fn remove(_: &Path, _: bool) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}
#[cfg(not(target_os = "macos"))]
fn attribute(_: &Path, _: &[u8]) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}
#[cfg(not(target_os = "macos"))]
fn value(_: &Path) -> Option<String> {
    None
}

/// Say that we made this, and for whom, with its inode, as a copy gets the attributes too.
pub(super) fn mark(path: &Path, owner: &str) -> io::Result<()> {
    let text = format!("{} {owner}", path.symlink_metadata()?.ino());
    attribute(path, text.as_bytes())
}

/// Whose folder this is: a session id, `=UUID.NAME` for a draft, `link` for a name. `None` when we did
/// not make it.
pub(super) fn owner(path: &Path) -> Option<String> {
    let text = value(path)?;
    let (inode, owner) = text.split_once(' ')?;
    let same = path.symlink_metadata().ok()?.ino().to_string() == inode;
    same.then(|| owner.to_owned())
}
