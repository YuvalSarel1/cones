//! Piece 3: the answer to a note, read from the recipient's transcript after the offset saved
//! before delivery. Only whole lines are read, so a record still being written is no answer,
//! and the note is found by its place, so equal texts stay apart: each earlier note with the
//! same text takes the first copy at or after its own offset, and this note the next.
use super::{Note, Outcome, Phase, command::Env};
use crate::{
    fleet::{Session, State},
    transcript::{self, Role, TurnEnd},
};
use anyhow::Result;
use serde_json::Value;
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    os::unix::fs::MetadataExt,
    path::Path,
    time::{Duration, Instant},
};

/// How often the transcript is read; the roster only every `coordinator::beat()`.
const POLL: Duration = Duration::from_millis(200);

pub fn answer(env: &Env, note: &Note, timeout: Option<Duration>) -> Result<Outcome> {
    let deadline = timeout.map(|t| Instant::now() + t);
    let mut note = note.clone();
    let mut row: Option<Session> = None;
    let mut walk: Option<Walk> = None;
    let mut look = Instant::now();
    loop {
        let found = walk.as_ref().is_some_and(|w| w.queue.is_empty());
        if !found && !matches!(note.phase, Phase::Sent { .. }) {
            // Still in the ledger's hands: queued, or settled by a restart meanwhile.
            if let Some(now) = super::notes(env.state, &note.to)?
                .into_iter()
                .find(|n| n.id == note.id)
            {
                note = now;
            }
        }
        let offset = match &note.phase {
            Phase::Unsent { why } if !found => return Ok(Outcome::Failed(why.clone())),
            Phase::Delivering { offset } | Phase::Sent { offset } => Some(*offset),
            _ => None,
        };
        let mut gone = false;
        if Instant::now() >= look {
            look = Instant::now() + crate::coordinator::beat();
            // A registry mid-rewrite is read again at the next look.
            if let Ok(rows) =
                crate::tui::sessions(env.claude, env.state, &crate::config::defaults(env.jobs))
            {
                match rows
                    .into_iter()
                    .find(|s| s.session_id == note.to || s.native_id.as_deref() == Some(&note.to))
                {
                    Some(r) => row = Some(r),
                    None => gone = true,
                }
            }
        }
        if let (Some(row), Some(offset)) = (&row, offset) {
            if !transcript::reads_turns(&row.harness) {
                return Ok(Outcome::Failed(format!(
                    "cones cannot read where a {} turn ends",
                    row.harness
                )));
            }
            if let Some(path) = &row.transcript_path {
                let walk = match &mut walk {
                    Some(w) => w,
                    None => walk.insert(Walk::new(env.state, &note, offset)?),
                };
                if let Some(outcome) = walk.read(path, &row.harness, &note.text)? {
                    return Ok(outcome);
                }
            }
        }
        if gone {
            return Ok(Outcome::Gone);
        }
        if let Some(row) = &row
            && row.state == State::Blocked
        {
            let what = walk.as_ref().and_then(|w| w.tool.clone());
            return Ok(Outcome::NeedsYou(
                what.or_else(|| row.last.clone())
                    .unwrap_or_else(|| "it waits for its user".into()),
            ));
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Ok(Outcome::RanOut);
        }
        std::thread::sleep(match deadline {
            Some(d) => POLL.min(d.saturating_duration_since(Instant::now())),
            None => POLL,
        });
    }
}

/// Where a reading of one transcript stands, so each poll reads only what was added.
struct Walk {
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
}

impl Walk {
    fn new(state: &Path, note: &Note, offset: u64) -> Result<Self> {
        let mut earlier: Vec<(u64, u64)> = super::notes(state, &note.to)?
            .into_iter()
            .filter(|n| n.id < note.id && n.text == note.text)
            .filter_map(|n| match n.phase {
                Phase::Delivering { offset } | Phase::Sent { offset } => Some((n.id, offset)),
                _ => None,
            })
            .collect();
        earlier.sort();
        // ponytail: reads back from the oldest note with the same text, once; an agent sent
        // one text thousands of times reads that far on its first poll.
        let mut queue: Vec<u64> = earlier.into_iter().map(|(_, o)| o).collect();
        queue.push(offset);
        Ok(Self {
            pos: queue.iter().copied().min().unwrap_or(offset),
            offset,
            queue,
            copy: false,
            said: None,
            tool: None,
            file: None,
        })
    }

    fn read(&mut self, path: &Path, harness: &str, text: &str) -> Result<Option<Outcome>> {
        let Ok(mut file) = File::open(path) else {
            return Ok(None);
        };
        let meta = file.metadata()?;
        let same = *self.file.get_or_insert((meta.dev(), meta.ino())) == (meta.dev(), meta.ino());
        if !same || meta.len() < self.offset.max(self.pos) {
            return Ok(Some(Outcome::Unclear));
        }
        file.seek(SeekFrom::Start(self.pos))?;
        let mut bytes = Vec::new();
        file.take(meta.len() - self.pos).read_to_end(&mut bytes)?;
        let whole = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        let want = transcript::plain(text);
        let mut at = self.pos;
        self.pos += whole as u64;
        for line in bytes[..whole].split_inclusive(|b| *b == b'\n') {
            let start = at;
            at += line.len() as u64;
            let Ok(v) = serde_json::from_slice::<Value>(line) else {
                continue;
            };
            let message = transcript::record(harness, &v);
            let end = transcript::turn_end(harness, &v);
            if !self.queue.is_empty() {
                let copy = message
                    .as_ref()
                    .is_some_and(|m| m.role == Role::User && unwrap(&m.text) == want);
                if copy && !self.copy && start >= self.queue[0] {
                    self.queue.remove(0);
                }
                if message.is_some() || end.is_some() {
                    self.copy = copy;
                }
                continue;
            }
            if let Some(m) = message.filter(|m| m.role == Role::Assistant) {
                if !m.text.trim().is_empty() {
                    self.said = Some(m.text);
                }
                if let Some(t) = m.tools.last() {
                    let arg = t.detail.split_whitespace().collect::<Vec<_>>().join(" ");
                    self.tool = Some(format!("{}: {arg}", t.name));
                }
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

/// The note inside Claude's cross-session envelope, wherever the session put it.
pub(super) fn unwrap(text: &str) -> &str {
    const OPEN: &str = "<cross-session-message";
    const CLOSE: &str = "\n</cross-session-message>";
    let Some(at) = text.find(OPEN) else {
        return text;
    };
    let rest = &text[at..];
    match (rest.find(">\n"), rest.rfind(CLOSE)) {
        (Some(open), Some(close)) if open + 2 <= close => &rest[open + 2..close],
        _ => text,
    }
}
