//! A host exports only the numbered agents in its own ledger. Commands use that same
//! ledger directly, even while either service is restarting. No request names a local path.
use super::{
    Outcome, Sender,
    command::{self, Env},
    files, inbox, notes,
};
use crate::{
    config::{self, Host},
    output::clean,
    remote,
};
use anyhow::{Context, Result, ensure};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::Write,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

#[derive(Serialize, Deserialize)]
pub(super) enum Request {
    Read(String, Cursors),
    Send(u32, String, String),
    Wait(u32, String, Duration),
    Stop(u32),
    Ask(u32, String),
    Fork(u32, String, Option<String>, Option<String>),
    Start {
        dir: PathBuf,
        tool: Option<String>,
        model: Option<String>,
        name: Option<String>,
        text: String,
    },
}

/// Only the origin can place the caller. Scope its fingerprint to a random, persistent
/// installation id. Never interpret a foreign session id as a local caller or parent.
pub(super) fn identity(state: &Path, from: &Sender) -> Result<String> {
    let dir = state.join("folder");
    crate::private_dir(&dir)?;
    let path = dir.join("origin");
    if !path.exists() {
        let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
        write!(tmp, "{}", uuid::Uuid::new_v4())?;
        tmp.as_file().sync_all()?;
        if let Err(e) = tmp.persist_noclobber(&path)
            && e.error.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(e.into());
        }
    }
    let origin = uuid::Uuid::parse_str(&fs::read_to_string(path)?)?.to_string();
    let digest = Sha256::digest(serde_json::to_vec(&(origin, from))?);
    Ok(format!("{digest:x}")[..24].to_owned())
}

pub(super) fn split<'a>(hosts: &'a [Host], id: &str) -> Result<Option<(&'a Host, u32)>> {
    let Some((name, number)) = id.split_once('/') else {
        return Ok(None);
    };
    let host = remote::find(hosts, name)?;
    let n = number
        .parse::<u32>()
        .ok()
        .filter(|n| *n > 0 && n.to_string() == number)
        .with_context(|| format!("{name}: expected {name}/NUMBER"))?;
    Ok(Some((host, n)))
}

#[derive(Debug)]
pub(super) struct Missing;
impl std::fmt::Display for Missing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("folder not installed there; run `cones folder install`")
    }
}
impl std::error::Error for Missing {}

fn request(state: &Path, host: &Host, req: &Request, limit: Duration) -> Result<String> {
    let json = serde_json::to_string(req)?;
    ensure!(json.len() <= 512 << 10, "folder request too large");
    remote::folder(state, host, &json, limit)
        .map_err(|(f, reached)| {
            let e = anyhow::Error::new(f);
            match req {
                Request::Read(..) | Request::Wait(..) | Request::Ask(..) => e,
                Request::Send(..) if reached => e.context("the note may have arrived"),
                Request::Send(..) => e.context("not sent"),
                _ if reached => e.context("the request may have been carried out"),
                _ => e,
            }
        })?
        .context(Missing)
}

pub(super) fn act(env: &Env, host: &Host, req: Request) -> Result<String> {
    let name = &host.name;
    let limit = if matches!(req, Request::Start { .. } | Request::Fork(..)) {
        remote::START
    } else {
        remote::ACT
    };
    (|| {
        let reply = clean(&request(env.state, host, &req, limit)?);
        match req {
            Request::Start { .. } | Request::Fork(..) => {
                let n = reply.trim().parse::<u32>()?;
                ensure!(n > 0, "invalid agent number");
                Ok(format!("{name}/{n}"))
            }
            Request::Stop(n) => Ok(if reply.trim() == format!("stopped {n}") {
                format!("stopped {name}/{n}\n")
            } else {
                format!("{name}/{n}: {reply}")
            }),
            _ => Ok(reply),
        }
    })()
    .with_context(|| name.clone())
}

