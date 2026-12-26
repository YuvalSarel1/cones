//! A session's flock covers recovery, numbering and delivery, including inbox pickup.
//! Before Queued is renamed, the caller has no acknowledgement and a taken file stays
//! linked. After it, the pickup key makes replays harmless. Queued is safe to deliver.
//! Delivering can mean either side of the call: require a transcript receipt or keep
//! the text as Unsent, never retry. Only NotSent can go back to Queued. Sent and
//! Unsent are final for delivery, even if killed before returning or publishing files.
use super::{Delivery, Note, Phase, Sender, deliver_once};
use crate::{
    fleet::{self, Session, State},
    harness, opencode, output, private_dir, private_file,
};
use anyhow::{Context, Result, ensure};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{BufRead, BufReader, ErrorKind, Seek, SeekFrom, Write},
    os::unix::fs::{FileExt as _, MetadataExt},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant, SystemTime},
};

// Extra evidence stays in the same atomic replacement as the public Note. The
// transcript must still be identifiable after the session leaves the roster.
#[derive(Serialize, Deserialize)]
pub(super) struct Record {
    #[serde(flatten)]
    pub note: Note,
    pickup: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub t3_run: Option<String>,
    pub source: Option<Source>,
    #[serde(default)]
    pub boundary: Option<Boundary>,
    // A subsequent Unsent must not uncover an older answer.
    #[serde(default)]
    acknowledged: bool,
    read_through: Option<u64>,
}

#[derive(Serialize, Deserialize, PartialEq)]
pub(super) struct Source {
    pub harness: String,
    pub path: PathBuf,
    native: String,
}

/// Validate the same open file we'll read, including an in-place rewrite at the delivery offset.
#[derive(Serialize, Deserialize, PartialEq)]
pub(super) struct Boundary {
    dev: u64,
    ino: u64,
    tail: [u8; 32],
}

impl Boundary {
    pub fn at(file: &File, offset: u64) -> Result<Self> {
        let meta = file.metadata()?;
        let start = offset.saturating_sub(512);
        let mut tail = vec![0; (offset - start) as usize];
        file.read_exact_at(&mut tail, start)?;
        Ok(Self {
            dev: meta.dev(),
            ino: meta.ino(),
            tail: Sha256::digest(tail).into(),
        })
    }
}

/// Use precisely the payload sent to the harness. A bare Claude prompt has no sender.
pub(super) fn payload(harness: &str, note: &Note) -> Result<String> {
    if harness == "claude" {
        harness::envelope(&note.text, harness::Origin::Folder(&note.from))
    } else {
        Ok(note.text.clone())
    }
}

pub(super) fn prompt(harness: &str, event: &serde_json::Value) -> Option<String> {
    let parts = harness::by_name(harness)?
        .transcript
        .messages
        .user
        .parts(event, true);
    (!parts.is_empty() && crate::transcript::turn_end(harness, event).is_none())
        .then(|| parts.join("\n"))
}

/// Whether `event` is the user record that took the payload `want`. Claude 2.1.353 writes
/// a delivered note as a peer record whose content frames the envelope in its own words.
pub(super) fn carries(harness: &str, event: &serde_json::Value, want: &str) -> bool {
    prompt(harness, event).is_some_and(|p| {
        p == want
            || (event.pointer("/origin/kind").and_then(|k| k.as_str()) == Some("peer")
                && event
                    .pointer("/message/content")
                    .and_then(|c| c.as_str())
                    .is_some_and(|c| c.contains(&format!("\n{want}\n"))))
    })
}

impl Source {
    /// Claude 2.1.353 that bypasses prompts, without `crossSessionInbound: accept`, keeps a peer
    /// note until its user approves it and says so in a system record.
    // ponytail: any such record after the note's offset counts; the record names no note.
    fn held(&self, offset: u64) -> bool {
        if self.harness != "claude" {
            return false;
        }
        let Ok(mut file) = output::open_read(&self.path) else {
            return false;
        };
        file.seek(SeekFrom::Start(offset)).is_ok()
            && BufReader::new(file)
                .lines()
                .map_while(Result::ok)
                .filter_map(|l| serde_json::from_str::<serde_json::Value>(&l).ok())
                .any(|v| {
                    v["type"] == "system"
                        && v["content"]
                            .as_str()
                            .is_some_and(|c| c.starts_with("Held peer message"))
                })
    }

