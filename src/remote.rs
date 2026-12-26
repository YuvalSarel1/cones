//! Other Macs that run cones, reached over ssh. The remote's own `cones` does the work and
//! this side only asks: `cones ls --json` for rows, `cones launch` for a start, and the same
//! command with the host's own id for whatever acts on one session. Nothing is installed,
//! forwarded or left running there. See docs/config.md for the setting.
//!
//! The ssh command is the constant `/bin/sh -s` and everything else is a script on stdin, so
//! the login shell on the far side, whichever it is, never parses a prompt or a path. The
//! script quotes each value for POSIX sh and sits in one brace group, which sh runs only once
//! it has read the closing brace: a connection that drops midway runs nothing.
use crate::{config::Host, fleet::Session, output};
use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::{
    ffi::{OsStr, OsString},
    io::{Read, Seek, SeekFrom, Write},
    os::unix::{ffi::OsStrExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

/// The first release whose `ls --json` rows carry the top-level `id` this reads.
const OLDEST: &str = "0.4.39";
/// `cones --version` of every release before it, as sh patterns, so none is asked to start
/// anything.
const OLDER: &str =
    r#""cones 0."[0-3].*|"cones 0.4."[0-9]|"cones 0.4."[12][0-9]|"cones 0.4.3"[0-8]"#;
/// Set for every command run on a remote: its `ls` leaves out its own hosts, so two Macs that
/// list each other do not ask in circles, and its `rm` takes only a session or a run.
pub const NO_HOSTS: &str = "CONES_NO_HOSTS";
/// How long a read may take, longer than ssh needs to notice a dead shared connection.
pub(crate) const READ: Duration = Duration::from_secs(15);
/// A start waits for the harness to name its session.
pub(crate) const START: Duration = Duration::from_secs(120);
/// Any other command. Compaction takes up to ten minutes and a side question has no limit of
/// its own; a dead link is noticed long before this.
pub(crate) const ACT: Duration = Duration::from_secs(30 * 60);
/// Seconds between the end of one read and the next, doubling to `REST_MAX` while they fail.
pub(crate) const REST: Duration = Duration::from_secs(5);
pub(crate) const REST_MAX: Duration = Duration::from_secs(60);
/// After a login was refused: asking every minute can lock an account, and only the owner can
/// fix it.
const REFUSED: Duration = Duration::from_secs(600);
/// The most of an answer that is read.
const ANSWER: u64 = 64 * 1024 * 1024;
/// Rows older than this say so.
const FRESH: chrono::TimeDelta = chrono::TimeDelta::seconds(20);

/// What the script prints before anything of ours, so a login shell's own output is skipped.
/// Where cones and the harnesses install, after the few a non-interactive ssh shell has.
const PATHS: &str = "$PATH:$HOME/.local/bin:$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin";
const HELLO: &str = "cones-remote-hello";
const READY: &str = "cones-remote-ready";

/// Why a host gave no answer.
#[derive(Debug, Clone)]
pub struct Failure {
    /// ssh itself did not get through, as opposed to an answer cones cannot use.
    pub unreachable: bool,
    pub why: String,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.unreachable {
            f.write_str("unreachable: ")?;
        }
        f.write_str(&self.why)
    }
}
impl std::error::Error for Failure {}

fn failure(unreachable: bool, why: impl Into<String>) -> Failure {
    Failure {
        unreachable,
        why: why.into(),
    }
}

/// One row of a host's `cones ls --json`. `id` and `value["id"]` are `HOST:ID`, which no local
/// session, run or job is ever called.
#[derive(Debug, Clone)]
pub struct Row {
    pub id: String,
    pub status: String,
    pub value: Value,
    /// Absent for a run that never started a session.
    pub session: Option<Session>,
}

#[derive(Debug, Clone, Default)]
pub struct Roster {
    /// The remote's home directory with symlinks resolved, as cones reports folders there.
    pub home: PathBuf,
    pub rows: Vec<Row>,
}

impl Roster {
    /// A remote folder as `HOST:~/path`.
    pub fn folder(&self, host: &str, dir: &Path) -> String {
        match dir.strip_prefix(&self.home) {
            Ok(rest) if rest.as_os_str().is_empty() => format!("{host}:~"),
            Ok(rest) if !self.home.as_os_str().is_empty() => {
                format!("{host}:~/{}", rest.display())
            }
            _ => format!("{host}:{}", dir.display()),
        }
    }
}

pub fn find<'a>(hosts: &'a [Host], name: &str) -> Result<&'a Host> {
    hosts.iter().find(|h| h.name == name).with_context(|| {
        if hosts.is_empty() {
            format!("no host {name}: the settings file lists no `hosts`; see `cones config`")
        } else {
            let names: Vec<_> = hosts.iter().map(|h| h.name.as_str()).collect();
            format!("no host {name}; `hosts` lists {}", names.join(", "))
        }
    })
}

