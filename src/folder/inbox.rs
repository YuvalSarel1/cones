//! Piece 4: inbox pickup, once nobody holds the file open for writing.
//!
//! A note in an `inbox` is the only copy until it is taken, and is taken by one rename: the inbox
//! is swapped with an empty file made first in `STATE_DIR/folder/taken/`, so it is whole there
//! and the inbox is never missing. No path leads to it any more, so only those who already had it
//! open can still append. Its name, `SEQ.SENT.OWNER`, says whose it is (the session id, or `=NAME`
//! for a draft) and how many of its bytes are handed out; handing more out is again one rename.
//! It is kept, and read again, until nobody has it open for writing, also across a restart.
use super::files::{self, list, open, owner, remove, rename};
use anyhow::{Context, Result};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, OpenOptions},
    io::{self, Read, Seek, SeekFrom},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant, SystemTime},
};

/// A taken note while we wait for its writers.
struct Watch {
    len: u64,
    grew: Instant,
    first: Instant,
    /// Two looks found nobody writing, and with no path to it nobody new can.
    closed: bool,
    look: Instant,
    pause: Duration,
}

static WATCH: Mutex<Option<HashMap<u64, Watch>>> = Mutex::new(None);
static SEQ: AtomicU64 = AtomicU64::new(0);

fn at(state: &Path) -> PathBuf {
    state.join("folder").join("taken")
}

struct Taken {
    path: PathBuf,
    seq: u64,
    sent: u64,
    /// Handed out up to here, and not yet journaled.
    end: Option<u64>,
    owner: String,
}

/// A note taken from an inbox. `key` names its file and byte range for
/// `notes::submit_taken`; `handed` retires those bytes once that succeeded.
#[derive(Debug, PartialEq)]
pub struct Pickup {
    pub session_id: String,
    pub text: String,
    pub key: String,
}

fn all(state: &Path) -> Vec<Taken> {
    let mut all: Vec<Taken> = list(&at(state))
        .into_iter()
        .filter(|(_, m)| m.is_file())
        .filter_map(|(path, _)| {
            let name = path.file_name()?.to_str()?.to_owned();
            let mut part = name.splitn(3, '.');
            let seq = part.next()?.parse().ok()?;
            let range = part.next()?;
            let (sent, end) = match range.split_once('-') {
                Some((sent, end)) => (sent.parse().ok()?, Some(end.parse().ok()?)),
                None => (range.parse().ok()?, None),
            };
            Some(Taken {
                seq,
                sent,
                end,
                owner: part.next()?.to_owned(),
                path,
            })
        })
        .collect();
    all.sort_by_key(|n| n.seq);
    all
}

/// Move `dir`'s inbox to `taken/` for `owner`: swapped with an empty one, or, for a folder that
/// goes away, moved out whole.
pub(super) fn take(dir: &Path, state: &Path, owner: &str, swap: bool) -> io::Result<()> {
    let state = state.canonicalize()?;
    fs::create_dir_all(at(&state))?;
    let now = SystemTime::UNIX_EPOCH
        .elapsed()
        .unwrap_or_default()
        .as_micros() as u64;
    SEQ.fetch_max(now, Relaxed);
    let name = format!("{}.0.{owner}", SEQ.fetch_add(1, Relaxed) + 1);
    let note = at(&state).join(name);
    let inbox = dir.join("inbox");
    if !swap {
        return rename(&inbox, &note, libc::RENAME_EXCL);
    }
    open(&note, OpenOptions::new().write(true).create_new(true))?;
    rename(&note, &inbox, libc::RENAME_SWAP).inspect_err(|_| {
        let _ = remove(&note, false);
    })
}

/// Whether a taken note to `owner` still has text not handed out.
pub(super) fn taken_for(state: &Path, owner: &str) -> bool {
    let Ok(state) = state.canonicalize() else {
        return false;
    };
    all(&state)
        .iter()
        .any(|n| n.owner == owner && n.path.symlink_metadata().is_ok_and(|m| m.len() > n.sent))
}

