//! Piece 5: `cones folder ...`. Each returns the exit code: 0 done, 1 could not be done,
//! 2 wrong usage, 3 the folder is not installed, 124 `wait` ran out. Errors are one line on
//! stderr, `cones: ...`, from `main`.
use super::{
    Caller, Outcome, Sender, files,
    files::MARKER,
    inbox, notes,
    peer::{self, Request},
};
use crate::{config, fleet::Session, harness, launch, relations, tui};
use anyhow::{Context, Result, bail, ensure};
use fs2::FileExt;
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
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
    pub(super) fn rows(&self) -> Result<Vec<Session>> {
        let mut rows =
            tui::read_fleet(self.claude, self.state, None, &config::defaults(self.jobs))?;
        // The dashboard follows a client through /new and /resume. The folder, its
        // held inboxes and its ledger follow the conversation instead.
        for row in &mut rows {
            if row.is_t3() {
                continue;
            }
            if let Some(id) = &row.native_id {
                // A resumed Claude conversation can also appear directly,
                // without its background job. Both rows use its native id.
                if row.harness == "claude" {
                    row.session_id.clone_from(id);
                    continue;
                }
                let home = harness::home_of(row, self.claude);
                let key = Sha256::digest(serde_json::to_vec(&(&home, id))?);
                row.session_id = format!("{}-{key:x}", row.harness);
            }
        }
        Ok(rows)
    }

    /// Discovery can block on several native homes. Bound the entire snapshot
    /// by the time left for this wait, including later refreshes.
    pub(super) fn wait_rows(&self, deadline: Option<Instant>) -> Result<Option<Vec<Session>>> {
        let Some(end) = deadline else {
            return self.rows().map(Some);
        };
        let (state, claude, jobs) = (
            self.state.to_owned(),
            self.claude.to_owned(),
            self.jobs.to_owned(),
        );
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let env = Env {
                state: &state,
                claude: &claude,
                jobs: &jobs,
            };
            let _ = tx.send(env.rows());
        });
        match rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
            Ok(rows) => rows.map(Some),
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(e) => Err(e.into()),
        }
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
    let root = root()?;
    if root.symlink_metadata().is_ok_and(|m| m.is_dir())
        && root
            .join("help")
            .symlink_metadata()
            .is_ok_and(|m| m.is_file())
    {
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
    // An incoming ssh command starts with no --jobs or --state-dir. Remember
    // the same paths the six scripts use, without executing or parsing a script.
    files::replace_if(
        &root.join(".cones-settings"),
        &serde_json::to_vec(&(env.state, env.claude, env.jobs))?,
    )?;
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
    crate::launchd::folder_installable(env.state)?;
    scripts(env, &root)?;
    crate::launchd::install_folder(&std::env::current_exe()?, env.jobs, env.state)?;
    // Done once the service has published: until then the commands say it is not installed.
    let deadline = Instant::now() + install_deadline();
    while !root.join("help").is_file() {
        if Instant::now() >= deadline {
            // Not left loaded and restarting, serving who knows what.
            let _ = crate::launchd::uninstall_folder(env.state);
            bail!(
                "the folder's service did not start; see {}",
                env.state.join("folder/serve.err.log").display()
            );
        }
        thread::sleep(Duration::from_millis(50));
    }
    println!("the agents folder is at {}", root.display());
    Ok(0)
}

/// How long `install` gives the service to publish. A debug build takes a shorter one from
/// `CONES_TEST_INSTALL_MS`, for a test whose service can never start.
fn install_deadline() -> Duration {
    std::env::var("CONES_TEST_INSTALL_MS")
        .ok()
        .filter(|_| cfg!(debug_assertions))
        .and_then(|ms| ms.parse().ok())
        .map_or(Duration::from_secs(15), Duration::from_millis)
}

/// Remove `path` when it is a file we made.
fn drop_ours(path: &Path) {
    if files::owner(path).as_deref() == Some(files::FILE) {
        let _ = files::remove(path, false);
    }
}