/// The host `HOST:ID` names, and the id it knows the session by.
pub fn split<'a, 'b>(hosts: &'a [Host], id: &'b str) -> Option<(&'a Host, &'b str)> {
    let (name, native) = id.split_once(':')?;
    Some((hosts.iter().find(|h| h.name == name)?, native))
}

/// A session or run id as any harness or T3 Code writes one, which no shell or flag parser
/// reads as more. T3 thread ids can hold colons, as in `mcp:launch:ID`.
fn native(id: &str) -> Result<&str> {
    ensure!(
        id.starts_with(|c: char| c.is_ascii_alphanumeric())
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.:".contains(c)),
        "{id:?} is not a session id"
    );
    Ok(id)
}

/// Refuse an id that names a session on another machine, before anything local is looked up.
pub fn refuse(hosts: &[Host], id: &str, verb: &str) -> Result<()> {
    if let Some((host, _)) = split(hosts, id) {
        bail!(
            "{id} is on {}, and `cones {verb}` does not reach remote hosts yet; run it there",
            host.name
        );
    }
    Ok(())
}

fn quote(out: &mut Vec<u8>, value: &OsStr) {
    out.push(b'\'');
    for &b in value.as_bytes() {
        match b {
            b'\'' => out.extend_from_slice(b"'\\''"),
            _ => out.push(b),
        }
    }
    out.push(b'\'');
}

/// The script that runs the remote's `cones` with `args`. A non-interactive ssh shell often has
/// only the system directories on PATH, so where cones installs are appended to it.
fn script(args: &[OsString]) -> Vec<u8> {
    let mut out = format!(
        "{{\n\
         PATH=\"{PATHS}\"\n\
         export PATH\n\
         printf '\\n%s\\n%s\\n' {HELLO} \"$(cd && pwd -P)\"\n\
         command -v cones >/dev/null 2>&1 || exit 127\n\
         version=$(cones --version </dev/null) || exit 126\n\
         printf '%s\\n' \"$version\"\n\
         case $version in {OLDER}) exit 125;; \"cones \"[0-9]*) ;; *) exit 126;; esac\n\
         echo {READY}\n\
         {NO_HOSTS}=1 cones"
    )
    .into_bytes();
    for arg in args {
        out.push(b' ');
        quote(&mut out, arg);
    }
    out.extend_from_slice(b" </dev/null\nexit $?\n}\n");
    out
}

/// A connection kept for the next read, when the socket's path is one ssh can take: short enough
/// for a Unix socket with the suffix ssh adds, and free of what its option syntax expands.
fn sharing(state: &Path, host: &Host) -> Vec<String> {
    let dir = state.join("ssh");
    let text = dir.to_string_lossy();
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-+@".contains(c);
    if text.len() > 37 || !text.chars().all(plain) || crate::private_dir(&dir).is_err() {
        return alone();
    }
    // `%C` leaves out the alias, and two that differ only in a ProxyCommand are two machines.
    let alias = host.ssh.bytes().fold(0u16, |h, b| {
        h.wrapping_mul(251).wrapping_add(u16::from(b) + 1)
    });
    vec![
        "ControlMaster=auto".into(),
        format!("ControlPath={text}/{alias:04x}-%C"),
        "ControlPersist=60".into(),
    ]
}

/// A connection of its own, whatever ~/.ssh/config shares.
fn alone() -> Vec<String> {
    vec!["ControlMaster=no".into(), "ControlPath=none".into()]
}

/// What every ssh here is told, and how it shares a connection.
fn options(c: &mut Command, sharing: &[String]) {
    for option in [
        // Never a password, passphrase or host key question.
        "BatchMode=yes",
        "ConnectTimeout=5",
        "ServerAliveInterval=4",
        "ServerAliveCountMax=2",
        // What an alias sets for a person's own login.
        "RemoteCommand=none",
        "ClearAllForwardings=yes",
        "ForwardAgent=no",
        "ForwardX11=no",
        "LogLevel=ERROR",
    ] {
        c.args(["-o", option]);
    }
    for option in sharing {
        c.args(["-o", option]);
    }
}

