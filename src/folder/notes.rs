//! Piece 2: the note ledger under `STATE_DIR/folder/notes`.
// ponytail: stub until its piece lands; that piece deletes this line.
#![allow(unused_variables)]
use super::{Note, Sender};
use crate::fleet::Session;
use anyhow::Result;
use std::path::Path;

pub fn submit(
    state: &Path,
    claude: &Path,
    row: &Session,
    from: Sender,
    text: &str,
) -> Result<Note> {
    todo!()
}

/// At service start: every note left `queued` or `delivering`, settled.
pub fn recover(state: &Path, rows: &[Session]) -> Result<Vec<Note>> {
    todo!()
}

/// Every note to `session_id`, for `mail` and `wait`.
pub fn notes(state: &Path, session_id: &str) -> Result<Vec<Note>> {
    todo!()
}
