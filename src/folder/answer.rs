//! Piece 3: the answer to a note, read from the recipient's transcript after the offset saved
//! before delivery. Only whole lines are read, so a record still being written is no answer,
//! and the note is found by its place, so equal texts stay apart: each earlier note with the
//! same text takes the first copy at or after its own offset, and this note the next.
use super::{
    Outcome, Phase, Sender,
    command::Env,
    notes::{self, Boundary, Record},
};
use crate::{
    fleet::{Session, State},
    transcript::{self, Role, TurnEnd},
};
use anyhow::Result;
use serde_json::Value;
use std::{
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    os::unix::fs::MetadataExt,
    path::Path,
    time::{Duration, Instant},
};

/// How often the transcript is read; the roster only every `coordinator::beat()`.
const POLL: Duration = Duration::from_millis(200);

pub fn answer(
    env: &Env,
    session: &str,
    from: &Sender,
    initial: Option<&Session>,
    deadline: Option<Instant>,
) -> Result<Outcome> {
    let mut record = notes::pending(env.state, session, from)?;
    let t3 = initial.is_some_and(Session::is_t3);
    let mut run = record.as_ref().and_then(|r| r.t3_run.clone());
    if t3 && record.is_some() && run.is_none() {
        return Ok(Outcome::Failed(
            "No T3 run receipt for this note. Check the thread in T3 Code.".into(),
        ));
    }
    // A test learns here that this waiter has chosen its note, instead of guessing how long
    // a loaded machine takes to get this far.
    if cfg!(debug_assertions)
        && let Some(path) = std::env::var_os("CONES_TEST_WAITING")
    {
        use std::io::Write;
        let _ = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .and_then(|mut f| writeln!(f, "{session}"));
    }
    let mut row = initial.cloned();
    let mut walk: Option<Walk> = None;
    let poll = super::poll(POLL);
    let mut look = Instant::now() + crate::coordinator::beat();
    let mut check_recipient = true;
    let timed_out = || {
        // Inspect the initial snapshot even with no budget left, so answers
        // already there are printed alongside a target that times out.
        std::thread::sleep(match deadline {
            Some(d) => poll.min(d.saturating_duration_since(Instant::now())),
            None => poll,
        });
        deadline.is_some_and(|d| Instant::now() >= d)
    };
    loop {
        if Instant::now() >= look {
            look = Instant::now() + crate::coordinator::beat();
            match env.wait_rows(deadline) {
                Ok(Some(rows)) => row = rows.into_iter().find(|s| s.session_id == session),
                Ok(None) => return Ok(Outcome::RanOut),
                Err(_) => {}
            }
            check_recipient = true;
        }
        if t3 {
            if let Some(outcome) = crate::t3::run_answer(session, &mut run)? {
                return Ok(outcome);
            }
            match &row {
                None => return Ok(Outcome::Gone),
                Some(r) if r.state == State::Blocked => {
                    return Ok(Outcome::NeedsYou("waiting for input in T3 Code".into()));
                }
                _ => {}
            }
            if timed_out() {
                return Ok(Outcome::RanOut);
            }
            continue;
        }
        if let Some(r) = &mut record
            && walk.as_ref().is_none_or(|w| !w.queue.is_empty())
        {
            *r = notes::refresh(env.state, &r.note)?;
            if let Phase::Unsent { why } = &r.note.phase {
                return Ok(Outcome::Failed(why.clone()));
            }
        }
        let source = record.as_ref().and_then(|r| r.source.as_ref());
        let harness = source
            .map(|s| &s.harness)
            .or_else(|| row.as_ref().map(|r| &r.harness));
        let path = source
            .map(|s| &s.path)
            .or_else(|| row.as_ref().and_then(|r| r.transcript_path.as_ref()));
        if let Some(harness) = harness {
            if !transcript::reads_turns(harness) {
                return Ok(Outcome::Failed(format!(
                    "cones cannot read where a {harness} turn ends"
                )));
            }
            if let Some(path) = path {
                if walk.is_none() {
                    walk = match &record {
                        Some(r) => Some(Walk::new(env.state, r, harness)?),
                        None => Walk::current(path, harness),
                    };
                }
                if let Some(w) = &mut walk
                    && let Some(outcome) = w.read(
                        path,
                        harness,
                        record.as_ref().and_then(|r| r.boundary.as_ref()),
                    )?
                {
                    // This turn ended before a later note went out, so the agent now works on
                    // that one: wait for its answer, as `result` says.
                    if let (Some(r), Some(end)) = (&record, w.ended)
                        && let Some(later) = notes::after(env.state, &r.note, end)?
                    {
                        record = Some(later);
                        walk = None;
                        continue;
                    }
                    return Ok(outcome);
                }
            }
        }
        if let Some(row) = &row
            && row.state == State::Failed
        {
            return Ok(Outcome::Failed(
                row.last.clone().unwrap_or_else(|| "agent failed".into()),
            ));
        }
        if check_recipient && notes::gone(row.as_ref(), source, deadline) {
            return Ok(Outcome::Gone);
        }
        check_recipient = false;
        if let Some(row) = &row
            && row.state == State::Blocked
        {
            let what = walk.as_ref().and_then(|w| w.tool.clone());
            return Ok(Outcome::NeedsYou(
                what.or_else(|| row.last.clone())
                    .unwrap_or_else(|| "it waits for its user".into()),
            ));
        }
        if timed_out() {
            return Ok(Outcome::RanOut);
        }
    }
}

