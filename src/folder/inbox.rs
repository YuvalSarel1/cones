//! Piece 4: inbox pickup, once nobody holds the file open for writing.
// ponytail: stub until its piece lands; that piece deletes this line.
#![allow(unused_variables)]
use anyhow::Result;
use std::path::Path;

/// A note taken from an inbox. `key` names its file and byte range for
/// `notes::submit_taken`; `handed` retires those bytes once that succeeded.
#[derive(Debug, PartialEq)]
pub struct Pickup {
    pub session_id: String,
    pub text: String,
    pub key: String,
}

/// Notes taken from inboxes, handed out again under the same key until `handed`.
pub fn taken(root: &Path, state: &Path) -> Result<Vec<Pickup>> {
    todo!()
}

/// The note `key` names is journaled: retire its bytes.
pub fn handed(state: &Path, key: &str) -> Result<()> {
    todo!()
}