pub(super) fn wait(
    state: &Path,
    host: &Host,
    n: u32,
    who: &str,
    deadline: Option<Instant>,
) -> Result<(String, Outcome)> {
    let mut answered: Option<Instant> = None;
    loop {
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Ok((String::new(), Outcome::RanOut));
        }
        let left = deadline.map(|d| d.saturating_duration_since(Instant::now()));
        let turn = Duration::from_secs(30).min(left.unwrap_or(Duration::MAX));
        let limit = (turn + remote::READ).min(left.unwrap_or(Duration::MAX));
        let result = request(state, host, &Request::Wait(n, who.into(), turn), limit);
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Ok((String::new(), Outcome::RanOut));
        }
        let reply = match result {
            Err(e)
                if answered.is_some_and(|at| at.elapsed() < remote::REST_MAX)
                    && e.downcast_ref::<remote::Failure>()
                        .is_some_and(|f| f.unreachable && !remote::refused(&f.why)) =>
            {
                let left = deadline.map(|d| d.saturating_duration_since(Instant::now()));
                std::thread::sleep(super::poll(remote::REST).min(left.unwrap_or(Duration::MAX)));
                continue;
            }
            other => other?,
        };
        let (title, mut outcome): (String, Outcome) =
            serde_json::from_str(&reply).map_err(|_| anyhow::anyhow!("unreadable wait answer"))?;
        match &mut outcome {
            Outcome::RanOut => {
                answered = Some(Instant::now());
                continue;
            }
            Outcome::Answer(s) | Outcome::NeedsYou(s) | Outcome::Failed(s) => *s = clean(s),
            _ => {}
        }
        return Ok((clean(&title), outcome));
    }
}

/// Called by the host's cones. All target resolution below stays on this Mac.
pub(super) fn exchange(env: &Env, json: &str) -> Result<i32> {
    let from = |id: String| -> Result<Sender> {
        ensure!(
            id.len() == 24 && id.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid sender"
        );
        Ok(Sender::Other(format!("remote {id}")))
    };
    let session = |n: u32| -> Result<String> {
        let map = files::load(env.state)?;
        let (sid, _) = map
            .find(&n.to_string())
            .filter(|(_, a)| a.number == Some(n) && n > 0)
            .with_context(|| format!("no agent {n}"))?;
        Ok(sid.to_owned())
    };
    match serde_json::from_str(json)? {
        Request::Read(alias, cursors) => {
            println!("{}", serde_json::to_string(&read(env, &alias, &cursors)?)?)
        }
        Request::Wait(n, who, turn) => {
            let deadline = Some(Instant::now() + turn.min(Duration::from_secs(30)));
            let sid = session(n)?;
            let mut title = String::new();
            let outcome = if let Some(rows) = env.wait_rows(deadline)? {
                let row = rows.iter().find(|s| s.session_id == sid);
                title = row.and_then(|s| s.title.clone()).unwrap_or_default();
                super::answer(env, &sid, &from(who)?, row, deadline)?
            } else {
                Outcome::RanOut
            };
            println!("{}", serde_json::to_string(&(title, outcome))?);
        }
        Request::Send(n, who, text) => {
            let row = command::awake(env, &env.rows()?, &session(n)?)?;
            notes::submit(env.state, env.claude, &row, from(who)?, &text)?;
            println!("sent {n}");
        }
        Request::Stop(n) => {
            session(n)?;
            return command::stop(env, &[n.to_string()]);
        }
        Request::Ask(n, text) => {
            session(n)?;
            return command::ask(env, &n.to_string(), &text);
        }
        Request::Fork(n, who, name, text) => {
            let number = command::copy(
                env,
                name.as_deref(),
                &session(n)?,
                text.as_deref(),
                from(who)?,
            )?;
            println!("{number}");
        }
        Request::Start {
            dir,
            tool,
            model,
            name,
            text,
        } => {
            let dir = crate::expand_path(&dir, &dirs::home_dir().context("missing home")?)?;
            let number = command::begin(
                env,
                tool.as_deref(),
                model.as_deref(),
                name.as_deref(),
                None,
                &dir,
                &text,
            )?;
            println!("{number}");
        }
    }
    Ok(0)
}