pub fn uninstall(env: &Env) -> Result<i32> {
    crate::launchd::uninstall_folder(env.state)?;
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
    let unread = |path: &Path| {
        path.symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() > 0)
    };
    peer::prune(&root, &state, &[])?;
    let done = root.join("done");
    let mut dirs = files::list(&root);
    if real(&done) {
        dirs.extend(files::list(&done));
    }
    for (dir, meta) in dirs {
        let who = files::owner(&dir);
        if who.as_deref().is_some_and(peer::is_host) {
            continue;
        }
        if meta.is_symlink() {
            if who.as_deref() == Some("link") {
                let _ = files::remove(&dir, false);
            }
            continue;
        }
        if !meta.is_dir() || who.as_deref().is_none_or(|w| w == "link") {
            continue;
        }
        let number = dir.file_name().unwrap_or_default().to_string_lossy();
        // A draft is the user's folder and keeps their settings, but its inbox moves too: a
        // writer may hold it open, and a reinstall must not launch what they wrote after.
        if who.as_deref().is_some_and(|w| w.starts_with('=')) {
            for name in ["inbox", "inbox.unsent"] {
                let path = dir.join(name);
                if path.symlink_metadata().is_ok_and(|m| m.is_file()) {
                    orphan(&path, format!("{number}.{name}"))?;
                }
            }
            drop_ours(&dir.join("status"));
            continue;
        }
        for name in FILES {
            let path = dir.join(name);
            // An inbox with text moves, so a writer that still holds it open keeps it. An empty
            // one goes with the folder.
            if name.starts_with("inbox") {
                if unread(&path) {
                    orphan(&path, format!("{number}.{name}"))?;
                } else if path.symlink_metadata().is_ok_and(|m| m.is_file()) {
                    let _ = files::remove(&path, false);
                }
            } else {
                drop_ours(&path);
            }
        }
        let _ = files::remove(&dir, true);
    }
    // Notes taken from inboxes and not all handed out yet: a reinstall must not deliver them
    // late. The name keeps how many bytes were.
    // A pickup the ledger queued but never delivered goes with its bytes.
    for (path, meta) in files::list(&state.join("folder/taken")) {
        if meta.is_file() {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let mut part = name.splitn(3, '.');
            if let (Some(seq), Some(_), Some(owner)) = (part.next(), part.next(), part.next())
                && !owner.starts_with('=')
            {
                notes::orphaned(&state, owner, seq)?;
            }
            orphan(&path, format!("taken.{name}"))?;
        }
    }
    let _ = files::remove(&done, true);
    for name in COMMANDS.iter().chain(&["help", "ps", ".cones-settings"]) {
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
    fs::write(
        crate::launchd::folder_version(env.state),
        env!("CARGO_PKG_VERSION"),
    )?;
    let mut mirrors = peer::Mirrors::default();
    let tick = super::poll(TICK);
    let mut busy = HashSet::new();
    let (tx, rx) = mpsc::channel::<(inbox::Pickup, Result<()>)>();
    thread::scope(|scope| {
        loop {
            // Only this thread moves taken files. Never dispatch an in-flight range twice.
            for (p, result) in rx.try_iter() {
                busy.remove(&p.session_id);
                // The draft journal retires its own launch range in taken(), including
                // after a crash between identifying the conversation and this reply.
                let result = match result {
                    Ok(()) if inbox::draft_name(&p.session_id).is_none() => {
                        inbox::handed(env.state, &p.key).map(|()| peer::retired(env.state, &p))
                    }
                    other => other,
                };
                if let Err(e) = result {
                    eprintln!("cones: a note to {}: {e:#}", p.session_id);
                }
            }
            match env.rows() {
                Ok(rows) => {
                    // Settles notes whose sender or recipient went away meanwhile.
                    if let Err(e) = notes::recover(env.state, &rows) {
                        eprintln!("cones: notes: {e:#}");
                    }
                    if let Err(e) = mirrors.tick(&root, env) {
                        eprintln!("cones: hosts: {e:#}");
                    }
                    if let Err(e) =
                        files::publish_while_serving(&root, env.state, &rows, &busy, &mirrors)
                    {
                        eprintln!("cones: publishing: {e:#}");
                    }
                    match inbox::take_local_and_remote(&root, env.state, &mirrors.hosts) {
                        Ok(taken) => {
                            let rows = Arc::new(rows);
                            for p in taken {
                                if !busy.insert(p.session_id.clone()) {
                                    continue;
                                }
                                let (tx, root, rows) = (tx.clone(), &root, rows.clone());
                                scope.spawn(move || {
                                    let result = pickup(env, root, &rows, &p);
                                    let _ = tx.send((p, result));
                                });
                            }
                        }
                        Err(e) => eprintln!("cones: inboxes: {e:#}"),
                    }
                }
                Err(e) => eprintln!("cones: listing agents: {e:#}"),
            }
            thread::sleep(tick);
        }
    })
}

