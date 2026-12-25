//! Piece 4: inbox pickup, once nobody holds the file open for writing.
//!
//! A note in an `inbox` is the only copy until it is taken, and is taken by one rename: the inbox
//! is swapped with an empty file made first in `STATE_DIR/folder/taken/`, so it is whole there
//! and the inbox is never missing. No path leads to it any more, so only those who already had it
//! open can still append. Its name, `SEQ.SENT.OWNER`, says whose it is (the session id, or `=UUID.NAME`
//! for a draft) and how many of its bytes are handed out; handing more out is again one rename.
//! It is kept, and read again, until nobody has it open for writing, also across a restart.
use super::files::{self, list, open, owner, remove, rename};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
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

/// One launch per draft, even across a crash or reuse of its name. A missing
/// session means the harness may have started and we must not try again.
#[derive(Serialize, Deserialize)]
pub(super) struct Launch {
    key: String,
    pub text: String,
    pub session: Option<String>,
}

pub(super) fn draft_name(owner: &str) -> Option<&str> {
    let (id, name) = owner.strip_prefix('=')?.split_once('.')?;
    uuid::Uuid::parse_str(id).ok()?;
    files::fits(name).then_some(name)
}

fn journal(state: &Path, owner: &str) -> Result<PathBuf> {
    ensure!(draft_name(owner).is_some(), "invalid draft identity");
    Ok(state.canonicalize()?.join("folder/drafts").join(owner))
}

pub(super) fn launch(state: &Path, owner: &str) -> Result<Option<Launch>> {
    match open(&journal(state, owner)?, OpenOptions::new().read(true)) {
        Ok(file) => Ok(Some(serde_json::from_reader(file)?)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub(super) fn mark_launch(state: &Path, pickup: &Pickup, session: Option<&str>) -> Result<()> {
    let path = journal(state, &pickup.session_id)?;
    let dir = path.parent().unwrap();
    crate::private_dir(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(
        &mut tmp,
        &Launch {
            key: pickup.key.clone(),
            text: pickup.text.clone(),
            session: session.map(str::to_owned),
        },
    )?;
    tmp.as_file().sync_all()?;
    if session.is_none() {
        tmp.persist_noclobber(path.as_path())?;
    } else {
        tmp.persist(path.as_path())?;
    }
    fs::File::open(dir)?.sync_all()?;
    Ok(())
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
        return rename(&inbox, &note, files::EXCL);
    }
    open(&note, OpenOptions::new().write(true).create_new(true))?;
    if owner.starts_with('@') {
        files::mark(&note, files::FILE)?;
    }
    rename(&note, &inbox, files::SWAP).inspect_err(|_| {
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
/// comes as `session_id` `=UUID.NAME` once its settings are right (`files::draft`);
/// the caller starts it and gives it the name with `files::register`, and the folder then becomes
/// that agent's. A note is handed out once its writers closed it or paused for two seconds, and
/// only in whole lines while one still writes. The caller submits them in this order and
/// stops at an agent's first failure, so no note overtakes another.
pub fn taken(root: &Path, state: &Path) -> Result<Vec<Pickup>> {
    take_local_and_remote(root, state, &[])
}

pub(super) fn take_local_and_remote(
    root: &Path,
    state: &Path,
    hosts: &[crate::config::Host],
) -> Result<Vec<Pickup>> {
    let (root, state) = (root.canonicalize()?, state.canonicalize()?);
    for (dir, meta) in list(&root).into_iter().chain(list(&root.join("done"))) {
        let Some(who) = owner(&dir).filter(|o| meta.is_dir() && o != "link") else {
            continue;
        };
        if super::peer::is_host(&who)
            || draft_name(&who)
                .is_some_and(|name| hosts.iter().any(|h| h.name.eq_ignore_ascii_case(name)))
        {
            continue;
        }
        let inbox = dir.join("inbox").symlink_metadata();
        if !inbox.is_ok_and(|m| m.is_file() && m.len() > 0) {
            continue;
        }
        if let Some(name) = draft_name(&who) {
            match launch(&state, &who)? {
                // Launching, or may have launched: later text waits in the inbox, visible,
                // until the launch names its agent.
                Some(l) if l.session.is_none() => continue,
                None if files::draft(&root, name).is_err() => continue,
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
    for mut n in notes {
        if let Some(name) = draft_name(&n.owner) {
            if hosts.iter().any(|h| h.name.eq_ignore_ascii_case(name)) {
                continue;
            }
            if let Some(started) = launch(&state, &n.owner)? {
                let Some(session) = started.session else {
                    continue;
                };
                if n.end
                    .is_some_and(|end| started.key == format!("{}.{}-{end}", n.seq, n.sent))
                {
                    handed(&state, &started.key)?;
                    continue;
                }
                // This includes the empty inbox moved out when the draft became a link.
                let range = n
                    .end
                    .map_or_else(|| n.sent.to_string(), |end| format!("{}-{end}", n.sent));
                let to = n
                    .path
                    .with_file_name(format!("{}.{range}.{session}", n.seq));
                rename(&n.path, &to, files::EXCL)?;
                n.path = to;
                n.owner = session;
            } else if owner(&root.join(name)).as_ref() != Some(&n.owner) {
                continue;
            }
        }

        if held.contains(&n.owner) {
            continue;
        }
        // Only one range can be a draft's launch prompt in this pass.
        if n.owner.starts_with('=') {
            held.insert(n.owner.clone());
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
            let nobody = || match crate::process_info::writers(meta.dev(), meta.ino()) {
                Ok(pids) => pids.is_empty(),
                Err(_) => closed(&n).unwrap_or(false),
            };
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
        let quiet = w.grew.elapsed() > super::poll(Duration::from_secs(2));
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

/// Some same-user processes permanently deny vnode inspection. Ask the kernel
/// about this inode instead. Probe a second link so a last append racing close
/// is still there when we read the final length. A crash leaves the link to retry.
#[cfg(target_os = "macos")]
fn closed(n: &Taken) -> io::Result<bool> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    const AT_NODELETEBUSY: i32 = 0x4000;
    const AT_SYMLINK_NOFOLLOW_ANY: i32 = 0x800;
    let link = n.path.with_file_name(format!(".probe-{}", n.seq));
    if let Err(e) = fs::hard_link(&n.path, &link) {
        if e.kind() != io::ErrorKind::AlreadyExists {
            return Err(e);
        }
        let (a, b) = (n.path.symlink_metadata()?, link.symlink_metadata()?);
        if (a.dev(), a.ino()) != (b.dev(), b.ino()) {
            return Ok(false);
        }
    }
    let name = CString::new(link.as_os_str().as_bytes())?;
    let flags = AT_NODELETEBUSY | AT_SYMLINK_NOFOLLOW_ANY;
    if unsafe { libc::unlinkat(libc::AT_FDCWD, name.as_ptr(), flags) } == 0 {
        return Ok(true);
    }
    remove(&link, false)?;
    Ok(false)
}

#[cfg(not(target_os = "macos"))]
fn closed(_: &Taken) -> io::Result<bool> {
    Ok(false)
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