/// Bind a taken inbox to the destination, even if the alias is reassigned.
fn key(host: &Host) -> String {
    let digest = Sha256::digest(format!("{}\0{}", host.name, host.ssh));
    format!("@{digest:x}")
}
fn recipient(host: &Host, n: u32) -> String {
    format!("{}.{n}", key(host))
}

fn journal(state: &Path, id: &str) -> PathBuf {
    state.join("folder/outgoing").join(id)
}

/// A nonempty record means "may have arrived". Persist it *before* giving ssh
/// anything. An empty receipt still owns the pickup until handed() retires it.
/// A live writer holds only its own record lock, never a publication lock.
pub(super) fn send(
    state: &Path,
    host: &Host,
    n: u32,
    who: &str,
    text: &str,
    pickup: Option<&str>,
) -> Result<()> {
    let dir = journal(state, &recipient(host, n));
    crate::private_dir(&dir)?;
    let path = dir.join(
        pickup
            .map(str::to_owned)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
    );
    let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
    tmp.as_file().lock_exclusive()?;
    tmp.write_all(text.as_bytes())?;
    if !text.ends_with('\n') {
        tmp.write_all(b"\n")?;
    }
    tmp.as_file().sync_all()?;
    let receipt = match tmp.persist_noclobber(&path) {
        Ok(f) => f,
        Err(e) if pickup.is_some() && e.error.kind() == std::io::ErrorKind::AlreadyExists => {
            return Ok(());
        }
        Err(e) => return Err(e.into()),
    };
    File::open(&dir)?.sync_all()?;
    let req = Request::Send(n, who.to_owned(), text.to_owned());
    let result = request(state, host, &req, remote::ACT).and_then(|s| {
        ensure!(s.trim() == format!("sent {n}"), "missing delivery receipt");
        Ok(())
    });
    if let Err(e) = result {
        if pickup.is_some() {
            eprintln!("cones: {}/{n}: {e:#}", host.name);
            return Ok(());
        }
        return Err(e.context(format!("check {}/{n}/inbox.unsent", host.name)));
    }
    receipt.set_len(0)?;
    receipt.sync_all()?;
    if pickup.is_none() {
        fs::remove_file(path)?
    }
    Ok(())
}

pub(super) fn pickup(env: &Env, p: &inbox::Pickup) -> Result<()> {
    let hosts = config::hosts(env.jobs);
    let (id, n) = p
        .session_id
        .split_once('.')
        .context("invalid remote pickup")?;
    let host = hosts
        .iter()
        .find(|h| key(h) == id)
        .context("host removed")?;
    let n = n.parse::<u32>()?;
    ensure!(
        n > 0 && recipient(host, n) == p.session_id,
        "invalid remote pickup"
    );
    send(
        env.state,
        host,
        n,
        &identity(env.state, &Sender::Other("unknown".into()))?,
        &p.text,
        Some(&p.key),
    )
}

pub(super) fn retired(state: &Path, p: &inbox::Pickup) {
    if p.session_id
        .split_once('.')
        .is_some_and(|(id, n)| is_host(id) && n.parse::<u32>().is_ok())
    {
        let path = journal(state, &p.session_id).join(&p.key);
        if path
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() == 0)
        {
            let _ = fs::remove_file(path);
        }
    }
}