    fn of(row: &Session, claude: &Path) -> Result<Option<Self>> {
        let path = if row.harness == "opencode" {
            opencode::session_database(
                &harness::home_of(row, claude),
                row.native(),
                &row.cwd,
                row.transcript_path.as_deref(),
            )?
        } else if let Some(path) = &row.transcript_path {
            path.clone()
        } else {
            return Ok(None);
        };
        Ok(Some(Self {
            harness: row.harness.clone(),
            path,
            native: row.native().to_owned(),
        }))
    }

    fn start(&self) -> Result<(u64, Option<Boundary>)> {
        if self.harness == "opencode" {
            // SQLite conversations have message ordinals instead of byte offsets.
            let mut at = 0;
            loop {
                let count = opencode::conversation_page(&self.path, &self.native, at, 64)?.len();
                at += count;
                if count < 64 {
                    return Ok((at as u64, None));
                }
            }
        }
        let file = output::open_read(&self.path)?;
        let offset = file.metadata()?.len();
        Ok((offset, Some(Boundary::at(&file, offset)?)))
    }

    fn receipt(&self, offset: u64, start: u64, record: &Record) -> Result<Option<u64>> {
        let want = payload(&self.harness, &record.note)?;
        let matches = |event: &serde_json::Value| carries(&self.harness, event, &want);
        let mut at = start;
        if self.harness == "opencode" {
            loop {
                let page = opencode::conversation_page(&self.path, &self.native, at as usize, 64)?;
                for event in &page {
                    at += 1;
                    if matches(event) {
                        return Ok(Some(at));
                    }
                }
                if page.len() < 64 {
                    return Ok(None);
                }
            }
        }
        let mut file = BufReader::new(output::open_read(&self.path)?);
        if let Some(saved) = &record.boundary
            && (file.get_ref().metadata()?.len() < offset
                || &Boundary::at(file.get_ref(), offset)? != saved)
        {
            return Ok(None);
        }
        // An offset inside an old record cannot identify that record, even if
        // its suffix happens to parse as JSON.
        file.seek(SeekFrom::Start(start.saturating_sub(1)))?;
        if start > 0 {
            at += file.skip_until(b'\n')?.saturating_sub(1) as u64;
        }
        let mut line = Vec::new();
        loop {
            line.clear();
            at += file.read_until(b'\n', &mut line)? as u64;
            if !line.ends_with(b"\n") {
                return Ok(None);
            }
            if serde_json::from_slice(&line).is_ok_and(|v| matches(&v)) {
                return Ok(Some(at));
            }
        }
    }
}

fn directory(state: &Path, id: &str) -> Result<PathBuf> {
    ensure!(
        Path::new(id).file_name().is_some_and(|s| s == id),
        "invalid session id"
    );
    Ok(state.join("folder/notes").join(id))
}

fn lock(dir: &Path) -> Result<File> {
    let parent = dir.parent().unwrap();
    private_dir(parent.parent().unwrap())?;
    private_dir(parent)?;
    let file = private_file(&dir.with_added_extension("lock"))?;
    file.lock_exclusive()?;
    private_dir(dir)?;
    Ok(file)
}

fn entries(dir: &Path) -> Result<Vec<fs::DirEntry>> {
    match fs::read_dir(dir) {
        Ok(entries) => Ok(entries.collect::<std::io::Result<_>>()?),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(e.into()),
    }
}

fn load(dir: &Path) -> Result<Vec<Record>> {
    let mut records = Vec::new();
    for entry in entries(dir)? {
        let path = entry.path();
        if path.extension().is_none_or(|s| s != "json") {
            continue;
        }
        let record: Record = serde_json::from_reader(BufReader::new(output::open_read(&path)?))
            .with_context(|| format!("reading {}", path.display()))?;
        ensure!(
            dir.file_name()
                .is_some_and(|id| id == record.note.to.as_str())
                && path.ends_with(format!("{}.json", record.note.id)),
            "wrong note in {}",
            path.display()
        );
        records.push(record);
    }
    records.sort_unstable_by_key(|r| r.note.id);
    Ok(records)
}