/// Notes taken from inboxes, in the order they were written for each agent. One stays here,
/// handed out again with the same key on every call and after a restart, until `handed`
/// retires it, so the ledger journals it once and nothing is lost in between. A draft's note
/// comes as `session_id` `=NAME` once its settings are right (`files::draft`);
/// the caller starts it and gives it the name with `files::named`, and the folder then becomes
/// that agent's. A note is handed out once its writers closed it or paused for two seconds, and
/// only in whole lines while one still writes. The caller submits them in this order and
/// stops at an agent's first failure, so no note overtakes another.
pub fn taken(root: &Path, state: &Path) -> Result<Vec<Pickup>> {
    let (root, state) = (root.canonicalize()?, state.canonicalize()?);
    let agents = files::load(&state)?;
    for (dir, meta) in list(&root).into_iter().chain(list(&root.join("done"))) {
        let Some(mut who) = owner(&dir).filter(|o| meta.is_dir() && o != "link") else {
            continue;
        };
        let inbox = dir.join("inbox").symlink_metadata();
        if !inbox.is_ok_and(|m| m.is_file() && m.len() > 0) {
            continue;
        }
        if let Some(name) = who.strip_prefix('=') {
            match agents.find(name) {
                Some((sid, a)) if a.ended.is_none() => who = sid.to_owned(),
                _ if files::draft(&root, name).is_err() => continue,
                _ => {}
            }
        }
        if let Err(e) = take(&dir, &state, &who, true) {
            eprintln!("{}: {e}", dir.display());
        }
    }

    let mut watch = WATCH.lock().unwrap_or_else(|e| e.into_inner());
    let watch = watch.get_or_insert_with(HashMap::new);
    let notes = all(&state);
    watch.retain(|seq, _| notes.iter().any(|n| n.seq == *seq));
    let mut out = vec![];
    // An owner whose earlier note is not ready: a later one must not overtake it.
    let mut held = HashSet::new();
    for n in notes {
        if held.contains(&n.owner) {
            continue;
        }
        if let Some(end) = n.end {
            let mut f = open(&n.path, OpenOptions::new().read(true))?;
            f.seek(SeekFrom::Start(n.sent))?;
            let mut text = vec![];
            f.take(end - n.sent).read_to_end(&mut text)?;
            out.push(pickup(&n, end, &text));
            continue;
        }
        let now = Instant::now();
        let meta = n.path.symlink_metadata()?;
        let w = watch.entry(n.seq).or_insert(Watch {
            len: n.sent,
            grew: now,
            first: now,
            closed: false,
            look: now,
            pause: Duration::from_millis(500),
        });
        if !w.closed && now >= w.look {
            // Two looks: one can miss a process that is just being forked.
            let nobody =
                || crate::process_info::writers(meta.dev(), meta.ino()).is_ok_and(|p| p.is_empty());
            if nobody() && (std::thread::sleep(Duration::from_millis(30)), nobody()).1 {
                w.closed = true;
            } else {
                w.look = now + w.pause;
                w.pause = (w.pause * 2).min(Duration::from_secs(30));
            }
        }
        // After the look: once nobody can write, this size is final.
        let len = n.path.symlink_metadata()?.len();
        if len != w.len {
            (w.len, w.grew) = (len, now);
        }
        if len <= n.sent {
            if w.closed {
                remove(&n.path, false)?;
                watch.remove(&n.seq);
            }
            continue;
        }
        let quiet = w.grew.elapsed() > Duration::from_secs(2);
        if !(w.closed || quiet || w.first.elapsed() > Duration::from_secs(10)) {
            held.insert(n.owner);
            continue;
        }
        let mut f = open(&n.path, OpenOptions::new().read(true))?;
        f.seek(SeekFrom::Start(n.sent))?;
        let mut text = vec![];
        f.take(len - n.sent).read_to_end(&mut text)?;
        if !(w.closed || quiet) {
            // Somebody is in the middle of writing: only whole lines.
            let Some(last) = text.iter().rposition(|b| *b == b'\n') else {
                held.insert(n.owner);
                continue;
            };
            text.truncate(last + 1);
        }
        w.first = now;
        let end = n.sent + text.len() as u64;
        // Marked first: what is handed out is then the same bytes under the same key until
        // `handed`, also after a restart.
        let blank = text.iter().all(u8::is_ascii_whitespace);
        let range = match blank {
            true => end.to_string(),
            false => format!("{}-{end}", n.sent),
        };
        rename(
            &n.path,
            &n.path
                .with_file_name(format!("{}.{range}.{}", n.seq, n.owner)),
            0,
        )?;
        if !blank {
            out.push(pickup(&n, end, &text));
        }
    }
    Ok(out)
}

fn pickup(n: &Taken, end: u64, text: &[u8]) -> Pickup {
    Pickup {
        session_id: n.owner.clone(),
        text: String::from_utf8_lossy(text)
            .trim_end_matches('\n')
            .to_owned(),
        key: format!("{}.{}-{end}", n.seq, n.sent),
    }
}

/// The note `key` names is journaled: retire its bytes.
pub fn handed(state: &Path, key: &str) -> Result<()> {
    let state = state.canonicalize()?;
    let n = all(&state)
        .into_iter()
        .find(|n| {
            n.end
                .is_some_and(|end| format!("{}.{}-{end}", n.seq, n.sent) == key)
        })
        .with_context(|| format!("no taken note {key}"))?;
    let end = n.end.unwrap();
    let to = n
        .path
        .with_file_name(format!("{}.{end}.{}", n.seq, n.owner));
    Ok(rename(&n.path, &to, 0)?)
}
