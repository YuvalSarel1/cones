//! Place a folder command by its process ancestry. A Codex shell belongs to a thread
//! running in the shared daemon, which need not have a client above the shell.
use super::{Caller, Delivery, Sender};
use crate::{codex, fleet::Session, harness, process_info};
use std::{collections::HashSet, path::Path, time::Instant};

pub fn caller(rows: &[Session]) -> Caller<'_> {
    identified(rows, None).unwrap_or_else(|| Caller::Other("a codex agent".into()))
}

/// A shell of a known daemon needs one unambiguous thread for commands that
/// attribute notes, exclude their caller or record a parent.
pub(super) fn identified(rows: &[Session], deadline: Option<Instant>) -> Option<Caller<'_>> {
    let homes: HashSet<_> = rows
        .iter()
        .filter(|s| s.harness == "codex" && s.kind.as_deref() == Some("daemon"))
        .filter_map(|s| codex::home_of(s.transcript_path.as_deref()?))
        .collect();
    let daemons: Vec<_> = homes
        .into_iter()
        .filter_map(|home| Some((codex::daemon_pid(home)?, home)))
        .collect();
    let mut child = std::process::id();
    let mut seen = HashSet::new();
    while let Some(pid) = process_info::parent(child).filter(|p| *p > 1 && seen.insert(*p)) {
        if let Some((_, home)) = daemons.iter().find(|(d, _)| *d == pid) {
            // An unplaced shell under a known daemon is never the user, even on a pty.
            let owner = codex::control::owner(home, child, deadline);
            return rows
                .iter()
                .find(|s| {
                    s.harness == "codex"
                        && owner.as_ref() == Some(&s.session_id)
                        && s.transcript_path.as_deref().and_then(codex::home_of) == Some(*home)
                })
                .map(Caller::Agent);
        }
        if let Some(row) = rows
            .iter()
            .find(|s| s.caller_pid() == Some(pid) && !s.state.left())
        {
            return Some(Caller::Agent(row));
        }
        // T3 owns a separate stdio app-server. Only a unique writer lock in
        // that process identifies a folder sender. Environment IDs alone cannot.
        if rows.iter().any(|s| {
            s.harness == "codex" && s.t3_identity.as_ref().is_some_and(|i| i.server == pid)
        }) {
            let home = codex::home(&crate::fleet::claude_dir().ok()?);
            let locks = codex::locks(&home, &[child]);
            let mut candidates = rows
                .iter()
                .filter(|s| s.is_t3() && s.harness == "codex" && locks.contains_key(s.native()));
            if let Some(row) = candidates.next() {
                return (locks.len() == 1 && candidates.next().is_none())
                    .then_some(Caller::Agent(row));
            }
        }
        child = pid;
    }
    // Redirection of stdin or stdout leaves a controlling terminal intact.
    if std::fs::File::open("/dev/tty").is_ok() {
        Some(Caller::User)
    } else {
        Some(Caller::Other("no agent above".into()))
    }
}

pub fn deliver_once(
    row: &Session,
    state: &Path,
    claude: &Path,
    text: &str,
    from: &Sender,
) -> Result<(), Delivery> {
    harness::message_from(
        row,
        &harness::home_of(row, claude),
        state,
        text,
        harness::Origin::Folder(from),
    )
    .map(|_| ())
}