fn save(dir: &Path, record: &Record) -> Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(&serde_json::to_vec(record)?)?;
    tmp.as_file().sync_all()?;
    crash("before-rename");
    tmp.persist(dir.join(format!("{}.json", record.note.id)))?;
    File::open(dir)?.sync_all()?;
    crash(match record.note.phase {
        Phase::Queued => "queued",
        Phase::Delivering { .. } => "delivering",
        Phase::Sent { .. } => "sent",
        Phase::Unsent { .. } => "unsent",
    });
    Ok(())
}

// Exercise the narrow windows between syscalls with real process death.
pub(super) fn crash(point: &str) {
    if cfg!(debug_assertions) && std::env::var("CONES_TEST_KILL_NOTE").as_deref() == Ok(point) {
        unsafe { libc::raise(libc::SIGKILL) };
    }
}

fn unclear(reason: impl std::fmt::Display) -> Phase {
    Phase::Unsent {
        why: format!("note may not have arrived: {reason}"),
    }
}

fn deliver(
    dir: &Path,
    state: &Path,
    claude: &Path,
    row: &Session,
    record: &mut Record,
) -> Result<()> {
    if record.source.is_none() {
        record.source = Source::of(row, claude)?;
    }
    for attempt in 0..2 {
        let (offset, boundary) = record
            .source
            .as_ref()
            .map_or(Ok((0, None)), Source::start)?;
        record.boundary = boundary;
        record.note.phase = Phase::Delivering { offset };
        save(dir, record)?;
        let note = &record.note;
        let result = if row.is_t3() {
            crate::t3::send(&row.session_id, &note.text).map(|run| record.t3_run = run)
        } else {
            deliver_once(row, state, claude, &note.text, &note.from)
        };
        crash("after-call");
        record.note.phase = match result {
            Ok(()) => Phase::Sent { offset },
            Err(Delivery::Unclear(e)) => unclear(e),
            Err(Delivery::NotSent(_)) if attempt == 0 => Phase::Queued,
            Err(Delivery::NotSent(e)) => Phase::Unsent { why: e.to_string() },
        };
        record.acknowledged = matches!(record.note.phase, Phase::Sent { .. });
        save(dir, record)?;
        if record.note.phase != Phase::Queued {
            break;
        }
        crash("retry");
    }
    Ok(())
}

/// While a new note waits in the daemon, the rollout can still end at the
/// previous turn. Use the saved rollout even if the row has disappeared.
pub(super) fn gone(
    row: Option<&Session>,
    source: Option<&Source>,
    deadline: Option<Instant>,
) -> bool {
    if row.is_some_and(super::command::live) {
        return false;
    }
    let (path, id) = match (row, source) {
        (_, Some(s)) if s.harness == "codex" => (Some(s.path.as_path()), s.native.as_str()),
        (Some(r), _) if super::command::daemon_thread(r) => {
            (r.transcript_path.as_deref(), r.native())
        }
        _ => return true,
    };
    path.and_then(crate::codex::home_of)
        .is_some_and(|home| crate::codex::control::released(home, id, deadline))
}

