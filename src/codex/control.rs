//! End, name, compact or fork one thread over the already-running local Codex app-server, or
//! trust a folder.
//!
//! Codex has no stop, rename or compact subcommand. Its app-server protocol interrupts a turn
//! by id, closes the terminals a thread left running, names a thread the way its own `/rename`
//! does, loaded or not, and compacts one the way its own `/compact` does; all of these keep the
//! conversation. It forks a thread the way `codex fork` does and answers with the new thread's
//! id, taking the permission settings a remote `codex fork` refuses. It also saves a folder's
//! trust the way the client's own "Trust and continue" does. Nothing here starts a daemon or
//! answers a request the daemon sends, and only compaction or an explicit wake loads a thread the daemon is not
//! holding, as a client joining it would.
use super::runtime::{connect, remaining, send};
use crate::folder::{
    Delivery::{self, NotSent, Unclear},
    Sender,
};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    io,
    os::unix::net::UnixStream,
    path::Path,
    time::{Duration, Instant},
};
use tungstenite::{Message, WebSocket};

/// The whole exchange, including the wait for the daemon to report what it ended.
const DEADLINE: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(100);

/// What a stop found running and ended. Both false is a thread that was already quiet.
/// `queued` is a note waiting behind the interrupted turn that the stop then started.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Stopped {
    pub turn: bool,
    pub terminals: bool,
    pub queued: bool,
}

struct Client {
    socket: WebSocket<UnixStream>,
    deadline: Instant,
    next: u64,
}

impl Client {
    fn call(&mut self, method: &str, params: Value) -> io::Result<Value> {
        remaining(&self.socket, self.deadline)?;
        let id = self.next;
        self.next += 1;
        send(
            &mut self.socket,
            &json!({"id": id, "method": method, "params": params}),
        )?;
        loop {
            remaining(&self.socket, self.deadline)?;
            let Message::Text(text) = self.socket.read().map_err(io::Error::other)? else {
                continue;
            };
            let reply: Value = serde_json::from_str(&text).map_err(io::Error::other)?;
            // Notifications and the daemon's own requests are not replies, whatever their id.
            if reply.get("method").is_some() || reply["id"].as_u64() != Some(id) {
                continue;
            }
            if let Some(error) = reply.get("error") {
                return Err(io::Error::other(format!(
                    "{method}: {}",
                    error["message"].as_str().unwrap_or("refused")
                )));
            }
            return Ok(reply["result"].clone());
        }
    }

    /// Finding the thread takes one match. Ruling it out takes a complete list.
    fn loaded(&mut self, thread: &str) -> io::Result<bool> {
        let mut params = json!({});
        let mut seen = HashSet::new();
        loop {
            let page = self.call("thread/loaded/list", params)?;
            let ids = page["data"]
                .as_array()
                .filter(|ids| ids.iter().all(Value::is_string))
                .ok_or_else(|| io::Error::other("missing or invalid Codex thread list"))?;
            if ids.iter().any(|id| id == thread) {
                return Ok(true);
            }
            match &page["nextCursor"] {
                Value::Null => return Ok(false),
                Value::String(cursor) if !cursor.is_empty() && seen.insert(cursor.clone()) => {
                    params = json!({"cursor":cursor});
                }
                _ => return Err(io::Error::other("invalid Codex thread list cursor")),
            }
        }
    }

    /// The turn `thread` is running now, if any. Turns list newest first.
    fn running(&mut self, thread: &str) -> io::Result<Option<String>> {
        let turns = self.call("thread/turns/list", json!({"threadId": thread, "limit": 1}))?;
        let turn = &turns["data"][0];
        Ok((turn["status"] == "inProgress")
            .then(|| turn["id"].as_str().map(str::to_owned))
            .flatten())
    }

    fn terminals(&mut self, thread: &str) -> io::Result<bool> {
        let list = self.call(
            "thread/backgroundTerminals/list",
            json!({"threadId": thread}),
        )?;
        Ok(list["data"].as_array().is_some_and(|open| !open.is_empty()))
    }
}

fn client(home: &Path, name: &str) -> io::Result<Client> {
    client_until(home, name, None)
}

fn client_until(home: &Path, name: &str, until: Option<Instant>) -> io::Result<Client> {
    let now = Instant::now();
    let deadline = until.map_or(now + DEADLINE, |d| d.min(now + DEADLINE));
    let budget = deadline
        .checked_duration_since(now)
        .filter(|d| !d.is_zero())
        .ok_or(io::ErrorKind::TimedOut)?;
    let mut client = Client {
        socket: connect(home, budget)?,
        deadline,
        next: 0,
    };
    // Background terminals are behind the protocol's experimental capability.
    client.call(
        "initialize",
        json!({
            "clientInfo": {"name": name, "version": env!("CARGO_PKG_VERSION")},
            "capabilities": {"experimentalApi": true},
        }),
    )?;
    send(&mut client.socket, &json!({"method": "initialized"}))?;
    Ok(client)
}