fn unsent(state: &Path, id: &str, archive: bool) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut records = files::list(&journal(state, id));
    records.sort_by_key(|(p, _)| p.clone());
    for (path, m) in records {
        if !m.is_file()
            || m.len() == 0
            || path
                .file_name()
                .is_none_or(|s| s.as_encoded_bytes().starts_with(b"."))
        {
            continue;
        }
        let mut file = files::open(&path, OpenOptions::new().read(true).write(archive))?;
        if FileExt::try_lock_exclusive(&file).is_err() {
            continue;
        }
        if !archive {
            std::io::Read::read_to_end(&mut file, &mut out)?;
            continue;
        }
        // A crash after saving the orphan must not save it twice. Leave an
        // empty receipt in place until handed() retires the corresponding pickup.
        let dir = state.join("folder/orphans");
        crate::private_dir(&dir)?;
        let name = path.file_name().unwrap().to_string_lossy();
        let to = dir.join(format!("{id}.{name}.inbox.unsent"));
        let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
        std::io::copy(&mut file, &mut tmp)?;
        tmp.as_file().sync_all()?;
        if let Err(e) = tmp.persist_noclobber(&to) {
            ensure!(
                e.error.kind() == std::io::ErrorKind::AlreadyExists
                    && files::read(&to, m.len() + 1)? == files::read(&path, m.len() + 1)?,
                "cannot save {}",
                to.display()
            );
        }
        File::open(&dir)?.sync_all()?;
        file.set_len(0)?;
        file.sync_all()?;
    }
    Ok(out)
}

const TROUBLE: &str = "trouble a note may not have arrived, see inbox.unsent\n";
const NAMES: [&str; 4] = ["status", "result", "mail", "log"];
const MAX: u64 = 4 << 20;
const COUNT: usize = 512;
type Cursor = (usize, u64);
type Cursors = BTreeMap<u32, [Option<Cursor>; 4]>;
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Change {
    Write(usize, String),
    Omitted(String),
}
type Snapshot = BTreeMap<u32, [Option<Change>; 4]>;

fn cursor(bytes: &[u8]) -> Cursor {
    let hash = Sha256::digest(bytes);
    (
        bytes.len(),
        u64::from_be_bytes(hash[..8].try_into().unwrap()),
    )
}

fn content(path: &Path) -> Result<Vec<u8>> {
    ensure!(
        path.symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.nlink() == 1)
            && files::owner(path).as_deref() == Some(files::FILE),
        "not a folder file"
    );
    let data = files::read(path, MAX + 1)?;
    ensure!(data.len() as u64 <= MAX, "exceeds 4 MiB");
    Ok(data)
}

fn change(
    root: &Path,
    alias: &str,
    n: u32,
    name: &str,
    old: Option<Cursor>,
    bytes: &mut usize,
) -> Result<Option<Change>> {
    let mut data = content(&root.join(n.to_string()).join(name))?;
    if name == "log"
        && let Err(e) = std::str::from_utf8(&data)
        && e.error_len().is_none()
    {
        data.truncate(e.valid_up_to());
    }
    // A command copied from result must address this agent even if the
    // reader has a local agent with the same number.
    if name == "result"
        && data
            == format!(
                "working: to wait for the answer run: {} {n}\n",
                root.join("wait").display()
            )
            .as_bytes()
    {
        data = format!("working: to wait for the answer run: ~/agents/wait {alias}/{n}\n")
            .into_bytes();
    }
    let mut offset = 0;
    if let Some(old) = old
        && data
            .get(..old.0)
            .is_some_and(|prefix| cursor(prefix) == old)
    {
        if old.0 == data.len() {
            return Ok(None);
        }
        if name == "log" {
            offset = old.0
        }
    }
    let text = String::from_utf8(data[offset..].to_vec())?;
    let size = serde_json::to_string(&text)?.len();
    ensure!(*bytes + size <= 32 << 20, "deferred to next read");
    *bytes += size;
    Ok(Some(Change::Write(offset, text)))
}