fn ssh(state: &Path, host: &Host) -> Command {
    let mut c = Command::new("ssh");
    c.arg("-T");
    options(&mut c, &sharing(state, host));
    c.args(["--", &host.ssh, "/bin/sh -s"]);
    // A jump host's own ssh does not inherit BatchMode: with no terminal of its own and no
    // askpass it cannot ask either. The new session is also the group a timeout kills.
    c.env("SSH_ASKPASS_REQUIRE", "never");
    // SAFETY: setsid is async-signal-safe.
    unsafe {
        c.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    c
}

struct Answer {
    home: PathBuf,
    /// What cones printed there.
    stdout: String,
    stderr: String,
    /// Its exit code.
    code: i32,
}

/// Run the remote's `cones` once. `Err` with `reached` set means cones may have started there.
fn ask(
    state: &Path,
    host: &Host,
    args: &[OsString],
    within: Duration,
) -> Result<Answer, (Failure, bool)> {
    let local = |e: std::io::Error| {
        (
            failure(false, format!("ssh could not run here: {e}")),
            false,
        )
    };
    // Files rather than pipes: a shared connection outlives this ssh and may hold a pipe open.
    let file = || tempfile::tempfile().map_err(local);
    let (mut input, mut out, mut err) = (file()?, file()?, file()?);
    input.write_all(&script(args)).map_err(local)?;
    input.seek(SeekFrom::Start(0)).map_err(local)?;
    let mut child = ssh(state, host)
        .stdin(Stdio::from(input))
        .stdout(Stdio::from(out.try_clone().map_err(local)?))
        .stderr(Stdio::from(err.try_clone().map_err(local)?))
        .spawn()
        .map_err(local)?;
    let deadline = Instant::now() + within;
    let status = loop {
        match child.try_wait().map_err(local)? {
            Some(status) => break Some(status),
            None if Instant::now() >= deadline => {
                // SAFETY: the child called setsid, so its pid names a group of its own.
                unsafe { libc::killpg(child.id() as i32, libc::SIGKILL) };
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    let read = |f: &mut std::fs::File| {
        let mut bytes = Vec::new();
        let _ = f.seek(SeekFrom::Start(0));
        let _ = f.take(ANSWER).read_to_end(&mut bytes);
        String::from_utf8_lossy(&bytes).into_owned()
    };
    let (stdout, stderr) = (read(&mut out), read(&mut err));
    let said = output::clean(&stderr);
    let said = said.lines().map(str::trim).rfind(|l| !l.is_empty());
    let hello = format!("\n{HELLO}\n");
    let Some((_, answer)) = stdout.split_once(&hello) else {
        return Err((
            match status.map(|s| s.code()) {
                None => failure(true, format!("no answer in {}s", within.as_secs())),
                Some(Some(255)) => failure(true, said.unwrap_or("ssh failed")),
                Some(_) => failure(
                    false,
                    format!("no shell there: {}", said.unwrap_or("ssh ran no command")),
                ),
            },
            // Killed here, or cut off, with the request perhaps already running there: silence
            // is no proof. Only ssh's own word that it never got in is.
            match status.map(|s| s.code()) {
                None | Some(None) => true,
                Some(Some(255)) => !said.is_some_and(never_in),
                Some(Some(_)) => false,
            },
        ));
    };
    let (head, body) = match answer.split_once(&format!("\n{READY}\n")) {
        Some((head, body)) => (head, Some(body)),
        None => (answer, None),
    };
    let mut head = head.lines();
    let home = PathBuf::from(head.next().unwrap_or_default());
    let version = head.next();
    // An ssh that a signal ended says no more than a lost connection.
    let Some(code) = status.map(|s| s.code().unwrap_or(255)) else {
        return Err((
            failure(
                false,
                format!("cones there gave no answer in {}s", within.as_secs()),
            ),
            true,
        ));
    };
    match body {
        _ if code == 255 => Err((
            failure(
                true,
                format!("connection lost: {}", said.unwrap_or("ssh ended")),
            ),
            true,
        )),
        None if code == 127 => Err((
            failure(
                false,
                "cones is not installed there, or not on PATH, ~/.local/bin, ~/.cargo/bin, \
                 /opt/homebrew/bin or /usr/local/bin",
            ),
            false,
        )),
        None if code == 125 => Err((
            failure(
                false,
                format!(
                    "runs {}, too old for remote hosts; it needs {OLDEST} or later",
                    version.unwrap_or("an unknown cones")
                ),
            ),
            false,
        )),
        None => Err((
            failure(
                false,
                format!("cones there does not run: {}", said.unwrap_or("no message")),
            ),
            false,
        )),
        Some(body) => Ok(Answer {
            home,
            stdout: body.to_owned(),
            stderr: output::clean(&stderr),
            code,
        }),
    }
}

/// Whether ssh's last line says it failed before anything could run on the host.
fn never_in(said: &str) -> bool {
    [
        "ssh: connect to host ",
        "ssh: Could not resolve hostname ",
        "Host key verification failed",
        "Permission denied (",
        "Connection timed out during banner exchange",
        "Too many authentication failures",
    ]
    .iter()
    .any(|m| said.contains(m))
}

/// A debug build's shorter wait, for the tests a host never answers.
fn within(limit: Duration) -> Duration {
    std::env::var("CONES_TEST_REMOTE_MS")
        .ok()
        .filter(|_| cfg!(debug_assertions))
        .and_then(|ms| ms.parse().ok())
        .map_or(limit, Duration::from_millis)
}

fn told(answer: &Answer) -> String {
    let line = answer.stderr.lines().rfind(|l| !l.trim().is_empty());
    let line = line.unwrap_or("cones failed there with no message").trim();
    line.strip_prefix("cones: ").unwrap_or(line).to_owned()
}

/// The host's own list, `cones ls --json` with `extra` arguments.
pub fn list(state: &Path, host: &Host, extra: &[OsString]) -> Result<Roster, Failure> {
    let mut args: Vec<OsString> = vec!["ls".into(), "--json".into()];
    args.extend_from_slice(extra);
    let answer = ask(state, host, &args, within(READ)).map_err(|(f, _)| f)?;
    if answer.code != 0 {
        return Err(failure(false, told(&answer)));
    }
    let rows = answer
        .stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|line| row(host, line))
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| failure(false, "answered with rows this cones cannot read"))?;
    Ok(Roster {
        home: answer.home,
        rows,
    })
}

fn row(host: &Host, line: &str) -> Option<Row> {
    let mut value: Value = serde_json::from_str(line).ok()?;
    let id = format!("{}:{}", host.name, value["id"].as_str()?);
    let status = value["status"].as_str()?.to_owned();
    let session = match value.get("session") {
        Some(session) => Some(serde_json::from_value(session.clone()).ok()?),
        None => None,
    };
    let object = value.as_object_mut()?;
    object.insert("id".into(), id.clone().into());
    object.insert("host".into(), host.name.clone().into());
    Some(Row {
        id,
        status,
        value,
        session,
    })
}

/// What a forwarded command printed there and its exit code.
pub struct Said {
    pub stdout: String,
    /// Its errors name the host.
    pub stderr: String,
    pub code: i32,
}

/// Run one of the host's own commands. `acts` is false for one that only reads.
pub fn run(
    state: &Path,
    host: &Host,
    args: &[OsString],
    limit: Duration,
    acts: bool,
) -> Result<Said> {
    let name = &host.name;
    let answer = ask(state, host, args, within(limit)).map_err(|(f, reached)| {
        let f = anyhow::Error::new(f);
        match (acts, reached) {
            (true, true) => f.context(format!(
                "{name}: it may have been done there; `cones ls` shows what {name} says"
            )),
            (true, false) => f.context(format!("{name}: nothing was done")),
            (false, _) => f.context(name.clone()),
        }
    })?;
    let stderr = answer
        .stderr
        .lines()
        .map(|l| match l.strip_prefix("cones: ") {
            Some(l) => format!("cones: {name}: {l}\n"),
            None => format!("{l}\n"),
        })
        .collect();
    Ok(Said {
        stdout: answer.stdout,
        stderr,
        code: answer.code,
    })
}

/// `cones VERB ID... REST` there. What it says about an id is about `HOST:ID` here.
pub fn act(state: &Path, host: &Host, verb: &[&str], ids: &[&str], rest: &[&str]) -> Result<Said> {
    let mut args: Vec<OsString> = verb.iter().map(Into::into).collect();
    args.push("--".into());
    for id in ids {
        args.push(native(id)?.into());
    }
    args.extend(rest.iter().map(Into::into));
    let mut said = run(state, host, &args, ACT, true)?;
    for id in ids {
        said.stdout = mark(&said.stdout, &host.name, id);
        said.stderr = mark(&said.stderr, &host.name, id);
    }
    Ok(said)
}

/// `id` as `HOST:ID` wherever it stands as a word of its own.
fn mark(text: &str, host: &str, id: &str) -> String {
    let part = |c: char| c.is_ascii_alphanumeric() || "-_.:/".contains(c);
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find(id) {
        let (before, after) = (&rest[..at], &rest[at + id.len()..]);
        out.push_str(before);
        let inside = before.ends_with(part)
            || after.starts_with(|c: char| c.is_ascii_alphanumeric() || "-_/".contains(c));
        if !inside {
            out.push_str(host);
            out.push(':');
        }
        out.push_str(id);
        rest = after;
    }
    out + rest
}

/// Like [`act`] for one session, as a message or the reason it failed.
pub fn done(state: &Path, host: &Host, verb: &[&str], id: &str, rest: &[&str]) -> Result<String> {
    let said = act(state, host, verb, &[id], rest)?;
    if said.code != 0 {
        let why = said.stderr.lines().rfind(|l| !l.trim().is_empty());
        let why = why.unwrap_or("cones failed there with no message");
        bail!("{}", why.strip_prefix("cones: ").unwrap_or(why));
    }
    Ok(said.stdout.trim().to_owned())
}

/// A note to a session there, sent and labelled as `cones send` does it.
pub fn note(state: &Path, host: &Host, id: &str, text: &str) -> Result<String> {
    done(state, host, &["send"], id, &[text])
}

/// Fork a conversation there and return the fork's `HOST:ID`.
pub fn fork(state: &Path, host: &Host, id: &str) -> Result<String> {
    let said = done(state, host, &["fork"], id, &[])?;
    let fork = said.lines().last().context("the fork printed no id")?;
    Ok(format!("{}:{fork}", host.name))
}

/// Move a session there out of its own terminal, or from a phone, into one cones can open.
pub fn take_over(state: &Path, host: &Host, id: &str) -> Result<()> {
    done(state, host, &["resume", "--take-over"], id, &[]).map(drop)
}

/// Take rows off the host's list. `cones rm` there also takes a job's name and a folder's path,
/// so only what its list calls a session or a run is passed on. The host refuses a job of the
/// same name itself, which only it can see.
pub fn remove(state: &Path, host: &Host, ids: &[&str]) -> Result<Said> {
    let name = &host.name;
    let roster = list(state, host, &["--runs".into()])
        .map_err(|f| anyhow::Error::new(f).context(format!("{name}: nothing was done")))?;
    for id in ids {
        let marked = format!("{name}:{id}");
        ensure!(
            roster.rows.iter().any(|r| r.id == marked
                || r.session.as_ref().is_some_and(|s| s.session_id == **id)),
            "{name}: no session or run {id}; nothing was done. Folders and jobs are closed there"
        );
    }
    act(state, host, &["rm"], ids, &[])
}

/// `cones show` there. What it prints is the conversation, passed on as it is.
pub fn show(state: &Path, host: &Host, id: &str, flags: Vec<OsString>) -> Result<Said> {
    let mut args = vec!["show".into()];
    args.extend(flags);
    args.extend(["--".into(), native(id)?.into()]);
    run(state, host, &args, START, false)
}

/// `cones btw` there.
pub fn ask_aside(
    state: &Path,
    host: &Host,
    id: &str,
    question: &str,
    model: Option<&str>,
    timeout: Option<Duration>,
) -> Result<Said> {
    let mut args: Vec<OsString> = vec!["btw".into()];
    args.extend(model.map(|m| format!("--model={m}").into()));
    args.extend(timeout.map(|t| format!("--timeout={:.3}", t.as_secs_f64()).into()));
    args.extend(["--".into(), native(id)?.into(), question.into()]);
    run(state, host, &args, ACT, false)
}

/// `cones search` there, its hits marked with the host.
pub fn search(
    state: &Path,
    host: &Host,
    query: &str,
    flags: Vec<OsString>,
    json: bool,
    limit: Duration,
) -> Result<Said> {
    let mut args = vec!["search".into()];
    args.extend(flags);
    args.extend(json.then(|| "--json".into()));
    args.extend(["--".into(), query.into()]);
    let mut said = run(state, host, &args, limit, false)?;
    let name = &host.name;
    said.stdout = if json {
        let mut found = match serde_json::from_str::<Value>(&said.stdout) {
            Ok(found) if found.is_object() => found,
            _ if said.code != 0 => return Ok(said),
            _ => bail!("{name}: answered with results this cones cannot read"),
        };
        found["host"] = name.clone().into();
        for hit in found["entries"].as_array_mut().into_iter().flatten() {
            if let Some(id) = hit["key"]["session_id"].as_str() {
                hit["id"] = format!("{name}:{id}").into();
            }
        }
        format!("{found}\n")
    } else {
        // A hit's line starts with its id and what matched is indented beneath it.
        said.stdout
            .lines()
            .map(|l| match l.starts_with(' ') || !l.contains('\t') {
                true => format!("{l}\n"),
                false => format!("{name}:{l}\n"),
            })
            .collect()
    };
    Ok(said)
}

/// `cones wait` there, asked in short turns: a connection held open for hours would not outlive
/// this machine's sleep, and an interrupted wait would leave its other half behind. `None` is a
/// timeout. An outage under a minute, such as this machine waking, is waited out.
pub fn wait(
    state: &Path,
    host: &Host,
    ids: &[&str],
    timeout: Option<Duration>,
) -> Result<Option<Said>> {
    const TURN: Duration = Duration::from_secs(20);
    let deadline = timeout.map(|t| Instant::now() + t);
    let mut answered: Option<Instant> = None;
    loop {
        let left = deadline.map(|d| d.saturating_duration_since(Instant::now()));
        let turn = left.unwrap_or(TURN).min(TURN);
        let mut args: Vec<OsString> = vec!["wait".into()];
        args.push(format!("--timeout={:.3}", turn.as_secs_f64().max(0.01)).into());
        args.push("--".into());
        for id in ids {
            args.push(native(id)?.into());
        }
        match run(state, host, &args, turn + READ, false) {
            Err(e) => {
                let brief = answered.is_some_and(|at| at.elapsed() < REST_MAX);
                if !brief || !e.is::<Failure>() {
                    return Err(e);
                }
                let left = deadline.map(|d| d.saturating_duration_since(Instant::now()));
                std::thread::sleep(left.unwrap_or(REST).min(REST));
            }
            Ok(said) if said.code == 2 && said.stdout.trim() == "timeout" => {
                answered = Some(Instant::now())
            }
            Ok(mut said) => {
                // A session that leaves between two turns is unknown to the second.
                let gone = |id: &&&str| said.stderr.contains(&format!("no live session {id}"));
                if said.code == 1
                    && answered.is_some()
                    && let Some(id) = ids.iter().find(gone)
                {
                    said.stdout = format!("{id}\tgone\n");
                    said.stderr.clear();
                    said.code = 0;
                }
                for id in ids {
                    said.stdout = mark(&said.stdout, &host.name, id);
                }
                return Ok(Some(said));
            }
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Ok(None);
        }
    }
}

/// The session in this terminal: the host's own attach command on a terminal there, over a
/// connection of its own, so a stuck read cannot freeze it and it takes no place from the reads.
/// Leaving it, or losing the link, ends the client and not the session.
///
/// The terminal takes stdin, so this script is on the command line, where the login shell reads
/// it first: single quotes with neither a quote nor a backslash inside mean the same to sh, zsh
/// and fish.
pub fn attach(host: &Host, id: &str) -> Result<Command> {
    let script = format!(
        "PATH=\"{PATHS}\"; COLORTERM=truecolor; export PATH COLORTERM; \
         command -v cones >/dev/null 2>&1 || {{ echo \"cones is not installed there\"; exit 127; }}; \
         case $(cones --version </dev/null) in {OLDER}) \
         echo \"cones there is too old; it needs {OLDEST} or later\"; exit 125;; \
         \"cones \"[0-9]*) ;; *) echo \"cones there does not run\"; exit 126;; esac; \
         exec cones __attach {}",
        native(id)?
    );
    debug_assert!(!script.contains(['\'', '\\', '\n']));
    let mut c = Command::new("ssh");
    // No escape character: a pasted line may start with `~.`, which would end the client.
    c.args(["-t", "-e", "none"]);
    options(&mut c, &alone());
    c.args(["--", &host.ssh, &format!("/bin/sh -c '{script}'")]);
    Ok(c)
}

/// What `cones launch --host` carries over. Unset fields follow the remote's own settings.
#[derive(Debug, Clone, Default)]
pub struct Launch {
    /// Resolved there: `~` is the remote's home, and so is a relative path's base.
    pub dir: PathBuf,
    pub prompt: Option<String>,
    pub harness: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub provider: Option<String>,
    pub name: Option<String>,
    pub no_prompt_record: bool,
}

/// Start a session there. Returns its `HOST:ID` and what the remote's launch reported.
pub fn launch(state: &Path, host: &Host, launch: &Launch) -> Result<(String, String)> {
    // `--flag=value`, so a value that starts with a dash stays one.
    let flag = |name: &str, value: &OsStr| {
        let mut arg = OsString::from(format!("--{name}="));
        arg.push(value);
        arg
    };
    let mut args = vec!["launch".into(), flag("dir", launch.dir.as_os_str())];
    for (name, value) in [
        ("harness", &launch.harness),
        ("model", &launch.model),
        ("effort", &launch.effort),
        ("provider", &launch.provider),
        ("name", &launch.name),
    ] {
        args.extend(value.as_ref().map(|v| flag(name, OsStr::new(v))));
    }
    if launch.no_prompt_record {
        args.push("--no-prompt-record".into());
    }
    if let Some(prompt) = &launch.prompt {
        args.extend(["--".into(), prompt.into()]);
    }
    let name = &host.name;
    let answer = ask(state, host, &args, within(START)).map_err(|(f, reached)| {
        let f = anyhow::Error::new(f);
        match reached {
            // The request got there and its answer did not come back.
            true => f.context(format!(
                "{name}: the session may have started; `cones ls` shows it once {name} answers"
            )),
            false => f.context(format!("{name}: nothing was started")),
        }
    })?;
    let id = answer
        .stdout
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty());
    match (id, answer.code) {
        (Some(id), 0) => Ok((format!("{name}:{id}"), answer.stderr)),
        // A launch prints its id before the steps that can still fail, such as naming it.
        (Some(id), _) => bail!("{name}: started {name}:{id}, but {}", told(&answer)),
        (None, _) => bail!("{name}: {}", told(&answer)),
    }
}

/// A host as the dashboard watches it: one read at a time on a thread of its own, the last
/// answer kept with its time, and longer rests while reads fail.
pub struct Watch {
    pub host: Host,
    pub roster: Roster,
    pub answered: Option<DateTime<Utc>>,
    pub failure: Option<Failure>,
    /// Starts sent from this dashboard and not answered yet.
    pub starting: usize,
    reading: Option<mpsc::Receiver<Result<Roster, Failure>>>,
    next: Instant,
    ticked: DateTime<Utc>,
    /// Something changed there while a read was out, so its answer may be older.
    again: bool,
    failed: u32,
}

impl Watch {
    pub fn new(host: Host) -> Self {
        Self {
            host,
            roster: Roster::default(),
            answered: None,
            failure: None,
            starting: 0,
            reading: None,
            next: Instant::now(),
            ticked: Utc::now(),
            again: false,
            failed: 0,
        }
    }

    /// Take a finished read and start the next one when it is due; true when rows changed.
    /// Never waits.
    pub fn tick(&mut self, state: &Path) -> bool {
        let mut changed = false;
        // The rest is not counted while this machine sleeps, so waking asks at once.
        let now = Utc::now();
        if now - std::mem::replace(&mut self.ticked, now) > FRESH {
            self.hurry();
        }
        if let Some(rx) = &self.reading {
            let result = match rx.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Empty) => return false,
                Err(mpsc::TryRecvError::Disconnected) => {
                    Err(failure(false, "the read stopped unexpectedly"))
                }
            };
            self.reading = None;
            changed = true;
            match result {
                // Older than something done there since: read again before believing it.
                Ok(_) if self.again => {}
                Ok(roster) => {
                    self.roster = roster;
                    self.answered = Some(Utc::now());
                    self.failure = None;
                    self.failed = 0;
                    self.next = Instant::now() + REST;
                }
                Err(f) => {
                    let rest = rest(&f.why, self.failed);
                    self.failure = Some(f);
                    self.next = Instant::now() + rest;
                    self.failed += 1;
                }
            }
            if std::mem::take(&mut self.again) {
                self.next = Instant::now();
            }
        }
        if Instant::now() >= self.next {
            let (tx, rx) = mpsc::channel();
            let (state, host) = (state.to_owned(), self.host.clone());
            std::thread::spawn(move || {
                let _ = tx.send(list(&state, &host, &[]));
            });
            self.reading = Some(rx);
        }
        changed
    }

    /// Read again now rather than after the rest.
    pub fn hurry(&mut self) {
        self.next = Instant::now();
        self.again = self.reading.is_some();
    }

    /// The rows are what the host said a while ago, not what it says now.
    pub fn stale(&self) -> bool {
        self.failure.is_some() || self.answered.is_none_or(|at| Utc::now() - at > FRESH)
    }

    /// What the host's heading says after its name. A failure's reason gets a line of its own.
    pub fn report(&self) -> String {
        let mut parts = Vec::new();
        match &self.failure {
            Some(f) if f.unreachable => parts.push("unreachable".to_owned()),
            Some(_) => parts.push("cannot list it".to_owned()),
            None if self.answered.is_none() => parts.push("connecting".to_owned()),
            None => {}
        }
        if let Some(at) = self.answered {
            if self.stale() {
                parts.push(format!("last answer {} ago", crate::fleet::age(at)));
            }
            parts.push(match self.sessions().count() {
                0 => "no sessions".into(),
                1 => "1 session".into(),
                n => format!("{n} sessions"),
            });
        }
        if self.starting > 0 {
            parts.push(format!("starting {}", self.starting));
        }
        parts.join(" · ")
    }

    /// The host took this row off its list; the next read confirms it.
    pub fn forget(&mut self, id: &str) {
        self.roster.rows.retain(|r| r.id != id);
        self.hurry();
    }

    pub fn sessions(&self) -> impl Iterator<Item = (&Row, &Session)> {
        self.roster
            .rows
            .iter()
            .filter_map(|r| Some((r, r.session.as_ref()?)))
    }
}