/// Name `thread` through `thread/name/set`, which writes Codex's own name records and tells
/// every client showing the thread.
pub fn rename(home: &Path, thread: &str, name: &str) -> io::Result<()> {
    client(home, "cones_rename")?
        .call("thread/name/set", json!({"threadId": thread, "name": name}))
        .map(drop)
}

/// Compact `thread` through `thread/compact/start`, which Codex's own `/compact` calls, and
/// return once the daemon lists the compaction's turn as ended, within `within`. A thread the
/// daemon has not loaded is loaded first with `thread/resume`, as a client opening it does.
pub fn compact(home: &Path, thread: &str, within: Duration) -> io::Result<()> {
    let mut client = client(home, "cones_compact")?;
    let loaded = client.call("thread/loaded/list", json!({}))?;
    if !loaded["data"]
        .as_array()
        .is_some_and(|ids| ids.iter().any(|id| id == thread))
    {
        client.call("thread/resume", json!({"threadId": thread}))?;
    }
    let newest = |client: &mut Client| -> io::Result<Value> {
        let turns = client.call("thread/turns/list", json!({"threadId": thread, "limit": 1}))?;
        Ok(turns["data"][0].clone())
    };
    let before = newest(&mut client)?["id"].clone();
    client.call("thread/compact/start", json!({"threadId": thread}))?;
    client.deadline = Instant::now() + within;
    loop {
        let turn = newest(&mut client)?;
        if turn["id"] != before && turn["status"] != "inProgress" {
            return match turn["status"].as_str() {
                Some("completed") => Ok(()),
                status => Err(io::Error::other(format!(
                    "the compaction ended {}: {}",
                    status.unwrap_or("without a status"),
                    turn["error"]["message"]
                        .as_str()
                        .unwrap_or("Codex gave no reason")
                ))),
            };
        }
        std::thread::sleep(POLL);
    }
}

/// Fork `thread` into a new thread in `cwd` through `thread/fork`, which `codex fork` calls, and
/// return the new thread's id. The daemon holds the fork from here, before any turn. `bypass`
/// asks for the fork without approvals or sandbox, which a remote client refuses to pass:
/// "Permission overrides are not supported when forking a remote task".
pub fn fork(home: &Path, thread: &str, cwd: &Path, bypass: bool) -> io::Result<String> {
    let mut params = json!({"threadId": thread, "cwd": cwd, "excludeTurns": true});
    if bypass {
        params["approvalPolicy"] = json!("never");
        params["sandbox"] = json!("danger-full-access");
    }
    let forked = client(home, "cones_fork")?.call("thread/fork", params)?;
    forked["thread"]["id"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| io::Error::other("thread/fork answered with no thread id"))
}

/// Save `dir` as trusted in the daemon's own config, as the client's trust question does when
/// answered, so a client cones starts there does not stop on that question. A folder the
/// config already names, trusted or not, keeps its setting.
pub fn trust(home: &Path, dir: &Path) -> io::Result<()> {
    let mut client = client(home, "cones_trust")?;
    let dir = dir.to_string_lossy();
    let config = client.call("config/read", json!({}))?;
    if !config["config"]["projects"][dir.as_ref()].is_null() {
        return Ok(());
    }
    client
        .call(
            "config/batchWrite",
            json!({"edits": [{
                "keyPath": "projects",
                "mergeStrategy": "upsert",
                "value": {dir.as_ref(): {"trust_level": "trusted"}},
            }]}),
        )
        .map(drop)
}

/// Interrupt the turn `thread` is running and close the terminals it left open, returning
/// once the daemon reports both gone. A thread the daemon has not loaded runs nothing.
pub fn stop(home: &Path, thread: &str) -> io::Result<Stopped> {
    let mut client = client(home, "cones_stop")?;
    let loaded = client.call("thread/loaded/list", json!({}))?;
    if !loaded["data"]
        .as_array()
        .is_some_and(|ids| ids.iter().any(|id| id == thread))
    {
        return Ok(Stopped::default());
    }
    let mut stopped = Stopped::default();
    if let Some(turn) = client.running(thread)? {
        client.call(
            "turn/interrupt",
            json!({"threadId": thread, "turnId": turn}),
        )?;
        // The reply acknowledges the request. The turn has ended when the daemon lists it so;
        // the deadline `call` enforces bounds the wait.
        while client.running(thread)?.as_deref() == Some(&turn) {
            std::thread::sleep(POLL);
        }
        stopped.turn = true;
    }
    // An interrupted command keeps running as a background terminal, as does one a finished
    // turn left behind.
    if client.terminals(thread)? {
        client.call(
            "thread/backgroundTerminals/clean",
            json!({"threadId": thread}),
        )?;
        while client.terminals(thread)? {
            std::thread::sleep(POLL);
        }
        stopped.terminals = true;
    }
    // The daemon starts a queued note when a turn completes but not when one is interrupted, so
    // a note sent just before the stop would wait for the owner's next prompt and answer after
    // it. Starting the queue delivers the note right after the interrupt, as it was meant to
    // follow it. A daemon without the queue methods has nothing queued.
    if stopped.turn
        && client
            .call("thread/queue/list", json!({"threadId": thread, "limit": 1}))
            .is_ok_and(|queue| queue["data"].as_array().is_some_and(|q| !q.is_empty()))
    {
        client.call("thread/queue/start", json!({"threadId": thread}))?;
        stopped.queued = true;
    }
    Ok(stopped)
}