/// A cursor identifies the entire local copy. For a growing log a matching
/// prefix suffices. After rotation or damage reset the same inode in place.
fn read(env: &Env, alias: &str, cursors: &Cursors) -> Result<Snapshot> {
    let root = command::root()?.canonicalize()?;
    let mut snapshot = Snapshot::new();
    let mut bytes = 0;
    for (sid, a) in files::load(env.state)?.agents {
        let Some(n) = a.number.filter(|n| *n > 0 && a.ended.is_none()) else {
            continue;
        };
        let dir = root.join(n.to_string());
        ensure!(snapshot.len() < COUNT, "more than {COUNT} agents");
        let mut changes: [Option<Change>; 4] = Default::default();
        if files::owner(&dir).as_deref() == Some(&sid) {
            changes = std::array::from_fn(|i| {
                let name = NAMES[i];
                let old = cursors.get(&n).and_then(|c| c[i]);
                change(&root, alias, n, name, old, &mut bytes)
                    .unwrap_or_else(|e| Some(Change::Omitted(e.to_string())))
            });
        } else {
            changes[0] = Some(Change::Omitted("agent unavailable".into()));
        }
        snapshot.insert(n, changes);
    }
    Ok(snapshot)
}

fn fetch(state: &Path, host: &Host, dir: &Path) -> Result<(Cursors, Snapshot)> {
    let mut cursors = Cursors::new();
    for (n, at) in children(dir, &key(host)) {
        let saved = NAMES.map(|name| {
            content(&at.join(name)).ok().map(|data| {
                if name == "status" {
                    cursor(data.strip_suffix(TROUBLE.as_bytes()).unwrap_or(&data))
                } else {
                    cursor(&data)
                }
            })
        });
        cursors.insert(n, saved);
    }
    let answer = request(
        state,
        host,
        &Request::Read(host.name.clone(), cursors.clone()),
        remote::READ,
    )?;
    let snapshot: Snapshot = serde_json::from_str(&answer).context("unreadable folder answer")?;
    ensure!(snapshot.len() <= COUNT, "too many agents");
    ensure!(!snapshot.contains_key(&0), "invalid agent number");
    Ok((cursors, snapshot))
}

fn children(dir: &Path, id: &str) -> Vec<(u32, PathBuf)> {
    if files::owner(dir).as_deref() != Some(id) {
        return vec![];
    }
    files::list(dir)
        .into_iter()
        .filter_map(|(p, m)| {
            let n = p.file_name()?.to_str()?.parse::<u32>().ok()?;
            (m.is_dir()
                && n > 0
                && p.ends_with(n.to_string())
                && files::owner(&p)? == format!("{id}.{n}"))
            .then_some((n, p))
        })
        .collect()
}

fn directory(root: &Path, path: &Path, id: &str) -> Result<()> {
    if path.symlink_metadata().is_err() {
        let new = files::temporary(root);
        fs::DirBuilder::new().mode(0o700).create(&new)?;
        files::mark(&new, id)?;
        files::rename(&new, path, files::EXCL)?;
    }
    ensure!(
        path.symlink_metadata()?.is_dir() && files::owner(path).as_deref() == Some(id),
        "{} already exists, left alone",
        path.display()
    );
    Ok(())
}

fn put(path: &Path, data: &[u8]) -> Result<()> {
    ensure!(
        path.symlink_metadata().is_err() || files::owner(path).as_deref() == Some(files::FILE),
        "{} is not ours",
        path.display()
    );
    files::replace_if(path, data)
}

