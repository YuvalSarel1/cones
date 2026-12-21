//! Piece 5: `cones folder ...`. Each returns the exit code: 0 done, 1 could not be done,
//! 2 wrong usage, 3 the folder is not installed, 124 `wait` ran out. Errors are one line on
//! stderr, `cones: ...`, from `main`.
use super::{Caller, Note, Outcome, Phase, Sender, files, files::MARKER, inbox, notes};
use crate::{config, fleet::Session, harness, launch, relations, tui};
use anyhow::{Context, Result, bail, ensure};
use fs2::FileExt;
use std::{
    collections::HashSet,
    fs::{self, File},
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
    time::{Duration, Instant, SystemTime},
};

const COMMANDS: [&str; 6] = ["send", "wait", "start", "stop", "ask", "fork"];
/// What the folder writes into an agent's own folder, live or in `done/`.
const FILES: [&str; 6] = ["status", "log", "result", "mail", "inbox", "inbox.unsent"];
const TICK: Duration = Duration::from_millis(500);

/// What every folder command reads.
pub struct Env<'a> {
    pub state: &'a Path,
    pub claude: &'a Path,
    pub jobs: &'a Path,
}

impl Env<'_> {
    fn rows(&self) -> Result<Vec<Session>> {
        tui::sessions(self.claude, self.state, &config::defaults(self.jobs))
    }
}

/// `~/agents`.
pub fn root() -> Result<PathBuf> {
    Ok(dirs::home_dir()
        .context("missing home directory")?
        .join("agents"))
}

fn usage(why: &str) -> Result<i32> {
    eprintln!("cones: {why}");
    Ok(2)
}

/// A command needs the folder's files: without `help` it is not installed.
fn installed() -> Result<Option<i32>> {
    if root()?.join("help").is_file() {
        return Ok(None);
    }
    eprintln!("cones: the folder is not installed; run `cones folder install`");
    Ok(Some(3))
}

/// The service's lock: held for as long as one serves the folder.
fn lock(state: &Path) -> Result<File> {
    let dir = state.join("folder");
    crate::private_dir(state)?;
    crate::private_dir(&dir)?;
    crate::private_file(&dir.join("serve.lock"))
}

fn served(state: &Path) -> Result<bool> {
    let file = lock(state)?;
    Ok(file.try_lock_exclusive().is_err())
}

fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// The six scripts: the binary, configuration and state written in full, so one works from
/// any folder, over ssh and from a shell that knows none of them.
fn script(env: &Env, name: &str) -> Result<String> {
    let exe = std::env::current_exe()?;
    Ok(format!(
        "#!/bin/sh\nexec {} --jobs {} --state-dir {} folder {name} \"$@\"\n",
        quote(&exe.to_string_lossy()),
        quote(&env.jobs.to_string_lossy()),
        quote(&env.state.to_string_lossy()),
    ))
}

/// Make `~/agents` the folder's own, refusing one that is not, and write the scripts, each
/// replaced whole so a caller never runs half of one, and never one somebody else put there.
/// `publish` writes the rest.
fn scripts(env: &Env, root: &Path) -> Result<()> {
    files::claim(root)?;
    let root = root.canonicalize()?;
    for name in COMMANDS {
        let (path, text) = (root.join(name), script(env, name)?);
        if !files::writable(&path) {
            eprintln!("cones: {} is not cones' script: left alone", path.display());
        } else if files::read(&path, 64 << 10).ok() != Some(text.clone().into_bytes()) {
            files::replace(&path, text.as_bytes(), 0o700)?;
        }
    }
    Ok(())
}

pub fn install(env: &Env) -> Result<i32> {
    let root = root()?;
    scripts(env, &root)?;
    crate::launchd::install_folder(&std::env::current_exe()?, env.jobs, env.state)?;
    // Done once the service has published: until then the commands say it is not installed.
    let deadline = Instant::now() + Duration::from_secs(15);
    while !root.join("help").is_file() {
        ensure!(
            Instant::now() < deadline,
            "the folder's service did not start; see {}",
            env.state.join("folder/serve.err.log").display()
        );
        thread::sleep(Duration::from_millis(50));
    }
    println!("the agents folder is at {}", root.display());
    Ok(0)
}

/// Remove `path` when it is a file we made.
fn drop_ours(path: &Path) {
    if files::owner(path).as_deref() == Some(files::FILE) {
        let _ = files::remove(path, false);
    }
}

