//! Grok Build: live rows from its processes and the session folder each one holds open;
//! history, `cones show` and the columns from that folder. Grok keeps one folder per session,
//! `sessions/<url-encoded cwd>/<id>/`, holding `summary.json` (id, folder, start, title, model,
//! effort), `updates.jsonl` (the conversation), `events.jsonl` (turns and phases, open for
//! writing while a client holds the session), `usage.json` (tokens and dollar ticks) and
//! `signals.json` (the context window). Grok 2.0 keeps its sessions in `agent-host/sessions/`
//! instead, read by [`host`]. Nothing here writes to either folder.
use crate::{
    config::HarnessKind,
    cost::Info,
    fleet::{Activity, Session},
};
use anyhow::Result;
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

/// How much of the end of `events.jsonl` and `updates.jsonl` a refresh reads. The last turn
/// event and the last reply sit at the end; a streaming phase line is under a hundred bytes.
const TAIL: u64 = 256 * 1024;
/// The file a session's conversation is read from; history lists a folder by this file.
pub const TRANSCRIPT: &str = "updates.jsonl";
/// Grok counts dollars in ticks: 10^10 to the dollar.
const TICKS_PER_USD: f64 = 1e10;

fn spec() -> &'static crate::harness::spec::HarnessSpec {
    crate::harness::spec(HarnessKind::Grok)
}

fn json(path: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn time(v: &Value) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(v.as_str()?)
        .ok()
        .map(Into::into)
}

/// The whole lines in the last `TAIL` bytes of a file, or in all of a shorter one.
fn tail(path: &Path) -> Vec<Value> {
    let Ok(mut file) = File::open(path) else {
        return Vec::new();
    };
    let len = file.metadata().map_or(0, |m| m.len());
    let from = len.saturating_sub(TAIL);
    let mut bytes = Vec::new();
    if file.seek(SeekFrom::Start(from)).is_err() || file.read_to_end(&mut bytes).is_err() {
        return Vec::new();
    }
    let mut lines = bytes.split(|b| *b == b'\n');
    if from > 0 {
        lines.next();
    }
    lines
        .filter_map(|l| serde_json::from_slice(l).ok())
        .collect()
}

/// A session folder's own record: its id, folder and start. `None` for anything that is not
/// a top-level session folder, including a child Grok keeps hidden, such as a subagent's.
fn summary(dir: &Path) -> Option<(String, PathBuf, Option<DateTime<Utc>>, Value)> {
    let v = json(&dir.join("summary.json"))?;
    let id = v["info"]["id"].as_str()?;
    uuid::Uuid::parse_str(id).ok()?;
    if dir.file_name()? != id || v["hidden"] == true || v["session_kind"] == "subagent" {
        return None;
    }
    let cwd = PathBuf::from(v["info"]["cwd"].as_str().filter(|c| !c.is_empty())?);
    Some((id.to_owned(), cwd, time(&v["created_at"]), v))
}

/// History's identity for a transcript: the folder's `updates.jsonl` and its summary.
pub(crate) fn meta(path: &Path) -> Option<(String, PathBuf, Option<DateTime<Utc>>)> {
    if path.file_name()? != TRANSCRIPT {
        return None;
    }
    let (id, cwd, started, _) = summary(path.parent()?)?;
    Some((id, cwd, started))
}

/// The title Grok generated for the session, or the one `/rename` gave it.
pub(crate) fn title(dir: &Path) -> Option<String> {
    let (.., summary) = summary(dir)?;
    crate::fleet::headline(summary["generated_title"].as_str()?)
}

/// What a session folder reports: the columns a row and a history entry show.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Report {
    pub id: String,
    pub cwd: PathBuf,
    pub started: Option<DateTime<Utc>>,
    pub title: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub forked_from: Option<String>,
    pub state: Option<&'static str>,
    pub last_activity: Option<DateTime<Utc>>,
    pub last: Option<String>,
    pub tokens_in: Option<u64>,
    pub tokens_out: Option<u64>,
    pub context_tokens: Option<u64>,
    pub context_window: Option<u64>,
    pub cost_usd: Option<f64>,
    pub cost_info: Option<Info>,
    pub plan: Option<String>,
    pub activity: Vec<Activity>,
}