fn settle(
    dir: &Path,
    state: &Path,
    claude: &Path,
    row: Option<&Session>,
    records: &mut [Record],
) -> Result<Vec<Note>> {
    let mut changed = vec![];
    let mut ended = None;
    for i in 0..records.len() {
        let (earlier, rest) = records.split_at_mut(i);
        let record = &mut rest[0];
        match record.note.phase {
            Phase::Queued => {
                // A client can switch conversations without changing its row id.
                if let Some(row) = row.filter(|r| {
                    record
                        .source
                        .as_ref()
                        .is_none_or(|s| s.harness == r.harness && s.native == r.native())
                }) {
                    deliver(dir, state, claude, row, record)?;
                } else {
                    record.note.phase = Phase::Unsent {
                        why: "agent ended before delivery".into(),
                    };
                    save(dir, record)?;
                }
            }
            Phase::Delivering { offset } | Phase::Sent { offset }
                if record.read_through.is_none() && record.t3_run.is_none() =>
            {
                let interrupted = matches!(record.note.phase, Phase::Delivering { .. });
                record.acknowledged |= !interrupted;
                if record.source.is_none() {
                    record.source = row.and_then(|r| Source::of(r, claude).ok().flatten());
                }
                // Two equal notes can have the same offset while the agent is busy.
                // A user line counts for only one of them.
                let start = earlier
                    .iter()
                    .rev()
                    .find_map(|r| {
                        (r.source == record.source
                            && r.note.text == record.note.text
                            && (r.note.from == record.note.from
                                || r.source.as_ref().is_none_or(|s| s.harness != "claude")))
                        .then_some(r.read_through)
                        .flatten()
                    })
                    .unwrap_or_default()
                    .max(offset);
                record.read_through = record
                    .source
                    .as_ref()
                    .and_then(|s| s.receipt(offset, start, record).ok().flatten());
                let held = record.read_through.is_none()
                    && !interrupted
                    && record.source.as_ref().is_some_and(|s| s.held(offset));
                let was = std::mem::replace(&mut record.note.held, held);
                record.note.phase = if record.read_through.is_some() {
                    Phase::Sent { offset }
                } else if interrupted {
                    unclear("delivery interrupted")
                } else if *ended.get_or_insert_with(|| gone(row, record.source.as_ref(), None)) {
                    unclear("agent ended before reading it")
                } else if row.is_some_and(|r| {
                    // A live Claude background job says `done` between turns.
                    matches!(r.state, State::Idle | State::Done)
                        && !super::command::daemon_thread(r)
                }) && record
                    .note
                    .at
                    .elapsed()
                    .is_ok_and(|age| age >= Duration::from_secs(60))
                {
                    unclear("agent is idle and has not read it")
                } else if held != was {
                    Phase::Sent { offset }
                } else {
                    continue;
                };
                save(dir, record)?;
                if !interrupted && record.read_through.is_some() {
                    continue;
                }
            }
            _ => continue,
        }
        changed.push(record.note.clone());
    }
    Ok(changed)
}

pub fn submit(
    state: &Path,
    claude: &Path,
    row: &Session,
    from: Sender,
    text: &str,
) -> Result<Note> {
    let note = enqueue(state, claude, row, from, text, None)?;
    if let Phase::Unsent { why } = &note.phase {
        anyhow::bail!("{why}");
    }
    Ok(note)
}

/// A durable record owns this range even if the service died before retiring it.
/// Recovery handles any remaining delivery, without reopening a closed recipient.
pub(super) fn recorded(state: &Path, session: &str, key: &str) -> Result<bool> {
    let dir = directory(state, session)?;
    let _lock = lock(&dir)?;
    Ok(load(&dir)?.iter().any(|r| r.pickup.as_deref() == Some(key)))
}

/// The folder was uninstalled with the inbox file `seq` taken: a pickup from it still queued is
/// never delivered, also by a later service. Its bytes are in the folder's orphans.
pub(super) fn orphaned(state: &Path, session: &str, seq: &str) -> Result<()> {
    let dir = directory(state, session)?;
    if !dir.is_dir() {
        return Ok(());
    }
    let _lock = lock(&dir)?;
    for mut record in load(&dir)? {
        let ours = record
            .pickup
            .as_deref()
            .is_some_and(|k| k.split_once('.').is_some_and(|(s, _)| s == seq));
        if ours && record.note.phase == Phase::Queued {
            record.note.phase = Phase::Unsent {
                why: "the folder was uninstalled before delivery".into(),
            };
            save(&dir, &record)?;
        }
    }
    Ok(())
}

pub(super) fn pending(state: &Path, session: &str, from: &Sender) -> Result<Option<Record>> {
    Ok(load(&directory(state, session)?)?
        .into_iter()
        .rev()
        .find(|r| {
            &r.note.from == from && (r.acknowledged || matches!(r.note.phase, Phase::Sent { .. }))
        }))
}

/// The first note after `note` that went out once its transcript reached `end`.
pub(super) fn after(state: &Path, note: &Note, end: u64) -> Result<Option<Record>> {
    Ok(load(&directory(state, &note.to)?)?.into_iter().find(|r| {
        r.note.id > note.id && matches!(r.note.phase, Phase::Sent { offset } if offset >= end)
    }))
}

pub(super) fn refresh(state: &Path, note: &Note) -> Result<Record> {
    let path = directory(state, &note.to)?.join(format!("{}.json", note.id));
    Ok(serde_json::from_reader(BufReader::new(output::open_read(
        &path,
    )?))?)
}