/// What became of a note offered to the turn a thread is running.
#[derive(Debug, PartialEq, Eq)]
pub enum Steer {
    /// The running turn took the note as input, the way the Codex TUI's Enter does mid-turn.
    Steered,
    /// No turn is running, or the daemon does not hold the thread: the note goes to the queue.
    Idle,
    /// A turn is running and refused the note, such as on a Codex without `turn/steer`.
    Refused(String),
}

/// Add `text` to the turn `thread` is running through `turn/steer`, which takes input into
/// that turn without interrupting it, pinned to the turn's id so a turn that ended in between
/// takes nothing. A turn that ended before the steer leaves the note to the queue.
pub fn steer(home: &Path, thread: &str, text: &str) -> io::Result<Steer> {
    let mut client = client(home, "cones_send")?;
    let loaded = client.call("thread/loaded/list", json!({}))?;
    if !loaded["data"]
        .as_array()
        .is_some_and(|ids| ids.iter().any(|id| id == thread))
    {
        return Ok(Steer::Idle);
    }
    let Some(turn) = client.running(thread)? else {
        return Ok(Steer::Idle);
    };
    let steered = client.call(
        "turn/steer",
        json!({"threadId": thread, "expectedTurnId": turn,
               "input": [{"type": "text", "text": text, "text_elements": []}]}),
    );
    match steered {
        Ok(_) => Ok(Steer::Steered),
        Err(_) if client.running(thread)?.as_deref() != Some(&turn) => Ok(Steer::Idle),
        Err(e) => Ok(Steer::Refused(e.to_string())),
    }
}

/// Make sure the note just queued on `thread` will run, and fail when nothing will run it.
/// The daemon starts a queued note when a turn completes but not after an interrupt, so a
/// thread `cones stop` interrupted would hold the note until the owner's next prompt while the
/// sender believed it delivered. An idle thread's queue is started here; a running turn takes
/// the note when it ends. A daemon without the queue methods is trusted as before.
pub fn deliver(home: &Path, thread: &str) -> io::Result<()> {
    start_queue(&mut loaded_client(home, thread)?, thread, false)
}

/// A saved launch remains on the roster after the daemon releases its thread.
/// Only an explicit note can load it again. A broadcast must never do so.
pub(crate) fn held(home: &Path, thread: &str, wake: bool) -> io::Result<bool> {
    let mut client = client(home, "cones_folder")?;
    let loaded = client.loaded(thread)?;
    if loaded || !wake {
        return Ok(loaded);
    }
    let reply = client.call("thread/resume", json!({"threadId": thread}))?;
    if reply["thread"]["id"] != thread {
        return Err(io::Error::other("Codex did not confirm the resumed thread"));
    }
    Ok(true)
}

/// A failed status probe leaves ownership unknown. Never wake the thread here.
pub(crate) fn released(home: &Path, thread: &str, until: Option<Instant>) -> bool {
    let limit = Instant::now() + Duration::from_millis(500);
    let deadline = until.map_or(limit, |d| d.min(limit));
    client_until(home, "cones_folder", Some(deadline))
        .and_then(|mut client| client.loaded(thread))
        .is_ok_and(|held| !held)
}

fn loaded_client(home: &Path, thread: &str) -> io::Result<Client> {
    let mut client = client(home, "cones_send")?;
    if !client.loaded(thread)? {
        return Err(io::Error::other(
            "its daemon does not hold the thread, so no turn will read the note; \
             `cones resume` reopens it",
        ));
    }
    Ok(client)
}