/// Check one entry of `hosts`.
pub fn check(host: &Host) -> Result<()> {
    let name = &host.name;
    ensure!(
        (1..=40).contains(&name.len())
            && name.starts_with(|c: char| c.is_ascii_alphanumeric())
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)),
        "hosts: name {name:?}: 1-40 ASCII letters, digits, `-`, `_` or `.`, starting with a letter or digit"
    );
    ensure!(
        !host.ssh.is_empty()
            && !host.ssh.starts_with('-')
            && !host
                .ssh
                .contains(|c: char| c.is_whitespace() || c.is_control()),
        "hosts: {name}: ssh {:?}: an ssh destination, such as an alias from ~/.ssh/config; it \
         cannot be empty, hold spaces or start with `-`",
        host.ssh
    );
    Ok(())
}

/// One folder request, including the distinction a sender needs on a lost connection.
/// A release which can list sessions can still predate the folder protocol.
pub(crate) fn folder(
    state: &Path,
    host: &Host,
    request: &str,
    limit: Duration,
) -> Result<Option<String>, (Failure, bool)> {
    let args = ["folder".into(), "__exchange".into(), request.into()];
    let upgrade = "update cones there (brew update && brew upgrade cones)";
    let answer = ask(state, host, &args, within(limit)).map_err(|(mut f, reached)| {
        f.why = output::clean(&f.why);
        if !reached && !f.unreachable {
            f.why.push_str(&format!("; {upgrade}"));
        }
        (f, reached)
    })?;
    match answer.code {
        0 => Ok(Some(answer.stdout)),
        2 => Err((
            failure(
                false,
                format!("cones there is too old for remote folders; {upgrade}"),
            ),
            false,
        )),
        3 => Ok(None),
        _ => Err((failure(false, told(&answer)), true)),
    }
}

pub(crate) fn refused(why: &str) -> bool {
    ["Permission denied (", "Too many authentication failures"]
        .iter()
        .any(|r| why.contains(r))
}

pub(crate) fn rest(why: &str, failed: u32) -> Duration {
    if refused(why) {
        REFUSED
    } else {
        (REST * 2u32.pow(failed.min(4))).min(REST_MAX)
    }
}