pub fn uninstall(env: &Env) -> Result<i32> {
    crate::launchd::uninstall_folder()?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while served(env.state)? {
        ensure!(
            Instant::now() < deadline,
            "the folder's service is still running"
        );
        thread::sleep(Duration::from_millis(50));
    }
    let root = root()?;
    let real = |p: &Path| p.symlink_metadata().is_ok_and(|m| m.is_dir());
    if !real(&root)
        || !root
            .join(MARKER)
            .symlink_metadata()
            .is_ok_and(|m| m.is_file())
    {
        println!("the agents folder is not installed");
        return Ok(0);
    }
    // Only what bears our mark for its own inode, and never through a link: the calls in
    // `files` refuse one anywhere in the path, so the root and state are taken canonical.
    let (root, state) = (root.canonicalize()?, env.state.canonicalize()?);
    let orphans = state.join("folder/orphans");
    crate::private_dir(&orphans)?;
    let at = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?;
    // Moved by rename, so a writer that still holds one open keeps writing to that file.
    let orphan = |from: &Path, name: String| -> Result<()> {
        let to = orphans.join(format!("{name}.{}", at.as_nanos()));
        files::rename(from, &to, files::EXCL).with_context(|| from.display().to_string())
    };
    let done = root.join("done");
    let mut dirs = files::list(&root);
    if real(&done) {
        dirs.extend(files::list(&done));
    }
    for (dir, meta) in dirs {
        let who = files::owner(&dir);
        if meta.is_symlink() {
            if who.as_deref() == Some("link") {
                let _ = files::remove(&dir, false);
            }
            continue;
        }
        // A draft is the user's folder, and keeps what they wrote in it.
        if !meta.is_dir() || who.is_none_or(|w| w == "link" || w.starts_with('=')) {
            continue;
        }
        let number = dir.file_name().unwrap_or_default().to_string_lossy();
        for name in FILES {
            let path = dir.join(name);
            // Every inbox moves, empty too: a writer may still hold it open.
            if name.starts_with("inbox") {
                if path.symlink_metadata().is_ok_and(|m| m.is_file()) {
                    orphan(&path, format!("{number}.{name}"))?;
                }
            } else {
                drop_ours(&path);
            }
        }
        let _ = files::remove(&dir, true);
    }
    // Notes taken from inboxes and not all handed out yet: a reinstall must not deliver them
    // late. The name keeps how many bytes were.
    for (path, meta) in files::list(&state.join("folder/taken")) {
        if meta.is_file() {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            orphan(&path, format!("taken.{name}"))?;
        }
    }
    let _ = files::remove(&done, true);
    for name in COMMANDS.iter().chain(&["help", "ps"]) {
        drop_ours(&root.join(name));
    }
    if fs::read_dir(&root)?.all(|e| e.is_ok_and(|e| e.file_name() == MARKER)) {
        files::remove(&root.join(MARKER), false)?;
        files::remove(&root, true)?;
        println!("the agents folder is uninstalled; conversations stay");
    } else {
        println!(
            "the agents folder is uninstalled; {} keeps what is not cones', and notes nobody \
             read are in {}",
            root.display(),
            orphans.display()
        );
    }
    Ok(0)
}

/// The LaunchAgent's process: publishes the files and drains inboxes until killed.
pub fn serve(env: &Env) -> Result<i32> {
    let held = lock(env.state)?;
    if held.try_lock_exclusive().is_err() {
        bail!("the folder is already served");
    }
    let root = root()?;
    scripts(env, &root)?;
    // ponytail: one pass at a time, so inbox notes to one agent keep their order; a note that
    // wakes or starts an agent holds the files up for that long. A deliverer per agent if that
    // shows.
    loop {
        match env.rows() {
            Ok(rows) => {
                // Settles notes whose sender or recipient went away meanwhile.
                if let Err(e) = notes::recover(env.state, &rows) {
                    eprintln!("cones: notes: {e:#}");
                }
                if let Err(e) = files::publish(&root, env.state, &rows) {
                    eprintln!("cones: publishing: {e:#}");
                }
                match inbox::taken(&root, env.state) {
                    Ok(taken) => pickups(env, &root, &rows, taken),
                    Err(e) => eprintln!("cones: inboxes: {e:#}"),
                }
            }
            Err(e) => eprintln!("cones: listing agents: {e:#}"),
        }
        thread::sleep(TICK);
    }
}