/// A taken file stays linked until this succeeds. The key identifies the file
/// and byte range across restarts, even when a later pickup has identical text.
pub fn submit_taken(
    state: &Path,
    claude: &Path,
    row: &Session,
    from: Sender,
    text: &str,
    key: &str,
) -> Result<Note> {
    ensure!(!key.is_empty(), "missing inbox pickup key");
    enqueue(state, claude, row, from, text, Some(key))
}

fn enqueue(
    state: &Path,
    claude: &Path,
    row: &Session,
    from: Sender,
    text: &str,
    pickup: Option<&str>,
) -> Result<Note> {
    let dir = directory(state, &row.session_id)?;
    let _lock = lock(&dir)?;
    let mut records = load(&dir)?;
    // A sender can die while the service stays up. Settle its work before the next note.
    settle(&dir, state, claude, Some(row), &mut records)?;
    if pickup.is_some()
        && let Some(r) = records.iter().find(|r| r.pickup.as_deref() == pickup)
    {
        ensure!(r.note.text == text, "inbox pickup changed");
        return Ok(r.note.clone());
    }
    let id = records
        .last()
        .map_or(0, |r| r.note.id)
        .checked_add(1)
        .context("note id overflow")?;
    let mut record = Record {
        note: Note {
            id,
            to: row.session_id.clone(),
            from,
            text: text.to_owned(),
            at: SystemTime::now(),
            phase: Phase::Queued,
            held: false,
        },
        pickup: pickup.map(str::to_owned),
        t3_run: None,
        source: Source::of(row, claude)?,
        boundary: None,
        acknowledged: false,
        read_through: None,
    };
    save(&dir, &record)?;
    deliver(&dir, state, claude, row, &mut record)?;
    Ok(record.note)
}

/// At service start and on subsequent passes, settle interrupted deliveries
/// and check sent notes against the transcript, including sessions now gone.
/// A ledger whose every note is final is read again only once its folder changes.
pub fn recover(state: &Path, rows: &[Session]) -> Result<Vec<Note>> {
    static SETTLED: Mutex<Option<HashMap<PathBuf, SystemTime>>> = Mutex::new(None);
    let mut settled = SETTLED.lock().unwrap_or_else(|e| e.into_inner());
    let settled = settled.get_or_insert_with(HashMap::new);
    let claude = fleet::claude_dir()?;
    let mut changed = Vec::new();
    let time = |dir: &Path| dir.symlink_metadata().and_then(|m| m.modified()).ok();
    for entry in entries(&state.join("folder/notes"))? {
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let dir = entry.path();
        if time(&dir).is_some() && settled.get(&dir) == time(&dir).as_ref() {
            continue;
        }
        let _lock = lock(&dir)?;
        let mut records = load(&dir)?;
        let row = rows.iter().find(|r| {
            entry.file_name() == r.session_id.as_str()
                && (super::command::live(r) || super::command::daemon_thread(r))
        });
        changed.extend(settle(&dir, state, &claude, row, &mut records)?);
        let fin = |r: &Record| {
            r.t3_run.is_some()
                || r.read_through.is_some()
                || matches!(r.note.phase, Phase::Unsent { .. })
        };
        match (records.iter().all(fin), time(&dir)) {
            (true, Some(at)) => settled.insert(dir, at),
            _ => settled.remove(&dir),
        };
    }
    Ok(changed)
}

/// Atomic replacements let mail and wait read without waiting for a sender.
pub fn notes(state: &Path, session_id: &str) -> Result<Vec<Note>> {
    Ok(load(&directory(state, session_id)?)?
        .into_iter()
        .map(|r| r.note)
        .collect())
}

/// Rebuild inbox.unsent from the journal on every publication, including equal notes.
pub fn unsent(notes: &[Note]) -> String {
    let mut out = String::new();
    for note in notes {
        if matches!(note.phase, Phase::Unsent { .. }) {
            out.push_str(&note.text);
            if !note.text.ends_with('\n') {
                out.push('\n');
            }
        }
    }
    out
}

pub fn trouble(notes: &[Note]) -> Option<&str> {
    let mut last = None;
    for note in notes.iter().rev() {
        if let Phase::Unsent { why } = &note.phase {
            if why.contains("may not have arrived") {
                return Some(why);
            }
            last.get_or_insert(why.as_str());
        }
    }
    last
}
