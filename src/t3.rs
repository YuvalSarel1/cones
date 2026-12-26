//! T3 owns the conversation even while a native worker is visible. Never give
//! its row a process to signal or a native transcript to resume.
use crate::{
    config::Policy,
    fleet::{Session, State},
    folder::Delivery,
    harness, history, show, transcript,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags};
use std::{
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

fn base() -> Option<PathBuf> {
    std::env::var_os("T3CODE_HOME")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|p| p.join(".t3")))
}

pub(crate) fn source(id: &str) -> Option<transcript::Source> {
    Some(transcript::Source::T3 {
        database: base()?.join("userdata/statev2.sqlite"),
        session_id: id.into(),
    })
}

fn open(path: &Path) -> Result<Connection> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(Duration::from_millis(25))?;
    Ok(db)
}

#[derive(Debug, Clone)]
pub struct Identity {
    pub(crate) worker: Option<u32>,
    pub(crate) aliases: Vec<String>,
    pub(crate) server: u32,
}

struct Thread {
    row: Session,
    listed: bool,
    database: PathBuf,
}

// Read one consistent projection, including hidden conversations whose worker
// may still be registered. Older provider ids also remain owned after a handoff.
const THREADS: &str = r#"
SELECT t.thread_id,t.title,coalesce(nullif(json_extract(t.payload_json,'$.worktreePath'),''),j.workspace_root),
       t.created_at,t.updated_at,json_extract(t.payload_json,'$.modelSelection.model'),
       CASE p.driver WHEN 'claudeAgent' THEN 'claude' WHEN 'codex' THEN 'codex'
            WHEN 'acpRegistry' THEN CASE WHEN p.provider='acpRegistry_grok' THEN 'grok' END END,
       json_extract(p.payload_json,'$.nativeThreadRef.nativeId'),
       CASE WHEN r.status='waiting' OR EXISTS(SELECT 1 FROM orchestration_v2_projection_runtime_requests q
                         WHERE q.thread_id=t.thread_id AND q.status='pending') THEN 'blocked'
            WHEN r.status IN ('preparing','starting','running','queued','interrupting') THEN 'active'
            WHEN r.status='failed' OR p.status='failed' THEN 'failed'
            WHEN p.status='active' THEN 'active'
            WHEN r.status IN ('completed','interrupted','cancelled') OR p.status='idle' THEN 'idle'
            ELSE '-' END,
       t.deleted_at IS NULL AND t.archived_at IS NULL AND j.deleted_at IS NULL AND j.archived_at IS NULL,
       json_extract(t.payload_json,'$.settledAt') IS NULL AND
       (CASE WHEN json_extract(t.payload_json,'$.snoozedUntil') IS NULL
             THEN json_extract(t.payload_json,'$.snoozedAt') IS NULL
             ELSE coalesce(julianday(json_extract(t.payload_json,'$.snoozedUntil'))<=julianday('now'),0) END),
       (SELECT json_group_array(json_extract(a.payload_json,'$.nativeThreadRef.nativeId'))
        FROM orchestration_v2_projection_provider_threads a WHERE a.thread_id=t.thread_id
        AND json_type(a.payload_json,'$.nativeThreadRef.nativeId')='text')
FROM orchestration_v2_projection_threads t
JOIN projection_projects j ON j.project_id=t.project_id
JOIN orchestration_v2_projection_provider_threads p ON p.provider_thread_id=t.active_provider_thread_id
LEFT JOIN orchestration_v2_projection_runs r ON r.run_id=(
 SELECT run_id FROM orchestration_v2_projection_runs WHERE thread_id=t.thread_id ORDER BY ordinal DESC LIMIT 1)
WHERE (SELECT count(*) FROM pragma_table_info('orchestration_v2_projection_messages')
       WHERE name IN ('payload_json','thread_id','created_at'))=3
"#;

fn snapshot() -> Result<Vec<Thread>> {
    let dir = base().context("no home")?.join("userdata");
    let runtime: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join("server-runtime.json"))?)?;
    let pid = runtime["pid"]
        .as_u64()
        .and_then(|p| u32::try_from(p).ok())
        .context("missing pid")?;
    ensure!(
        runtime["version"] == 1 && pid > 0 && pid <= i32::MAX as u32 && crate::fleet::alive(pid),
        "T3 offline"
    );
    let database = dir.join("statev2.sqlite");
    let db = open(&database)?;
    let mut stmt = db.prepare(THREADS)?;
    let mut rows = stmt.query([])?;
    let mut threads = vec![];
    while let Some(r) = rows.next()? {
        let Some(harness) = r.get::<_, Option<String>>(6)? else {
            continue;
        };
        let id: String = r.get(0)?;
        if !id.starts_with(|c: char| c.is_ascii_alphanumeric())
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b":._-".contains(&b))
        {
            continue;
        }
        let state = State::from(r.get::<_, String>(8)?);
        let listed = r.get::<_, bool>(9)?
            && (matches!(state, State::Active | State::Blocked) || r.get::<_, bool>(10)?);
        let row = Session {
            session_id: id,
            title: Some(r.get(1)?),
            cwd: PathBuf::from(r.get::<_, String>(2)?),
            started: r.get::<_, String>(3)?.parse().ok(),
            last_activity: r.get::<_, String>(4)?.parse().ok(),
            model: r.get(5)?,
            harness,
            native_id: r.get(7)?,
            t3_identity: Some(Identity {
                worker: None,
                aliases: serde_json::from_str(&r.get::<_, String>(11)?)?,
                server: pid,
            }),
            kind: Some("t3".into()),
            state,
            ..Default::default()
        };
        threads.push(Thread {
            row,
            listed,
            database: database.clone(),
        });
    }
    Ok(threads)
}