/// Inbox notes, in order. An agent's first failure leaves its later notes taken for the next
/// pass, so they never overtake it.
fn pickups(env: &Env, root: &Path, rows: &[Session], taken: Vec<inbox::Pickup>) {
    let mut failed = HashSet::new();
    for p in taken {
        if failed.contains(&p.session_id) {
            continue;
        }
        let done = match p.session_id.strip_prefix('=') {
            // A draft starts with its first note as the prompt.
            Some(name) => from_draft(env, root, name, &p.text),
            None => awake(env, rows, &p.session_id).and_then(|row| {
                notes::submit_taken(env.state, env.claude, &row, inboxed(), &p.text, &p.key)
                    .map(drop)
            }),
        }
        .and_then(|()| inbox::handed(env.state, &p.key));
        if let Err(e) = done {
            eprintln!("cones: a note to {}: {e:#}", p.session_id);
            failed.insert(p.session_id);
        }
    }
}

fn from_draft(env: &Env, root: &Path, name: &str, text: &str) -> Result<()> {
    let draft = files::draft(root, name).map_err(anyhow::Error::msg)?;
    begin(
        env,
        Some(&draft.tool),
        draft.model.as_deref(),
        Some(name),
        true,
        &draft.folder,
        text,
    )
    .map(drop)
}

/// A note written into an inbox: a file does not say who wrote it.
fn inboxed() -> Sender {
    Sender::Other("unknown".into())
}

fn sender(state: &Path, caller: &Caller) -> Result<Sender> {
    Ok(match caller {
        Caller::Agent(row) => Sender::Agent {
            number: number(state, row)?,
            session_id: row.session_id.clone(),
            harness: row.harness.clone(),
        },
        Caller::User => Sender::User,
        Caller::Other(why) => Sender::Other(why.clone()),
    })
}

fn live(row: &Session) -> bool {
    use crate::fleet::State;
    !matches!(row.state, State::Done | State::Stopped | State::Failed)
}

/// The session an ID names, live or finished: a number, a name, or a session id.
fn resolve(env: &Env, rows: &[Session], id: &str) -> Result<String> {
    if let Some((session, _)) = files::load(env.state)?.find(id) {
        return Ok(session.to_owned());
    }
    // A number is its pid: a session just started may not be in agents.json yet.
    if let Some(row) = rows
        .iter()
        .find(|s| s.session_id == id || s.pid.is_some_and(|p| p.to_string() == id))
    {
        return Ok(row.session_id.clone());
    }
    bail!("no agent {id}; ~/agents/ps lists them")
}

/// The live row of `session`, reopening a finished conversation first: a note wakes it.
fn awake(env: &Env, rows: &[Session], session: &str) -> Result<Session> {
    if let Some(row) = rows.iter().find(|s| s.session_id == session && live(s)) {
        return Ok(row.clone());
    }
    let entry = crate::show::entry(env.claude, session)?;
    let started = launch::resume(env.state, &config::defaults(env.jobs), &entry, rows)?;
    appeared(env, &started.id)
}