/// Read a session folder. A file Grok has not written yet, or one it is halfway through,
/// leaves its columns absent rather than failing the row.
pub(crate) fn report(dir: &Path) -> Option<Report> {
    let (id, cwd, started, summary) = summary(dir)?;
    let text = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(str::to_owned);
    let mut r = Report {
        id,
        cwd,
        started,
        title: text(&summary["generated_title"]).and_then(|t| crate::fleet::headline(&t)),
        model: text(&summary["current_model_id"]),
        effort: text(&summary["reasoning_effort"]),
        forked_from: text(&summary["parent_session_id"]),
        last_activity: time(&summary["last_active_at"]),
        plan: dir.ancestors().nth(3).and_then(plan),
        ..Report::default()
    };
    let rules = &spec().state;
    for event in tail(&dir.join("events.jsonl")) {
        if let Some(state) = rules.read(&event) {
            r.state = Some(state);
        }
        if let Some(at) = time(&event["ts"]) {
            r.last_activity = r.last_activity.max(Some(at));
            let mut activity = Activity::at(at);
            activity.tools = u64::from(event["type"] == "tool_completed");
            activity.messages = u64::from(event["type"] == "turn_ended");
            r.activity.push(activity);
        }
    }
    let messages = &spec().transcript.messages;
    let updates = tail(&dir.join(TRANSCRIPT));
    r.last = updates
        .iter()
        .rev()
        .find_map(|v| messages.assistant.headline(v));
    if r.title.is_none() {
        r.title = first_prompt(&dir.join(TRANSCRIPT));
    }
    if let Some(usage) = json(&dir.join("usage.json")) {
        let session = &usage["session"];
        r.tokens_in = session["inputTokens"].as_u64();
        r.tokens_out = session["outputTokens"].as_u64();
        let native = session["costUsdTicks"]
            .as_u64()
            .map(|ticks| ticks as f64 / TICKS_PER_USD);
        (r.cost_usd, r.cost_info) = crate::cost::prefer_native(native, (None, None));
    }
    if let Some(signals) = json(&dir.join("signals.json")) {
        r.context_tokens = signals["contextTokensUsed"].as_u64();
        r.context_window = signals["contextWindowTokens"].as_u64().filter(|w| *w > 0);
    }
    Some(r)
}

/// Grok 2.0: `active_sessions.json` names the session each client holds, and
/// `agent-host/sessions/<id>/` keeps it. `meta.json` has the title, `usage.json` the tokens of
/// the session and of each ended turn, one-line `grok-session-*` files the model and effort,
/// and `session.sqlite` the conversation, as protobuf and JSON blobs keyed by hash.
mod host {
    use super::*;

    /// The messages from the end of a conversation searched for the last reply.
    const RECENT: usize = 40;
    /// `usage.json` lists a turn a moment before the conversation says it completed.
    const SETTLE: i64 = 2;

    /// The session folder the live client `pid` works in. `/new` keeps the earlier session open
    /// beside the new one, so of several the last active is the row's. The registry can outlive
    /// a client that was killed; when its process started tells a recycled pid apart.
    pub(super) fn held(home: &Path, pid: u32, started: DateTime<Utc>) -> Option<PathBuf> {
        json(&home.join("active_sessions.json"))?
            .as_array()?
            .iter()
            .filter(|s| {
                s["pid"].as_u64() == Some(pid.into())
                    && s["pid_start"]
                        .as_i64()
                        .is_none_or(|micros| (micros / 1_000_000 - started.timestamp()).abs() <= 2)
            })
            .filter_map(|s| {
                let id = uuid::Uuid::parse_str(s["session_id"].as_str()?).ok()?;
                let dir = home.join("agent-host/sessions").join(id.to_string());
                dir.is_dir()
                    .then(|| (last_active(&dir).or_else(|| time(&s["opened_at"])), dir))
            })
            .max_by_key(|(at, _)| *at)
            .map(|(_, dir)| dir)
    }

    fn last_active(dir: &Path) -> Option<DateTime<Utc>> {
        let text = std::fs::read_to_string(dir.join("grok-last-active-at")).ok()?;
        time(&Value::from(text.trim()))
    }