pub(crate) fn merge(rows: &mut Vec<Session>, policy: &Policy) {
    let Ok(mut threads) = snapshot() else { return };
    // Keep process ancestry for a native worker we folded into the thread.
    // A shared daemon is never evidence that one particular thread is the caller.
    for thread in &mut threads {
        let row = &mut thread.row;
        if let Some(identity) = &mut row.t3_identity {
            identity.worker = rows
                .iter()
                .find(|s| {
                    s.harness == row.harness
                        && Some(s.native()) == row.native_id.as_deref()
                        && s.kind.as_deref() != Some("daemon")
                })
                .and_then(|s| s.pid);
        }
    }
    let owned: std::collections::HashSet<_> = threads
        .iter()
        .flat_map(|t| {
            t.row
                .t3_identity
                .iter()
                .flat_map(|i| &i.aliases)
                .map(String::as_str)
                .chain(t.row.native_id.as_deref())
        })
        .collect();
    rows.retain(|s| !owned.contains(s.native()) && !owned.contains(s.session_id.as_str()));
    for Thread { row, listed, .. } in threads {
        if listed && harness::by_name(&row.harness).is_some_and(|s| policy.enabled_for(s.kind)) {
            rows.push(row);
        }
    }
}

fn lookup(id: &str) -> Option<Thread> {
    snapshot()
        .ok()?
        .into_iter()
        .find(|t| t.row.session_id == id || t.row.matches_t3(id))
}

/// Resolve a script's saved provider ID to the listed T3 thread. An exact row
/// always wins. A provider history shared by two threads cannot choose a recipient.
pub fn canonical<'a>(rows: &'a [Session], id: &'a str) -> Result<&'a str> {
    if rows.iter().any(|s| s.session_id == id) {
        return Ok(id);
    }
    let mut found = rows.iter().filter(|s| s.matches_t3(id));
    let Some(row) = found.next() else {
        return Ok(id);
    };
    ensure!(
        found.next().is_none(),
        "multiple T3 threads match {id}. Use the thread ID from cones ls"
    );
    Ok(&row.session_id)
}

pub(crate) fn listed(id: &str) -> Option<Session> {
    lookup(id).filter(|t| t.listed).map(|t| t.row)
}

pub fn refuse(id: &str) -> Result<()> {
    ensure!(
        lookup(id).is_none(),
        "T3 Code owns this thread. Use T3 Code for this action, including Stop to interrupt a turn."
    );
    Ok(())
}

pub(crate) fn locate(id: &str) -> Option<show::Located> {
    let Thread { row, database, .. } = lookup(id)?;
    Some(show::Located {
        source: transcript::Source::T3 {
            database: database.clone(),
            session_id: row.session_id.clone(),
        },
        key: history::Key {
            harness: row.harness,
            home: database.parent()?.to_owned(),
            session_id: row.session_id,
        },
        cwd: row.cwd,
    })
}

pub(crate) struct Item {
    pub ordinal: i64,
    pub kind: String,
    pub status: String,
    pub payload: serde_json::Value,
}

#[derive(Default)]
pub(crate) struct Page {
    pub items: Vec<Item>,
    pub bytes: u64,
    pub earlier: bool,
}

// Ordinals span turns. The (thread_id, ordinal) index lets a watch revisit
// unfinished items and everything newer without scanning the conversation.
const VISIBLE: &str = "type IN ('user_message','assistant_message','command_execution',
    'dynamic_tool','file_search','web_search','subagent','file_change','mcp_tool_call')";