fn pickup(env: &Env, root: &Path, rows: &[Session], p: &inbox::Pickup) -> Result<()> {
    if p.session_id.starts_with('@') {
        return peer::pickup(env, p);
    }
    let Some(name) = inbox::draft_name(&p.session_id) else {
        if notes::recorded(env.state, &p.session_id, &p.key)? {
            return Ok(());
        }
        let row = awake(env, rows, &p.session_id)?;
        return notes::submit_taken(env.state, env.claude, &row, inboxed(), &p.text, &p.key)
            .map(drop);
    };
    ensure!(
        files::owner(&root.canonicalize()?.join(name)).as_ref() == Some(&p.session_id),
        "draft replaced"
    );
    let draft = files::draft(root, name).map_err(anyhow::Error::msg)?;
    begin(
        env,
        Some(&draft.tool),
        draft.model.as_deref(),
        Some(name),
        Some(p),
        &draft.folder,
        &p.text,
    )
    .map(drop)
}

/// A note written into an inbox: a file does not say who wrote it.
fn inboxed() -> Sender {
    Sender::Other("unknown".into())
}

fn identified(rows: &[Session]) -> Result<Caller<'_>> {
    super::caller::identified(rows, None)
        .context("cannot identify the Codex thread running this command")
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

pub(super) fn live(row: &Session) -> bool {
    if row.is_t3() {
        return true;
    }
    // A Claude background job reports `done` after each turn while its process idles for the
    // next; its record without a process is the settled one.
    (!row.state.left() || row.harness == "claude" && row.state == crate::fleet::State::Done)
        && row.state != crate::fleet::State::Failed
        && !(row.harness == "claude" && row.pid.is_none())
}

/// A Claude job record written before its process's registry entry: numbered once its pid is.
/// Also what a Codex start lists before its thread: the launch's placeholder and the client
/// with no rollout yet. Both leave when the thread appears, which is numbered instead.
pub(super) fn unlisted(row: &Session) -> bool {
    if row.is_t3() {
        return false;
    }
    let id = &row.session_id;
    row.harness == "codex"
        && (id.starts_with("codex:start:")
            || id
                .strip_prefix("codex-")
                .is_some_and(|p| p.parse::<u32>().is_ok()))
        || row.harness == "claude"
            && row.pid.is_none()
            && !row.state.left()
            && row.state != crate::fleet::State::Failed
}

/// The session an ID names, live or finished: a number, a name, or a session id.
fn resolve(env: &Env, rows: &[Session], id: &str) -> Result<String> {
    if let Some((session, _)) = files::load(env.state)?.find(id) {
        return Ok(session.to_owned());
    }
    // A just-discovered PID can only be used once it is actually reserved.
    if let Ok(n) = id.parse::<u32>() {
        if let Some(row) = rows.iter().find(|s| s.pid == Some(n))
            && number(env.state, row)? == n
        {
            return Ok(row.session_id.clone());
        }
    } else {
        let id = crate::t3::canonical(rows, id)?;
        let mut matches = rows
            .iter()
            .filter(|s| s.session_id == id || s.native() == id);
        if let Some(row) = matches.next() {
            ensure!(matches.next().is_none(), "more than one agent matches {id}");
            number(env.state, row)?;
            return Ok(row.session_id.clone());
        }
    }
    bail!("no agent {id}; ~/agents/ps lists them")
}

fn entry(env: &Env, session: &str) -> Result<crate::history::Entry> {
    let agents = files::load(env.state)?;
    let Some(agent) = agents.agents.get(session) else {
        bail!("no saved agent {session}");
    };
    if let Some((home, native)) = &agent.conversation {
        let source = crate::history::Source {
            harness: harness::by_name(&agent.harness)
                .context("unknown harness")?
                .kind,
            home: home.clone(),
        };
        return crate::history::all(&[source])?
            .into_iter()
            .find(|e| e.key.session_id == *native)
            .with_context(|| {
                format!(
                    "no {} conversation {native} in {}",
                    agent.harness,
                    home.display()
                )
            });
    }
    crate::show::entry(env.claude, session)
}

pub(super) fn daemon_thread(row: &Session) -> bool {
    row.harness == "codex" && row.kind.as_deref() == Some("daemon")
}