    pub(super) fn report(dir: &Path, catalog: Option<&crate::cost::Catalog>) -> Option<Report> {
        let text = |name: &str| {
            let text = std::fs::read_to_string(dir.join(name)).ok()?;
            Some(text.trim().to_owned()).filter(|t| !t.is_empty())
        };
        let meta = json(&dir.join("meta.json")).unwrap_or_default();
        let millis = |v: &Value| DateTime::from_timestamp_millis(v.as_i64()?);
        let mut r = Report {
            id: dir.file_name()?.to_str()?.to_owned(),
            started: millis(&meta["createdAtMs"]),
            title: meta["title"].as_str().and_then(crate::fleet::headline),
            model: text("grok-session-model"),
            // The model, then the effort chosen for it.
            effort: text("grok-session-effort").and_then(|t| Some(t.lines().nth(1)?.to_owned())),
            last_activity: last_active(dir).max(millis(&meta["updatedAtMs"])),
            ..Report::default()
        };
        let usage = json(&dir.join("usage.json")).unwrap_or_default();
        r.tokens_in = usage["session"]["inputTokens"].as_u64();
        r.tokens_out = usage["session"]["outputTokens"].as_u64();
        (r.cost_usd, r.cost_info) = cost(&usage, catalog);
        let turns = usage["turns"].as_array().map_or(&[][..], Vec::as_slice);
        r.activity = turns
            .iter()
            .filter_map(|turn| {
                let mut activity = Activity::at(time(&turn["endedAt"])?);
                activity.messages = 1;
                activity.tokens_out = turn["outputTokens"].as_u64().unwrap_or(0);
                Some(activity)
            })
            .collect();
        let conversation = conversation(&dir.join("session.sqlite")).unwrap_or_default();
        r.context_tokens = conversation.context_tokens;
        r.context_window = conversation.context_window;
        r.last = conversation
            .last
            .or_else(|| text("grok-last-turn-summary"))
            .and_then(|t| crate::fleet::headline(&t));
        r.state = conversation.turn.map(|(id, completed)| {
            // An interrupted turn is never marked completed; its usage is still recorded.
            let ended = turns
                .iter()
                .rev()
                .find(|turn| turn["turnId"] == id.as_str())
                .and_then(|turn| time(&turn["endedAt"]));
            match ended {
                _ if completed => "idle",
                Some(at) if (Utc::now() - at).num_seconds() >= SETTLE => "stopped",
                _ => "active",
            }
        });
        Some(r)
    }

    /// Grok 2.0 reports tokens but no dollars. A turn's counters sum its model calls, and the
    /// price tier depends on each call's context, so every call is priced as an equal share.
    fn cost(usage: &Value, catalog: Option<&crate::cost::Catalog>) -> (Option<f64>, Option<Info>) {
        let session = &usage["session"];
        let turns = usage["turns"].as_array().map_or(&[][..], Vec::as_slice);
        let listed: u64 = turns.iter().filter_map(|t| t["inputTokens"].as_u64()).sum();
        // The turns are finer, but only when they account for the whole session.
        let records = if session["inputTokens"].as_u64() == Some(listed) {
            turns
        } else {
            std::slice::from_ref(session)
        };
        let mut reader = spec().transcript.handler.accounting();
        for record in records {
            for (model, usage) in record["modelUsage"].as_object().into_iter().flatten() {
                let calls = usage["modelCalls"].as_u64().unwrap_or(1).clamp(1, 10_000);
                for call in 0..calls {
                    let share = |field: &str| {
                        usage[field]
                            .as_u64()
                            .map(|n| n / calls + u64::from(call < n % calls))
                    };
                    reader.observe(
                        &serde_json::json!({
                            "model": model,
                            "input": share("inputTokens"),
                            "output": share("outputTokens"),
                            "cache_read": share("cachedReadTokens"),
                            "cache_write": share("cacheCreationTokens"),
                        }),
                        catalog,
                    );
                }
            }
        }
        reader.report(None)
    }

    #[derive(Default)]
    struct Conversation {
        context_tokens: Option<u64>,
        context_window: Option<u64>,
        /// The latest turn's id, and whether it completed.
        turn: Option<(String, bool)>,
        last: Option<String>,
    }