/// The roster's row for a launch, once it has one.
fn appeared(env: &Env, session: &str) -> Result<Session> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(row) = env.rows()?.into_iter().find(|s| s.session_id == session) {
            return Ok(row);
        }
        ensure!(
            Instant::now() < deadline,
            "{session} started but is not listed yet"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

/// The folder's number for `row`: given by `publish`, its pid until then.
fn number(state: &Path, row: &Session) -> Result<u32> {
    Ok(files::load(state)?
        .number(&row.session_id)
        .or(row.pid)
        .unwrap_or_default())
}

fn label(env: &Env, row: &Session) -> String {
    match number(env.state, row) {
        Ok(n) if n > 0 => n.to_string(),
        _ => row.session_id.clone(),
    }
}

/// `to` is `ID[,ID...]` or `all`.
pub fn send(env: &Env, to: &str, text: &str) -> Result<i32> {
    if let Some(code) = installed()? {
        return Ok(code);
    }
    let rows = env.rows()?;
    let caller = super::caller(&rows);
    let me = match &caller {
        Caller::Agent(row) => Some(row.session_id.clone()),
        _ => None,
    };
    let mut targets: Vec<String> = Vec::new();
    if to == "all" {
        let here = std::env::current_dir()?;
        targets.extend(
            rows.iter()
                .filter(|s| live(s) && s.dir().starts_with(&here))
                .filter(|s| me.as_deref() != Some(s.session_id.as_str()))
                .map(|s| s.session_id.clone()),
        );
        ensure!(!targets.is_empty(), "no other agent works in or under here");
    } else {
        for id in to.split(',') {
            targets.push(resolve(env, &rows, id)?);
        }
    }
    targets.sort();
    targets.dedup();
    let from = sender(env.state, &caller)?;
    let failed = thread::scope(|scope| {
        let (tx, rx) = mpsc::channel();
        for session in &targets {
            let (tx, rows, from) = (tx.clone(), &rows, from.clone());
            scope.spawn(move || {
                let sent = awake(env, rows, session).and_then(|row| {
                    notes::submit(env.state, env.claude, &row, from, text)?;
                    Ok(label(env, &row))
                });
                tx.send((session, sent)).unwrap();
            });
        }
        drop(tx);
        let mut failed = false;
        for (session, sent) in rx {
            match sent {
                Ok(label) => println!("sent to {label}"),
                Err(e) => {
                    eprintln!("cones: {session}: {e:#}");
                    failed = true;
                }
            }
        }
        failed
    });
    Ok(i32::from(failed))
}

/// What `wait` waits for: the caller's newest delivered note to `session`, or, with none, the
/// turn the agent is on, as a note at its last user message. With neither, a note `answer`
/// cannot place, which ends as soon as the agent is gone.
fn pending(env: &Env, session: &str, from: &Sender) -> Result<Note> {
    let sent = notes::notes(env.state, session)?
        .into_iter()
        .filter(|n| &n.from == from && matches!(n.phase, Phase::Sent { .. }))
        .max_by_key(|n| n.id);
    if let Some(note) = sent {
        return Ok(note);
    }
    let mut note = Note {
        id: 0,
        to: session.to_owned(),
        from: from.clone(),
        text: String::new(),
        at: SystemTime::now(),
        phase: Phase::Queued,
    };
    // A session just started may not have written its prompt yet.
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let rows = env.rows()?;
        let Some(row) = rows.iter().find(|s| s.session_id == session && live(s)) else {
            break;
        };
        if let Some((offset, text)) = row.transcript_path.as_deref().and_then(|p| asked(p, row)) {
            (note.text, note.phase) = (text, Phase::Sent { offset });
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    Ok(note)
}

/// The place and text of the last user message in a transcript.
// ponytail: reads the whole transcript once per wait with no note; read back from the end if
// that shows in timing.
fn asked(path: &Path, row: &Session) -> Option<(u64, String)> {
    let bytes = fs::read(path).ok()?;
    let (mut at, mut last) = (0, None);
    for line in bytes.split_inclusive(|b| *b == b'\n') {
        if line.ends_with(b"\n")
            && let Ok(v) = serde_json::from_slice(line)
            && let Some(m) = crate::transcript::record(&row.harness, &v)
            && m.role == crate::transcript::Role::User
        {
            last = Some((at, super::answer::unwrap(&m.text).to_owned()));
        }
        at += line.len() as u64;
    }
    last
}

pub fn wait(env: &Env, ids: &[String], timeout: Option<Duration>) -> Result<i32> {
    if let Some(code) = installed()? {
        return Ok(code);
    }
    let rows = env.rows()?;
    let caller = super::caller(&rows);
    let shown = |session: &str, or: String| {
        rows.iter()
            .find(|s| s.session_id == session)
            .map_or(or, |row| label(env, row))
    };
    // Each session with the number it is shown by.
    let mut targets = Vec::new();
    for id in ids {
        let session = resolve(env, &rows, id)?;
        targets.push((shown(&session, id.clone()), session));
    }
    if ids.is_empty() {
        let Caller::Agent(me) = &caller else {
            bail!("you started no agent to wait for; name one");
        };
        for link in relations::read(env.state)? {
            if link.kind != relations::Kind::Launch || link.parent != me.native() {
                continue;
            }
            let row = rows
                .iter()
                .find(|s| !link.child.is_empty() && s.native() == link.child)
                .or_else(|| {
                    rows.iter()
                        .find(|s| s.pid.is_some() && s.pid == link.child_pid)
                });
            let session = row.map_or(link.child.clone(), |s| s.session_id.clone());
            let number = link.child_pid.map_or(session.clone(), |p| p.to_string());
            if !session.is_empty() {
                targets.push((shown(&session, number), session));
            }
        }
        ensure!(!targets.is_empty(), "you started no agent to wait for");
    }
    targets.sort_by(|a, b| a.1.cmp(&b.1));
    targets.dedup_by(|a, b| a.1 == b.1);
    if let Caller::Agent(me) = &caller {
        ensure!(
            !targets.iter().any(|(_, s)| *s == me.session_id),
            "an agent cannot wait for itself"
        );
    }
    let from = sender(env.state, &caller)?;
    let several = targets.len() > 1;
    let mut code = 0;
    thread::scope(|scope| -> Result<()> {
        let (tx, rx) = mpsc::channel();
        for (number, session) in &targets {
            let note = pending(env, session, &from)?;
            let tx = tx.clone();
            scope.spawn(move || {
                let _ = tx.send((number, session, super::answer(env, &note, timeout)));
            });
        }
        drop(tx);
        for (number, session, outcome) in rx {
            let (text, ok) = match outcome {
                Ok(Outcome::RanOut) => {
                    code = code.max(124);
                    continue;
                }
                Ok(Outcome::Answer(text)) => (text, true),
                Ok(Outcome::Interrupted) => ("interrupted".into(), false),
                Ok(Outcome::Gone) => ("gone".into(), false),
                Ok(Outcome::NeedsYou(what)) => (format!("needs you: {what}"), false),
                Ok(Outcome::Failed(why)) => (format!("failed: {why}"), false),
                Ok(Outcome::Unclear) => (
                    "can no longer tell which answer is the note's".into(),
                    false,
                ),
                Err(e) => {
                    eprintln!("cones: {number}: {e:#}");
                    code = code.max(1);
                    continue;
                }
            };
            if several {
                let name = rows
                    .iter()
                    .find(|s| s.session_id == *session)
                    .and_then(|r| r.title.as_deref())
                    .unwrap_or("");
                println!("== {number} {name}");
            }
            println!("{}", text.trim_end());
            if !ok {
                code = code.max(1);
            }
        }
        Ok(())
    })?;
    if code == 124 {
        eprintln!("cones: wait ran out");
    }
    Ok(code)
}

pub struct Start<'a> {
    pub tool: Option<&'a str>,
    pub model: Option<&'a str>,
    pub name: Option<&'a str>,
    pub limits: &'a [String],
    /// `-a` rules: refused on this branch, as a usage error that names them.
    pub allow: &'a [String],
    pub dir: &'a Path,
    pub text: Option<&'a str>,
}

/// A name no live agent and no other draft has, that fits beside the folder's own files.
fn free(env: &Env, name: &str, draft: bool) -> Result<()> {
    ensure!(files::fits(name), "{name} cannot be a name here");
    // Taken while its agent lives: `ended` comes a pass after a stop, the roster at once.
    let agents = files::load(env.state)?;
    let holder = agents.find(name).filter(|(_, a)| a.ended.is_none());
    if let Some((session, _)) = holder {
        ensure!(
            !env.rows()?
                .iter()
                .any(|s| s.session_id == session && live(s)),
            "the name {name} is taken"
        );
    }
    ensure!(
        draft
            || !root()?
                .join(name)
                .symlink_metadata()
                .is_ok_and(|m| m.is_dir()),
        "the name {name} is a draft's"
    );
    Ok(())
}

pub fn start(env: &Env, start: Start) -> Result<i32> {
    if !start.allow.is_empty() {
        return usage("-a: restricted agents are not part of cones' folder");
    }
    if !start.limits.is_empty() {
        return usage("-l: cones puts no limits on an agent");
    }
    if let Some(code) = installed()? {
        return Ok(code);
    }
    let row = begin(
        env,
        start.tool,
        start.model,
        start.name,
        false,
        start.dir,
        start.text.unwrap_or_default(),
    )?;
    println!("{}", label(env, &row));
    Ok(0)
}

/// Start an agent, listed beneath its caller when that is an agent, once the folder can name
/// it by number.
fn begin(
    env: &Env,
    tool: Option<&str>,
    model: Option<&str>,
    name: Option<&str>,
    draft: bool,
    dir: &Path,
    prompt: &str,
) -> Result<Session> {
    let dir = dir
        .canonicalize()
        .with_context(|| format!("no folder {}", dir.display()))?;
    ensure!(dir.is_dir(), "{} is not a folder", dir.display());
    if let Some(name) = name {
        free(env, name, draft)?;
    }
    let mut policy = config::defaults(env.jobs);
    let kind = match tool {
        Some(tool) => {
            let kind = harness::by_name(tool)
                .with_context(|| format!("unknown tool {tool}"))?
                .kind;
            ensure!(
                harness::launchable().contains(&kind),
                "{tool} cannot start a session"
            );
            kind
        }
        None => policy
            .harness
            .filter(|k| policy.enabled_for(*k))
            .or_else(|| {
                harness::launchable()
                    .iter()
                    .copied()
                    .find(|k| policy.enabled_for(*k))
            })
            .context("configuration enables no harness")?,
    };
    ensure!(
        policy.enabled_for(kind),
        "{kind} is turned off in the configuration"
    );
    if let Some(model) = model {
        ensure!(
            policy.set_model_for(kind, model.to_owned()),
            "{kind} takes no model"
        );
    }
    let flag = harness::spec(kind)
        .launch
        .as_ref()
        .is_some_and(|l| l.name.is_some());
    let how = harness::start(kind, &dir, prompt, name.filter(|_| flag), &policy)?;
    let started = launch::detached(
        env.state, env.claude, kind, &dir, prompt, true, &policy, how,
    )?;
    if let Some(name) = name {
        files::named(env.state, &started.id, name)?;
    }
    let rows = env.rows()?;
    if let Caller::Agent(parent) = super::caller(&rows) {
        let link = relations::launch(
            env.claude,
            &rows,
            parent,
            &started.harness,
            &started.id,
            started.pid,
            started.identity != launch::Identity::Process,
        );
        relations::record(env.state, link)?;
    }
    let row = appeared(env, &started.id)?;
    numbered(env, &row)?;
    Ok(row)
}

/// Wait for the number `publish` gives an agent with no process of its own.
fn numbered(env: &Env, row: &Session) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(10);
    while number(env.state, row)? == 0 {
        ensure!(
            Instant::now() < deadline,
            "{} started but has no number yet; is the folder's service running?",
            row.session_id
        );
        thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

pub fn stop(env: &Env, ids: &[String]) -> Result<i32> {
    if let Some(code) = installed()? {
        return Ok(code);
    }
    let rows = env.rows()?;
    let mut failed = false;
    for id in ids {
        let stopped = resolve(env, &rows, id).and_then(|session| {
            let number = rows
                .iter()
                .find(|s| s.session_id == session)
                .map_or_else(|| id.clone(), |row| label(env, row));
            crate::stop::session(env.state, env.claude, &session)?;
            Ok(number)
        });
        match stopped {
            Ok(number) => println!("stopped {number}"),
            Err(e) => {
                eprintln!("cones: {id}: {e:#}");
                failed = true;
            }
        }
    }
    Ok(i32::from(failed))
}

pub fn ask(env: &Env, id: &str, text: &str) -> Result<i32> {
    if let Some(code) = installed()? {
        return Ok(code);
    }
    let session = resolve(env, &env.rows()?, id)?;
    let entry = crate::show::entry(env.claude, &session)?;
    let answer = harness::btw(&entry, &config::defaults(env.jobs), text, None, None)?
        .context("the copy did not answer")?;
    println!("{}", answer.trim_end());
    Ok(0)
}

pub fn fork(env: &Env, name: Option<&str>, id: &str, text: Option<&str>) -> Result<i32> {
    if let Some(code) = installed()? {
        return Ok(code);
    }
    if let Some(name) = name {
        free(env, name, false)?;
    }
    let session = resolve(env, &env.rows()?, id)?;
    let entry = crate::show::entry(env.claude, &session)?;
    let started = launch::fork(env.state, env.claude, &config::defaults(env.jobs), &entry)?;
    if let Some(name) = name {
        files::named(env.state, &started.id, name)?;
    }
    let row = appeared(env, &started.id)?;
    numbered(env, &row)?;
    if let Some(text) = text {
        let rows = env.rows()?;
        let from = sender(env.state, &super::caller(&rows))?;
        notes::submit(env.state, env.claude, &row, from, text)?;
    }
    println!("{}", label(env, &row));
    Ok(0)
}