pub(crate) fn page(
    path: &Path,
    id: &str,
    from: i64,
    before: i64,
    limit: Option<usize>,
) -> Result<Page> {
    let db = open(path)?;
    let tx = db.unchecked_transaction()?;
    let mut page = Page::default();
    let has_table = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='orchestration_v2_projection_turn_items')",
        [], |r| r.get::<_,bool>(0),
    )?;
    let items = has_table
        && tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_turn_items WHERE thread_id=?)",
            [id],
            |r| r.get::<_, bool>(0),
        )?;
    let sql = if items {
        format!("SELECT ordinal,type,status,payload_json FROM orchestration_v2_projection_turn_items
        WHERE thread_id=?1 AND ordinal>=?2 AND ordinal<?3 AND {VISIBLE} ORDER BY ordinal DESC LIMIT ?4")
    } else {
        // Imported conversations can have only the message projection.
        "SELECT rowid,'message','completed',payload_json FROM orchestration_v2_projection_messages
        WHERE thread_id=?1 AND rowid>=?2 AND rowid<?3 ORDER BY created_at DESC,rowid DESC LIMIT ?4"
            .into()
    };
    let mut stmt = tx.prepare(&sql)?;
    let n = limit
        .and_then(|n| i64::try_from(n).ok())
        .map_or(-1, |n| n.saturating_add(1));
    let mut rows = stmt.query(rusqlite::params![id, from, before, n])?;
    while let Some(r) = rows.next()? {
        if limit == Some(page.items.len()) {
            page.earlier = true;
            break;
        }
        let bytes = r.get_ref(3)?.as_bytes()?;
        page.bytes += bytes.len() as u64;
        page.items.push(Item {
            ordinal: r.get(0)?,
            kind: r.get(1)?,
            status: r.get(2)?,
            payload: serde_json::from_slice(bytes)?,
        });
    }
    page.items.reverse();
    Ok(page)
}

pub(crate) fn run_answer(
    id: &str,
    run: &mut Option<String>,
) -> Result<Option<crate::folder::Outcome>> {
    use crate::folder::Outcome;
    use rusqlite::OptionalExtension;
    let db = open(
        &base()
            .context("missing T3 Code home")?
            .join("userdata/statev2.sqlite"),
    )?;
    let tx = db.unchecked_transaction()?;
    let Some((key, status)) = tx
        .query_row(
            "SELECT run_id,status FROM orchestration_v2_projection_runs
        WHERE thread_id=?1 AND (?2 IS NULL OR run_id=?2) ORDER BY ordinal DESC LIMIT 1",
            rusqlite::params![id, run.as_deref()],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?
    else {
        return Ok(Some(Outcome::Unclear));
    };
    *run = Some(key.clone());
    Ok(Some(match status.as_str() {
        "completed" => {
            let answer = tx.query_row(
                "SELECT json_extract(payload_json,'$.text') FROM orchestration_v2_projection_turn_items
                WHERE thread_id=? AND run_id=? AND type='assistant_message' AND status='completed'
                AND coalesce(json_extract(payload_json,'$.phase'),'')!='commentary'
                ORDER BY ordinal DESC LIMIT 1",
                [id,&key], |r|r.get::<_,String>(0),
            ).optional()?;
            answer
                .filter(|s| !s.is_empty())
                .map_or(Outcome::Unclear, |s| Outcome::Answer(transcript::plain(&s)))
        }
        "waiting" => Outcome::NeedsYou("waiting for input in T3 Code".into()),
        "failed" => Outcome::Failed("T3 Code turn failed".into()),
        "cancelled" | "interrupted" => Outcome::Interrupted,
        "preparing" | "starting" | "running" | "queued" | "interrupting" => return Ok(None),
        _ => Outcome::Unclear,
    }))
}

pub(crate) fn send(id: &str, text: &str) -> Result<Option<String>, Delivery> {
    use Delivery::{NotSent, Unclear};
    lookup(id)
        .filter(|t| t.listed && t.row.session_id == id)
        .context("thread unavailable in T3 Code")
        .map_err(NotSent)?;
    let cli = harness::executable("t3", &harness::launch_path())
        .context("T3 Code CLI missing")
        .map_err(NotSent)?;
    let mut child = Command::new(cli)
        .args(["thread", "send", "--base-dir"])
        .arg(base().context("missing T3 Code home").map_err(NotSent)?)
        .args(["--json", id, "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("starting t3 thread send")
        .map_err(NotSent)?;
    let wrote = child.stdin.take().unwrap().write_all(text.as_bytes());
    let output = child
        .wait_with_output()
        .context("waiting for T3 Code")
        .map_err(Unclear)?;
    wrote
        .context("writing message to T3 Code")
        .map_err(Unclear)?;
    let status = output.status;
    if !status.success() {
        return Err(Unclear(anyhow::anyhow!(
            "t3 thread send exited {status}. Check T3 Code before retrying"
        )));
    }
    // A successful send without a receipt is still a send. Never retry it.
    let receipt = serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap_or_default();
    Ok(receipt["runId"]
        .as_str()
        .filter(|r| receipt["threadId"] == id && !r.is_empty())
        .map(str::to_owned))
}