/// A folder note carries its sender separately from the exact text. Once queue/add
/// starts, a lost reply or a stalled queue must never cause a second submission.
pub(crate) fn queue(home: &Path, thread: &str, text: &str, from: &Sender) -> Result<(), Delivery> {
    let mut client = loaded_client(home, thread).map_err(|e| NotSent(e.into()))?;
    let sender = match from {
        Sender::User => "user".into(),
        Sender::Other(name) => name.clone(),
        Sender::Agent {
            number,
            harness,
            session_id,
        } => format!("{harness}/{number}/{session_id}"),
    };
    let result = client
        .call(
            "thread/queue/add",
            json!({
                "threadId": thread,
                "clientUserMessageId": format!("cones-{}", uuid::Uuid::new_v4()),
                "input": [{"type": "text", "text": text}],
                "responsesapiClientMetadata": {"cones_sender": sender},
            }),
        )
        .map_err(|e| Unclear(e.into()))?;
    if !result.is_object() {
        return Err(Unclear(anyhow::anyhow!("no result from thread/queue/add")));
    }
    start_queue(&mut client, thread, true).map_err(|e| Unclear(e.into()))
}

fn start_queue(client: &mut Client, thread: &str, strict: bool) -> io::Result<()> {
    let waiting = |client: &mut Client| {
        match client.call("thread/queue/list", json!({"threadId": thread, "limit": 1})) {
            Ok(queue) => queue["data"]
                .as_array()
                .map(|q| !q.is_empty())
                .ok_or_else(|| io::Error::other("missing Codex queue")),
            // Only plain send supports older daemons without queue RPCs.
            Err(_) if !strict => Ok(false),
            Err(e) => Err(e),
        }
    };
    if client.running(thread)?.is_some() || !waiting(client)? {
        return Ok(());
    }
    // A note the daemon started on its own between the two reads makes the start fail; the
    // second look tells that apart from a note left waiting.
    let started = client.call("thread/queue/start", json!({"threadId": thread}));
    if started.is_ok() || client.running(thread)?.is_some() || !waiting(client)? {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "the note is queued but the thread is idle and its queue would not start: {}",
        started.err().map(|e| e.to_string()).unwrap_or_default()
    )))
}

/// Which loaded thread owns this direct child of the daemon? A new shell may run
/// cones before its terminal is registered. Never trust an id exported to a shell.
pub(crate) fn owner(home: &Path, pid: u32, deadline: Option<Instant>) -> Option<String> {
    let mut client = client_until(home, "cones_caller", deadline).ok()?;
    let command = shell_command(pid);
    let cwd = crate::process_info::cwd(pid);
    for attempt in 0..4 {
        if attempt > 0 {
            std::thread::sleep(
                Duration::from_millis(40)
                    .min(client.deadline.saturating_duration_since(Instant::now())),
            );
        }
        let threads = client.call("thread/loaded/list", json!({})).ok()?;
        if !threads["nextCursor"].is_null() {
            return None;
        }
        let mut found = None;
        let mut ambiguous = false;
        for id in threads["data"].as_array()? {
            let id = id.as_str()?;
            let list = client
                .call("thread/backgroundTerminals/list", json!({"threadId": id}))
                .ok()?;
            if !list["nextCursor"].is_null() {
                return None;
            }
            for terminal in list["data"].as_array()? {
                if terminal["osPid"] == pid {
                    return Some(id.to_owned());
                }
                // Some daemons omit the pid. Require both the actual -c argument
                // and the kernel's working directory, unique across the daemon.
                if terminal["osPid"].is_null()
                    && command.is_some()
                    && terminal["command"].as_str() == command.as_deref()
                    && cwd.is_some()
                    && terminal["cwd"]
                        .as_str()
                        .and_then(|p| std::fs::canonicalize(p).ok())
                        == cwd
                {
                    ambiguous |= found.replace(id.to_owned()).is_some();
                }
            }
        }
        if ambiguous || found.is_some() {
            return found.filter(|_| !ambiguous);
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn shell_command(pid: u32) -> Option<String> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as i32];
    let mut bytes = vec![0u8; 1024 * 1024];
    let mut n = bytes.len();
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            bytes.as_mut_ptr().cast(),
            &mut n,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || n < 4 {
        return None;
    }
    // argc, executable, padding, argv, environment. Stop before the environment.
    let argc = u32::from_ne_bytes(bytes[..4].try_into().ok()?) as usize;
    let mut args = bytes[4..n]
        .split(|&b| b == 0)
        .skip(1)
        .skip_while(|s| s.is_empty())
        .take(argc);
    args.find(|s| matches!(*s, b"-c" | b"-lc"))?;
    String::from_utf8(args.next()?.to_vec()).ok()
}

#[cfg(not(target_os = "macos"))]
fn shell_command(pid: u32) -> Option<String> {
    let bytes = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let mut args = bytes.split(|&b| b == 0);
    args.find(|s| matches!(*s, b"-c" | b"-lc"))?;
    String::from_utf8(args.next()?.to_vec()).ok()
}