    /// The conversation's root record: message references (field 1), the context's used and
    /// total tokens (5), and the latest turn's id and status (52), 1 running and 2 completed.
    fn conversation(db: &Path) -> Option<Conversation> {
        let wal = db.with_file_name("session.sqlite-wal").exists();
        let path = crate::sqlite::readable(db, wal).ok()?;
        let rows = crate::sqlite::query(
            &path,
            "SELECT hex(value) AS root FROM cursorDiskKV WHERE key = 'agentKv:blob:' || (
                SELECT json_extract(CAST(value AS TEXT), '$.latestRootBlobIdHex')
                FROM ItemTable WHERE key = 'agentHost:sessionManifest')",
        )
        .ok()?;
        let root = unhex(rows.first()?["root"].as_str()?)?;
        let root = fields(&root)?;
        let message = |n: u64| root.iter().rev().find(|(f, _)| *f == n).map(|(_, v)| v);
        let nested = |n: u64| match message(n)? {
            Field::Bytes(b) => fields(b),
            Field::Number(_) => None,
        };
        let number = |fields: &[(u64, Field<'_>)], n: u64| {
            fields.iter().find_map(|(f, v)| match v {
                Field::Number(v) if *f == n => Some(*v),
                _ => None,
            })
        };
        let mut c = Conversation::default();
        if let Some(context) = nested(5) {
            c.context_tokens = number(&context, 1);
            c.context_window = number(&context, 2).filter(|w| *w > 0);
        }
        c.turn = nested(52).and_then(|turn| {
            let id = turn.iter().find_map(|(f, v)| match v {
                Field::Bytes(b) if *f == 1 => std::str::from_utf8(b).ok(),
                _ => None,
            })?;
            Some((id.to_owned(), number(&turn, 2)? == 2))
        });
        let recent: Vec<String> = root
            .iter()
            .rev()
            .filter_map(|(f, v)| match v {
                Field::Bytes(b) if *f == 1 && b.len() == 32 => {
                    Some(b.iter().map(|b| format!("{b:02x}")).collect())
                }
                _ => None,
            })
            .take(RECENT)
            .collect();
        c.last = last(&path, &recent);
        Some(c)
    }

    /// The newest text the model wrote among `recent` messages, newest first.
    fn last(path: &std::ffi::OsStr, recent: &[String]) -> Option<String> {
        let keys = recent
            .iter()
            .map(|hash| format!("'agentKv:blob:{hash}'"))
            .collect::<Vec<_>>()
            .join(",");
        let rows = crate::sqlite::query(
            path,
            &format!(
                "SELECT key, CAST(value AS TEXT) AS message FROM cursorDiskKV WHERE key IN ({keys})
                 AND json_valid(CAST(value AS TEXT))
                 AND json_extract(CAST(value AS TEXT), '$.role') = 'assistant'"
            ),
        )
        .ok()?;
        recent.iter().find_map(|hash| {
            let row = rows
                .iter()
                .find(|r| r["key"].as_str().is_some_and(|k| k.ends_with(hash)))?;
            let message: Value = serde_json::from_str(row["message"].as_str()?).ok()?;
            let parts = message["content"].as_array()?;
            parts
                .iter()
                .rev()
                .filter(|part| part["type"] == "text")
                .filter_map(|part| part["text"].as_str())
                .find(|text| !text.trim().is_empty())
                .map(str::to_owned)
        })
    }

    enum Field<'a> {
        Number(u64),
        Bytes(&'a [u8]),
    }

    /// The fields of one protobuf message, or `None` when the bytes are not one.
    fn fields(mut bytes: &[u8]) -> Option<Vec<(u64, Field<'_>)>> {
        fn varint(bytes: &mut &[u8]) -> Option<u64> {
            let mut n = 0u64;
            for shift in (0..64).step_by(7) {
                let (&b, rest) = bytes.split_first()?;
                *bytes = rest;
                n |= u64::from(b & 0x7f) << shift;
                if b < 0x80 {
                    return Some(n);
                }
            }
            None
        }
        let mut out = Vec::new();
        while !bytes.is_empty() {
            let key = varint(&mut bytes)?;
            let size = match key & 7 {
                0 => {
                    out.push((key >> 3, Field::Number(varint(&mut bytes)?)));
                    continue;
                }
                1 => 8,
                2 => usize::try_from(varint(&mut bytes)?).ok()?,
                5 => 4,
                _ => return None,
            };
            let (value, rest) = bytes.split_at_checked(size)?;
            bytes = rest;
            if key & 7 == 2 {
                out.push((key >> 3, Field::Bytes(value)));
            }
        }
        Some(out)
    }

    fn unhex(text: &str) -> Option<Vec<u8>> {
        text.as_bytes()
            .chunks(2)
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
            .collect()
    }
}

/// Prices one model call. Grok counts cached tokens within its input.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct CostAdapter;

impl crate::cost::Adapter for CostAdapter {
    fn read<'a>(&'a mut self, event: &'a Value) -> crate::cost::Reading<'a> {
        let n = |field: &str| event[field].as_u64().ok_or("missing_counters");
        crate::cost::Reading::Response(crate::cost::Response {
            id: None,
            reported_usd: None,
            empty: false,
            usage: (|| {
                let (cache_read, cache_write) = (n("cache_read")?, n("cache_write")?);
                Ok(crate::cost::Usage {
                    provider: "xai",
                    model: event["model"].as_str().ok_or("missing_provider_or_model")?,
                    // Shares round apart by at most a token.
                    input: n("input")?
                        .saturating_sub(cache_read)
                        .saturating_sub(cache_write),
                    cache_read,
                    cache_write,
                    cache_write_1h: 0,
                    output: n("output")?,
                })
            })(),
            gap: None,
        })
    }
}