fn apply(at: &Path, old: Option<&[Option<Cursor>; 4]>, changes: [Option<Change>; 4]) -> String {
    let mut omitted = String::new();
    for (i, change) in changes.into_iter().enumerate() {
        let Some(change) = change else { continue };
        let path = at.join(NAMES[i]);
        let result = (|| -> Result<()> {
            let (offset, text) = match change {
                Change::Write(offset, text) => (offset, text),
                Change::Omitted(why) => anyhow::bail!(
                    "{}",
                    clean(&why)
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .chars()
                        .take(180)
                        .collect::<String>()
                ),
            };
            ensure!(
                offset.saturating_add(text.len()) <= MAX as usize,
                "oversized file"
            );
            ensure!(
                offset == 0
                    || NAMES[i] == "log" && old.and_then(|c| c[i]).is_some_and(|c| c.0 == offset),
                "invalid offset"
            );
            if NAMES[i] != "log" || path.symlink_metadata().is_err() {
                ensure!(offset == 0, "log missing");
                return put(&path, text.as_bytes());
            }
            let bytes = content(&path)?;
            ensure!(
                offset == 0 || old.and_then(|c| c[i]) == Some(cursor(&bytes)),
                "log changed"
            );
            let mut log = files::open(&path, OpenOptions::new().append(true))?;
            let m = log.metadata()?;
            ensure!(
                m.is_file()
                    && m.nlink() == 1
                    && m.ino() == path.symlink_metadata()?.ino()
                    && files::owner(&path).as_deref() == Some(files::FILE),
                "log replaced"
            );
            if offset == 0 {
                log.set_len(0)?
            }
            Ok(log.write_all(text.as_bytes())?)
        })();
        if let Err(e) = result {
            omitted += &format!("  [{} omitted: {e}]", NAMES[i]);
        }
    }
    omitted
}

fn orphan(state: &Path, path: &Path) -> Result<()> {
    let dir = state.join("folder/orphans");
    crate::private_dir(&dir)?;
    let name = path.file_name().unwrap().to_string_lossy();
    files::rename(
        path,
        &dir.join(format!("{}.{name}", uuid::Uuid::new_v4())),
        files::EXCL,
    )?;
    Ok(())
}

fn remove_agent(state: &Path, at: &Path, id: &str) -> Result<()> {
    ensure!(files::owner(at).as_deref() == Some(id), "agent moved");
    unsent(state, id, true)?;
    for name in NAMES.into_iter().chain(["inbox", "inbox.unsent"]) {
        let path = at.join(name);
        if files::owner(&path).as_deref() != Some(files::FILE) {
            continue;
        }
        if name == "inbox" {
            orphan(state, &path)?;
        } else {
            files::remove(&path, false)?;
        }
    }
    let _ = files::remove(at, true);
    Ok(())
}

/// Also called by uninstall with no hosts. Taken files can outlive both
/// their directory and their writer. Move them whole, including any open fd.
pub(super) fn prune(root: &Path, state: &Path, hosts: &[Host]) -> Result<()> {
    for (dir, m) in files::list(root) {
        if !m.is_dir() {
            continue;
        }
        let Some(id) = files::owner(&dir).filter(|id| is_host(id)) else {
            continue;
        };
        if hosts.iter().any(|h| key(h) == id && dir.ends_with(&h.name)) {
            continue;
        }
        for (n, at) in children(&dir, &id) {
            remove_agent(state, &at, &format!("{id}.{n}"))?
        }
        let _ = files::remove(&dir, true);
    }
    for (path, m) in files::list(&state.join("folder/taken")) {
        if m.is_file()
            && let Some(id) = path
                .file_name()
                .and_then(|s| s.to_str())
                .and_then(|s| s.split('.').nth(2))
            && is_host(id)
            && !hosts.iter().any(|h| key(h) == id)
        {
            orphan(state, &path)?;
        }
    }
    Ok(())
}

pub(super) fn is_host(id: &str) -> bool {
    id.len() == 65
        && id
            .strip_prefix('@')
            .is_some_and(|k| k.bytes().all(|b| b.is_ascii_hexdigit()))
}

#[derive(Default)]
pub(super) struct Mirrors {
    initialized: bool,
    watches: BTreeMap<String, Watch>,
    pub hosts: Vec<Host>,
    pub table: String,
}
struct Watch {
    pending: Option<std::sync::mpsc::Receiver<Result<(Cursors, Snapshot)>>>,
    next: Instant,
    failed: u32,
    error: Option<String>,
    answered: Option<std::time::SystemTime>,
    omitted: BTreeMap<u32, String>,
}