/// Where a reading of one transcript stands, so each poll reads only what was added.
#[derive(Default)]
struct Walk {
    want: String,
    /// The byte after the last whole line read.
    pos: u64,
    offset: u64,
    /// The offsets of the earlier notes with this text that no copy has matched yet, then
    /// this note's; it is found when the queue is empty.
    queue: Vec<u64>,
    /// The record before was a copy of this text: Codex writes each prompt twice.
    copy: bool,
    said: Option<String>,
    /// The turn's last tool call, `name: argument`, for what it is waiting on.
    tool: Option<String>,
    file: Option<(u64, u64)>,
    /// Where the turn that answered ends.
    ended: Option<u64>,
}

impl Walk {
    fn new(state: &Path, record: &Record, harness: &str) -> Result<Self> {
        let note = &record.note;
        let Phase::Sent { offset } = note.phase else {
            anyhow::bail!("note not delivered");
        };
        let mut queue: Vec<_> = super::notes(state, &note.to)?
            .into_iter()
            .filter(|n| {
                n.id < note.id
                    && n.text == note.text
                    && (harness != "claude" || n.from == note.from)
            })
            .filter_map(|n| match n.phase {
                Phase::Delivering { offset } | Phase::Sent { offset } => Some(offset),
                _ => None,
            })
            .collect();
        queue.push(offset);
        Ok(Self {
            pos: *queue.iter().min().unwrap(),
            offset,
            queue,
            want: notes::payload(harness, note)?,
            ..Self::default()
        })
    }

    /// A launch has no ledger note. Start just after its last complete prompt.
    fn current(path: &Path, harness: &str) -> Option<Self> {
        let bytes = fs::read(path).ok()?;
        let mut pos = 0;
        let mut last = None;
        for line in bytes.split_inclusive(|b| *b == b'\n') {
            pos += line.len() as u64;
            if line.ends_with(b"\n")
                && let Ok(v) = serde_json::from_slice(line)
                && notes::prompt(harness, &v).is_some()
            {
                last = Some(pos);
            }
        }
        Some(Self {
            pos: last?,
            ..Self::default()
        })
    }

    fn read(
        &mut self,
        path: &Path,
        harness: &str,
        boundary: Option<&Boundary>,
    ) -> Result<Option<Outcome>> {
        let Ok(mut file) = File::open(path) else {
            return Ok(None);
        };
        let meta = file.metadata()?;
        let same = *self.file.get_or_insert((meta.dev(), meta.ino())) == (meta.dev(), meta.ino());
        if !same
            || meta.len() < self.offset.max(self.pos)
            || (boundary.is_some() && boundary != Some(&Boundary::at(&file, self.offset)?))
        {
            return Ok(Some(Outcome::Unclear));
        }
        file.seek(SeekFrom::Start(self.pos))?;
        let mut bytes = Vec::new();
        file.take(meta.len() - self.pos).read_to_end(&mut bytes)?;
        let whole = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        let mut at = self.pos;
        self.pos += whole as u64;
        for line in bytes[..whole].split_inclusive(|b| *b == b'\n') {
            let start = at;
            at += line.len() as u64;
            let Ok(v) = serde_json::from_slice::<Value>(line) else {
                continue;
            };
            let end = transcript::turn_end(harness, &v);
            if !self.queue.is_empty() {
                let copy = notes::carries(harness, &v, &self.want);
                if copy && !self.copy && start >= self.queue[0] {
                    self.queue.remove(0);
                }
                if harness == "codex"
                    && (copy || end.is_some() || transcript::record(harness, &v).is_some())
                {
                    self.copy = copy;
                }
                continue;
            }
            if let Some(m) = transcript::record(harness, &v).filter(|m| m.role == Role::Assistant) {
                if !m.text.trim().is_empty() {
                    self.said = Some(m.text);
                }
                if let Some(t) = m.tools.last() {
                    let arg = t.detail.split_whitespace().collect::<Vec<_>>().join(" ");
                    self.tool = Some(format!("{}: {arg}", t.name));
                }
            }
            if end.is_some() {
                self.ended = Some(at);
            }
            match end {
                Some(TurnEnd::Answered) => {
                    return Ok(Some(Outcome::Answer(self.said.take().unwrap_or_default())));
                }
                Some(TurnEnd::Interrupted) => return Ok(Some(Outcome::Interrupted)),
                Some(TurnEnd::Failed(why)) => return Ok(Some(Outcome::Failed(why))),
                None => {}
            }
        }
        Ok(None)
    }
}