/// The live row of `session`, reopening a finished conversation for an explicit note.
pub(super) fn awake(env: &Env, rows: &[Session], session: &str) -> Result<Session> {
    if let Some(row) = rows.iter().find(|s| s.session_id == session) {
        if daemon_thread(row) {
            let home = harness::home_of(row, env.claude);
            let wake = || crate::codex::control::held(&home, session, true);
            if let Err(e) = wake() {
                // A stopped daemon can leave its socket behind. Only a failed
                // connection permits starting it and trying again.
                if !matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) {
                    return Err(e.into());
                }
                let path = harness::executable("codex", &harness::launch_path())
                    .context("codex not found")?;
                harness::codex_remote(&path, &home)?;
                wake()?;
            }
            return Ok(row.clone());
        }
        if live(row) {
            return Ok(row.clone());
        }
    }
    let entry = entry(env, session)?;
    launch::resume(env.state, &config::policy(env.jobs)?, &entry, rows)?;
    appeared(env, session, None)
}

/// A client launch can report its process key before the reporter names the conversation.
fn appeared(env: &Env, session: &str, process: Option<u32>) -> Result<Session> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(row) = env.rows()?.into_iter().find(|s| {
            if matches!(s.harness.as_str(), "pi" | "opencode") && s.native_id.is_none()
                || unlisted(s)
            {
                return false;
            }
            s.session_id == session
                || process.is_some_and(|pid| {
                    s.pid == Some(pid)
                        && s.native_id.is_some()
                        && session == format!("{}-{pid}", s.harness)
                })
        }) {
            return Ok(row);
        }
        ensure!(
            Instant::now() < deadline,
            "{session} started but is not listed yet"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

fn number(state: &Path, row: &Session) -> Result<u32> {
    match files::load(state)?.number(&row.session_id) {
        Some(n) => Ok(n),
        None => files::register(state, row, None),
    }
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
    let caller = identified(&rows)?;
    let me = match &caller {
        Caller::Agent(row) => Some(row.session_id.clone()),
        _ => None,
    };
    let hosts = config::hosts(env.jobs);
    let mut remote = std::collections::BTreeMap::new();
    let mut targets: Vec<String> = Vec::new();
    if to == "all" {
        let here = std::env::current_dir()?;
        for row in &rows {
            if !row.dir().starts_with(&here) || me.as_ref() == Some(&row.session_id) {
                continue;
            }
            let present = if daemon_thread(row) {
                crate::codex::control::held(
                    &harness::home_of(row, env.claude),
                    &row.session_id,
                    false,
                )
                .with_context(|| format!("checking Codex thread {}", row.session_id))?
            } else {
                live(row)
            };
            if present {
                targets.push(row.session_id.clone());
            }
        }
        ensure!(!targets.is_empty(), "no other agent works in or under here");
    } else {
        for id in to.split(',') {
            if let Some(pair) = peer::split(&hosts, id)? {
                remote.insert(id, pair);
            } else {
                targets.push(resolve(env, &rows, id)?);
            }
        }
    }
    targets.sort();
    targets.dedup();
    let from = sender(env.state, &caller)?;
    let who = (!remote.is_empty())
        .then(|| peer::identity(env.state, &from))
        .transpose()?;
    let failed = thread::scope(|scope| {
        let (tx, rx) = mpsc::channel();
        for (id, (host, n)) in remote {
            let (tx, who) = (tx.clone(), who.as_deref().unwrap());
            scope.spawn(move || {
                let sent = peer::send(env.state, host, n, who, text, None).map(|_| id.to_owned());
                let _ = tx.send((id, sent));
            });
        }
        for session in &targets {
            let (tx, rows, from) = (tx.clone(), &rows, from.clone());
            scope.spawn(move || {
                let target = if to == "all" {
                    Ok(rows
                        .iter()
                        .find(|s| &s.session_id == session)
                        .unwrap()
                        .clone())
                } else {
                    awake(env, rows, session)
                };
                let sent = target.and_then(|row| {
                    notes::submit(env.state, env.claude, &row, from, text)?;
                    Ok(label(env, &row))
                });
                tx.send((session.as_str(), sent)).unwrap();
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

pub fn wait(env: &Env, ids: &[String], timeout: Option<Duration>) -> Result<i32> {
    let deadline = timeout
        .map(|t| {
            Instant::now()
                .checked_add(t)
                .context("wait timeout too large")
        })
        .transpose()?;
    if let Some(code) = installed()? {
        return Ok(code);
    }
    let ran_out = || {
        eprintln!("cones: wait ran out");
        Ok(124)
    };
    let Some(rows) = env.wait_rows(deadline)? else {
        return ran_out();
    };
    let caller = super::caller::identified(&rows, deadline);
    if deadline.is_some_and(|d| Instant::now() >= d) {
        return ran_out();
    }
    let caller = caller.context("cannot identify the Codex thread running this command")?;
    let shown = |session: &str, or: String| {
        rows.iter()
            .find(|s| s.session_id == session)
            .map_or(or, |row| label(env, row))
    };
    // Each session with the number it is shown by.
    let mut targets = Vec::new();
    let mut gone = Vec::new();
    let hosts = config::hosts(env.jobs);
    let mut remote = std::collections::BTreeMap::new();
    for id in ids {
        if let Some(pair) = peer::split(&hosts, id)? {
            remote.insert(id, pair);
            continue;
        }
        let session = resolve(env, &rows, id)?;
        targets.push((shown(&session, id.clone()), session));
    }
    if ids.is_empty() {
        let Caller::Agent(me) = &caller else {
            bail!("you started no agent to wait for; name one");
        };
        let agents = files::load(env.state)?;
        for link in relations::read(env.state)? {
            if link.kind != relations::Kind::Launch
                || !relations::matches_launch(
                    me,
                    link.parent_harness(),
                    &link.parent,
                    link.parent_home.as_deref(),
                    Some(&harness::home_of(me, env.claude)),
                )
            {
                continue;
            }
            // A PID alone says nothing about which process started there.
            let row = rows.iter().find(|s| {
                relations::matches_launch(
                    s,
                    &link.harness,
                    &link.child,
                    Some(&link.home),
                    Some(&harness::home_of(s, env.claude)),
                )
            });
            let session = row.map_or_else(|| link.child.clone(), |s| s.session_id.clone());
            let number = agents
                .number(&session)
                .or(link.child_pid)
                .map_or_else(|| session.clone(), |p| p.to_string());
            if row.is_none() {
                gone.push(number);
            } else {
                targets.push((shown(&session, number), session));
            }
        }
        ensure!(
            !targets.is_empty() || !gone.is_empty(),
            "you started no agent to wait for"
        );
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
    let who = (!remote.is_empty())
        .then(|| peer::identity(env.state, &from))
        .transpose()?;
    let several = targets.len() + gone.len() + remote.len() > 1;
    let mut code = i32::from(!gone.is_empty());
    for number in gone {
        if several {
            println!("== {number}");
        }
        println!("gone");
    }
    thread::scope(|scope| -> Result<()> {
        let (tx, rx) = mpsc::channel();
        for (id, (host, n)) in remote {
            let (tx, who) = (tx.clone(), who.as_deref().unwrap());
            scope.spawn(move || {
                let result = peer::wait(env.state, host, n, who, deadline);
                let _ = tx.send((id, result));
            });
        }
        for (number, session) in &targets {
            let row = rows.iter().find(|s| s.session_id == *session);
            let from = &from;
            let tx = tx.clone();
            scope.spawn(move || {
                let _ = tx.send((
                    number,
                    super::answer(env, session, from, row, deadline).map(|answer| {
                        (
                            row.and_then(|s| s.title.clone()).unwrap_or_default(),
                            answer,
                        )
                    }),
                ));
            });
        }
        drop(tx);
        for (number, result) in rx {
            let name = result
                .as_ref()
                .map(|(name, _)| name.clone())
                .unwrap_or_default();
            let outcome = result.map(|(_, o)| o);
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
                    code = code.max(if e.is::<peer::Missing>() { 3 } else { 1 });
                    continue;
                }
            };
            if several {
                println!("== {number} {name}");
            }
            println!("{}", text.trim_end());
            if !ok {
                code = code.max(1);
            }
        }
        Ok(())
    })?;
    if code == 124 { ran_out() } else { Ok(code) }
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
fn reserve(env: &Env, name: &str, draft: bool) -> Result<File> {
    ensure!(files::fits(name), "{name} cannot be a name here");
    // Hold only this name across launch. A failed launch or a dead caller releases it.
    let names = env.state.join("folder/names");
    crate::private_dir(&names)?;
    let lock = crate::private_file(&names.join(name))?;
    lock.try_lock_exclusive()
        .with_context(|| format!("the name {name} is taken"))?;
    // Taken while its agent lives: `ended` comes a pass after a stop, the roster at once.
    let agents = files::load(env.state)?;
    if let Some((session, _)) = agents.find(name) {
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
    Ok(lock)
}

/// The name a `start` still running asked for an agent of `row`'s tool in `row`'s folder: the
/// service shows it before the start registers it. Two such starts there name neither.
// ponytail: a start killed before `register` leaves its file; a later process with its pid
// could lend the name until a register corrects it.
pub(super) fn starting(state: &Path, row: &Session) -> Option<String> {
    let mut found = None;
    for entry in fs::read_dir(state.join("folder/names")).ok()?.flatten() {
        let Ok(text) = fs::read_to_string(entry.path()) else {
            continue;
        };
        let mut lines = text.splitn(3, '\n');
        let (Some(pid), Some(kind), Some(dir)) = (lines.next(), lines.next(), lines.next()) else {
            continue;
        };
        let alive = pid
            .parse::<i32>()
            .is_ok_and(|p| unsafe { libc::kill(p, 0) } == 0);
        if alive && kind == row.harness && Path::new(dir) == row.dir() {
            if found.is_some() {
                return None;
            }
            found = entry.file_name().to_str().map(str::to_owned);
        }
    }
    found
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
    let hosts = config::hosts(env.jobs);
    if let Some((host, dir)) = start
        .dir
        .to_str()
        .and_then(|s| s.split_once(':'))
        .filter(|(h, _)| !hosts.is_empty() && !h.contains('/'))
    {
        let host = crate::remote::find(&hosts, host)?;
        ensure!(!dir.is_empty(), "{}: missing directory", host.name);
        identified(&env.rows()?)?;
        let number = peer::act(
            env,
            host,
            Request::Start {
                dir: dir.into(),
                tool: start.tool.map(str::to_owned),
                model: start.model.map(str::to_owned),
                name: start.name.map(str::to_owned),
                text: start.text.unwrap_or_default().into(),
            },
        )?;
        println!("{number}");
        return Ok(0);
    }
    let number = begin(
        env,
        start.tool,
        start.model,
        start.name,
        None,
        &crate::expand_path(start.dir, &std::env::current_dir()?)?,
        start.text.unwrap_or_default(),
    )?;
    println!("{number}");
    Ok(0)
}

/// Start an agent, listed beneath its caller when that is an agent, once the folder can name
/// it by number.
pub(super) fn begin(
    env: &Env,
    tool: Option<&str>,
    model: Option<&str>,
    name: Option<&str>,
    draft: Option<&inbox::Pickup>,
    dir: &Path,
    prompt: &str,
) -> Result<u32> {
    let dir = dir
        .canonicalize()
        .with_context(|| format!("no folder {}", dir.display()))?;
    ensure!(dir.is_dir(), "{} is not a folder", dir.display());
    let _reservation = name.map(|n| reserve(env, n, draft.is_some())).transpose()?;
    let before = if draft.is_some() {
        Vec::new()
    } else {
        env.rows()?
    };
    let caller = identified(&before)?;
    let mut policy = config::policy(env.jobs)?;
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
    if let Some(lock) = &_reservation {
        // Until `register`, the service names a new agent of this tool here by this.
        let mut lock = lock;
        lock.set_len(0)?;
        write!(lock, "{}\n{kind}\n{}", std::process::id(), dir.display())?;
    }
    let how = harness::start(kind, &dir, prompt, name.filter(|_| flag), &policy)?;
    if let Some(pickup) = draft {
        inbox::mark_launch(env.state, pickup, None)?;
    }
    let started = launch::detached(
        env.state, env.claude, kind, &dir, prompt, true, &policy, how,
    )?;
    if draft.is_some() {
        notes::crash("draft-started");
    }
    let row = appeared(env, &started.id, started.pid)?;
    let number = files::register(env.state, &row, name)?;
    if let Some(pickup) = draft {
        inbox::mark_launch(env.state, pickup, Some(&row.session_id))?;
    }
    if let Caller::Agent(parent) = caller {
        let link = relations::launch(
            env.claude,
            std::slice::from_ref(&row),
            parent,
            &row.harness,
            &row.session_id,
            row.pid,
            started.identity != launch::Identity::Process,
        );
        relations::record(env.state, link)?;
    }
    Ok(number)
}

pub fn stop(env: &Env, ids: &[String]) -> Result<i32> {
    if let Some(code) = installed()? {
        return Ok(code);
    }
    let rows = env.rows()?;
    let hosts = config::hosts(env.jobs);
    thread::scope(|scope| {
        let mut failed = false;
        let mut remote = Vec::new();
        for id in ids {
            match peer::split(&hosts, id) {
                Ok(Some((host, n))) => {
                    remote.push(scope.spawn(move || peer::act(env, host, Request::Stop(n))));
                    continue;
                }
                Err(e) => {
                    eprintln!("cones: {id}: {e:#}");
                    failed = true;
                    continue;
                }
                Ok(None) => {}
            }
            let stopped = resolve(env, &rows, id).and_then(|session| {
                let row = rows
                    .iter()
                    .find(|s| s.session_id == session)
                    .with_context(|| format!("{id} is not a live session"))?;
                ensure!(!row.is_t3(), "Use Stop in T3 Code to interrupt this thread");
                let outcome = crate::stop::session(env.state, env.claude, row.native())?;
                Ok(if daemon_thread(row) {
                    outcome
                } else {
                    format!("stopped {}\n", label(env, row))
                })
            });
            match stopped {
                Ok(line) => print!("{line}"),
                Err(e) => {
                    eprintln!("cones: {id}: {e:#}");
                    failed = true;
                }
            }
        }
        for task in remote {
            match task.join().unwrap() {
                Ok(line) => print!("{line}"),
                Err(e) => {
                    eprintln!("cones: {e:#}");
                    failed = true;
                }
            }
        }
        Ok(i32::from(failed))
    })
}

pub fn ask(env: &Env, id: &str, text: &str) -> Result<i32> {
    if let Some(code) = installed()? {
        return Ok(code);
    }
    if let Some((host, n)) = peer::split(&config::hosts(env.jobs), id)? {
        print!(
            "{}",
            peer::act(env, host, Request::Ask(n, text.to_owned()))?
        );
        return Ok(0);
    }
    let session = resolve(env, &env.rows()?, id)?;
    let entry = entry(env, &session)?;
    let answer = harness::btw(&entry, &config::policy(env.jobs)?, text, None, None)?
        .context("the copy did not answer")?;
    println!("{}", answer.trim_end());
    Ok(0)
}

pub fn fork(env: &Env, name: Option<&str>, id: &str, text: Option<&str>) -> Result<i32> {
    if let Some(code) = installed()? {
        return Ok(code);
    }
    let rows = env.rows()?;
    let from = sender(env.state, &identified(&rows)?)?;
    if let Some((host, n)) = peer::split(&config::hosts(env.jobs), id)? {
        let number = peer::act(
            env,
            host,
            Request::Fork(
                n,
                peer::identity(env.state, &from)?,
                name.map(str::to_owned),
                text.map(str::to_owned),
            ),
        )?;
        println!("{number}");
        return Ok(0);
    }
    let session = resolve(env, &rows, id)?;
    let number = copy(env, name, &session, text, from)?;
    println!("{number}");
    Ok(0)
}

pub(super) fn copy(
    env: &Env,
    name: Option<&str>,
    session: &str,
    text: Option<&str>,
    from: Sender,
) -> Result<u32> {
    let _reservation = name.map(|n| reserve(env, n, false)).transpose()?;
    let entry = entry(env, session)?;
    let started = launch::fork(env.state, env.claude, &config::policy(env.jobs)?, &entry)?;
    let row = appeared(env, &started.id, started.pid)?;
    let number = files::register(env.state, &row, name)?;
    if let Some(text) = text {
        notes::submit(env.state, env.claude, &row, from, text)?;
    }
    Ok(number)
}

pub fn exchange(json: &str) -> Result<i32> {
    if let Some(code) = installed()? {
        return Ok(code);
    }
    let path = root()?.canonicalize()?.join(".cones-settings");
    ensure!(
        files::owner(&path).as_deref() == Some(files::FILE),
        "restart the folder with cones folder install"
    );
    let (state, claude, jobs): (PathBuf, PathBuf, PathBuf) =
        serde_json::from_slice(&files::read(&path, 64 << 10)?)?;
    config::policy(&jobs)?;
    harness::spec::configure_homes(&config::homes(&jobs));
    crate::fleet::configure_titles(config::original_titles(&jobs));
    peer::exchange(
        &Env {
            state: &state,
            claude: &claude,
            jobs: &jobs,
        },
        json,
    )
}