/// The subscription Grok shows for its signed-in account, such as `supergrok`, from the
/// settings it caches in its home; a session folder sits at `sessions/<cwd>/<id>/` below it.
fn plan(home: &Path) -> Option<String> {
    let cache = json(&home.join("settings_cache.json"))?;
    let settings: Value = serde_json::from_str(cache["payload"].as_str()?).ok()?;
    let name = settings["settings"]["subscription_tier_display"].as_str()?;
    (!name.is_empty()).then(|| name.to_lowercase())
}

/// The first instruction, for a session Grok has not titled yet.
fn first_prompt(path: &Path) -> Option<String> {
    use std::io::BufRead;
    let user = &spec().transcript.messages.user;
    std::io::BufReader::new(File::open(path).ok()?)
        .lines()
        .take(200)
        .map_while(Result::ok)
        .filter_map(|line| serde_json::from_str::<Value>(&line).ok())
        .find_map(|v| user.headline_with_attachments(&v, true))
}

/// The top-level session folder a live client holds `events.jsonl` open in: Grok opens it
/// for writing when the client takes the session and closes it when the client lets it go,
/// including on `/new` and `/resume`. None when it holds no such file, or several.
fn held(pid: u32, root: &Path) -> Option<PathBuf> {
    let mut held = crate::process_info::open_files(pid)
        .ok()?
        .into_iter()
        .filter_map(|file| file.path)
        .filter(|path| path.file_name().is_some_and(|n| n == "events.jsonl"))
        .filter_map(|path| Some(path.parent()?.to_owned()))
        .filter(|dir| dir.starts_with(root) && summary(dir).is_some())
        .collect::<Vec<_>>();
    held.dedup();
    (held.len() == 1).then(|| held.remove(0))
}

pub fn sessions(home: &Path) -> Result<Vec<Session>> {
    if !home.is_dir() {
        return Ok(Vec::new());
    }
    let table = crate::fleet::pass_table("/bin/ps")?;
    let processes = spec().discovery.processes(&table);
    if processes.is_empty() {
        return Ok(Vec::new());
    }
    let own = crate::fleet::own_home_processes(
        "/bin/ps",
        HarnessKind::Grok,
        home,
        &processes.iter().map(|p| p.pid).collect::<Vec<_>>(),
    );
    // Open-file paths are real paths, so the root is compared as one.
    let root = spec().transcript.live_path(home);
    let root = root.canonicalize().unwrap_or(root);
    let catalog = crate::cost::snapshot();
    Ok(processes
        .into_iter()
        .filter(|p| own.contains(&p.pid))
        .filter_map(|p| {
            let cwd = crate::process_info::cwd(p.pid)?;
            // cones cannot read a 2.0 conversation yet, so that row has columns but no transcript.
            let hosted = host::held(home, p.pid, p.started);
            let dir = hosted.is_none().then(|| held(p.pid, &root)).flatten();
            let r = match &hosted {
                Some(dir) => host::report(dir, catalog.as_deref()),
                None => dir.as_deref().and_then(report),
            }
            .unwrap_or_default();
            let native = !r.id.is_empty();
            Some(Session {
                session_id: format!("grok-{}", p.pid),
                t3_identity: None,
                native_id: native.then(|| r.id.clone()),
                harness: "grok".into(),
                kind: None,
                cwd,
                moved_to: None,
                state: r.state.unwrap_or("-").into(),
                started: Some(p.started),
                last_activity: r.last_activity,
                model: r.model,
                next_model: None,
                pid: Some(p.pid),
                transcript_path: dir.map(|d| d.join(TRANSCRIPT)),
                tokens_in: r.tokens_in,
                tokens_out: r.tokens_out,
                context_tokens: r.context_tokens,
                context_window: r.context_window,
                cost_usd: r.cost_usd,
                cost_info: r.cost_info,
                effort: r.effort,
                bypass: None,
                usage: None,
                tasks: None,
                plan: r.plan,
                title: r.title,
                last: r.last,
                coordinator: false,
                remote_control: false,
                forked_from: r.forked_from,
                forked_from_harness: None,
                launched_by: None,
                activity: r.activity,
            })
        })
        .collect())
}