impl Mirrors {
    pub fn width(&self) -> usize {
        self.hosts
            .iter()
            .map(|h| h.name.len() + 12)
            .max()
            .unwrap_or(8)
    }

    pub fn tick(&mut self, root: &Path, env: &Env) -> Result<()> {
        let hosts = config::folder_hosts(env.jobs)?;
        ensure!(root.symlink_metadata()?.is_dir(), "agents folder replaced");
        let root = root.canonicalize()?;
        let state = env.state.canonicalize()?;
        if !self.initialized || self.hosts != hosts {
            prune(&root, &state, &hosts)?;
            self.watches
                .retain(|id, _| hosts.iter().any(|h| key(h) == *id));
            self.hosts = hosts;
            self.initialized = true;
        }
        self.table.clear();
        let width = self.width();
        for host in &self.hosts {
            let name = &host.name;
            let watch = self.watches.entry(key(host)).or_insert_with(|| Watch {
                pending: None,
                next: Instant::now(),
                failed: 0,
                error: None,
                answered: None,
                omitted: BTreeMap::new(),
            });
            if let Err(e) = watch.tick(&root, &state, host, width, &mut self.table) {
                self.table += &format!("{name}: {e:#}\n");
            }
        }
        Ok(())
    }
}
impl Watch {
    fn tick(
        &mut self,
        root: &Path,
        state: &Path,
        host: &Host,
        width: usize,
        table: &mut String,
    ) -> Result<()> {
        let name = &host.name;
        ensure!(
            files::fits(name) || name.bytes().all(|b| b.is_ascii_digit()),
            "reserved folder name, choose another host name"
        );
        let dir = root.join(name);
        if name.parse::<u32>().is_ok() {
            ensure!(
                files::load(state)?.find(name).is_none(),
                "local agent has this number, choose another host name"
            );
        }
        let id = key(host);
        directory(root, &dir, &id)?;
        let stamp = state.join("folder").join(&id);
        if self.answered.is_none() {
            self.answered = stamp.symlink_metadata().and_then(|m| m.modified()).ok();
        }
        if let Some(reply) = self.pending.as_ref().and_then(|rx| match rx.try_recv() {
            Ok(r) => Some(r),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                Some(Err(anyhow::anyhow!("folder read stopped")))
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
        }) {
            self.pending = None;
            match reply {
                Ok((old, snapshot)) => {
                    self.next = Instant::now() + super::poll(remote::REST);
                    self.error = None;
                    self.failed = 0;
                    self.answered = Some(std::time::SystemTime::now());
                    files::replace(&stamp, b"", 0o600)?;
                    self.omitted.clear();
                    for (n, at) in children(&dir, &id) {
                        if !snapshot.contains_key(&n)
                            && let Err(e) = remove_agent(state, &at, &recipient(host, n))
                        {
                            self.omitted.insert(n, format!("  [{e:#}]"));
                        }
                    }
                    for (n, changes) in snapshot {
                        let at = dir.join(n.to_string());
                        match directory(root, &at, &recipient(host, n)) {
                            Ok(()) => {
                                self.omitted.insert(n, apply(&at, old.get(&n), changes));
                            }
                            Err(e) => *table += &format!("{name}/{n}: {e:#}\n"),
                        }
                    }
                }
                Err(e) => {
                    let why = clean(&format!("{e:#}"))
                        .chars()
                        .take(512)
                        .collect::<String>();
                    self.next = Instant::now() + super::poll(remote::rest(&why, self.failed));
                    self.failed += 1;
                    self.error = Some(why);
                }
            }
        }
        if self.pending.is_none() && Instant::now() >= self.next {
            let (tx, rx) = std::sync::mpsc::channel();
            let (host, state, dir) = (host.clone(), state.to_owned(), dir.clone());
            std::thread::spawn(move || {
                let _ = tx.send(fetch(&state, &host, &dir));
            });
            self.pending = Some(rx);
        }

        let warning = self.error.as_ref().map(|e| {
            let age = self
                .answered
                .map(|at| format!("last answer {} ago", crate::fleet::age(at.into())))
                .unwrap_or_else(|| "no answer yet".into());
            format!("{} ({age})", e.lines().next().unwrap_or_default())
        });
        *table += &format!(
            "{name}: {}\n",
            warning.as_deref().unwrap_or(if self.answered.is_some() {
                "online"
            } else {
                "connecting"
            })
        );
        // A command can beat the first snapshot, then lose the connection.
        // Even then its journal has to be visible on this Mac.
        if warning.is_some() || self.answered.is_none() {
            for (record, m) in files::list(&state.join("folder/outgoing")) {
                if m.is_dir()
                    && let Some((dest, number)) = record
                        .file_name()
                        .and_then(|s| s.to_str())
                        .and_then(|s| s.split_once('.'))
                    && dest == id
                    && let Ok(n) = number.parse::<u32>()
                    && n > 0
                    && n.to_string() == number
                    && dir.join(number).symlink_metadata().is_err()
                    && !unsent(state, &recipient(host, n), false)?.is_empty()
                {
                    directory(root, &dir.join(number), &recipient(host, n))?;
                }
            }
        }
        for (n, at) in children(&dir, &id) {
            let owner = recipient(host, n);
            let unsent = unsent(state, &owner, false)?;
            let status_path = at.join("status");
            let omitted = self.omitted.get(&n).map_or("", String::as_str);
            if status_path.symlink_metadata().is_err() && unsent.is_empty() && omitted.is_empty() {
                continue;
            }
            let update = || -> Result<()> {
                let path = at.join("inbox");
                if path.symlink_metadata().is_err() {
                    put(&path, b"")?
                }
                if files::owner(&path).as_deref() == Some(files::FILE)
                    && path.symlink_metadata()?.len() > 0
                {
                    inbox::take(&at, state, &owner, true)?;
                }
                let path = at.join(files::UNSENT);
                if !unsent.is_empty() {
                    put(&path, &unsent)?;
                }
                Ok(())
            };
            let mut trouble = update()
                .err()
                .map(|e| format!("  [{e:#}]"))
                .unwrap_or_default();
            let status = content(&status_path)
                .ok()
                .and_then(|s| String::from_utf8(s).ok())
                .unwrap_or_default();
            let status = if status.starts_with("host: ") {
                status.split_once('\n').map_or("", |(_, s)| s)
            } else {
                &status
            };
            let mut shown = String::new();
            if let Some(w) = &warning {
                shown += "host: ";
                shown += w;
                shown.push('\n')
            }
            shown += status;
            if !unsent.is_empty() && !shown.contains("inbox.unsent") {
                shown += TROUBLE;
            }
            if let Err(e) = put(&status_path, shown.as_bytes()) {
                trouble += &format!("  [{e:#}]");
            }
            let status = clean(status).replace('\t', " ");
            let field = |field: &str| {
                status
                    .lines()
                    .find_map(|l| l.strip_prefix(field))
                    .unwrap_or("")
                    .trim()
            };
            let parent = field("parent ")
                .parse::<u32>()
                .ok()
                .filter(|p| *p > 0)
                .map(|p| format!("{name}/{p}"))
                .unwrap_or_default();
            let state = status
                .lines()
                .next()
                .unwrap_or("unknown")
                .split(':')
                .next()
                .unwrap_or_default();
            let title = field("name ").chars().take(24).collect::<String>();
            let folder = format!("{}{omitted}{trouble}", field("folder "));
            *table += &clean(&files::ps_row(
                width,
                [
                    &format!("{name}/{n}"),
                    state,
                    field("tool "),
                    &title,
                    &parent,
                    &folder,
                ],
            ));
        }
        Ok(())
    }
}
