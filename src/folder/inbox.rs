//! Piece 4: inbox pickup, once nobody holds the file open for writing.
// ponytail: stub until its piece lands; that piece deletes this line.
#![allow(unused_variables)]
use anyhow::Result;
use std::path::Path;

/// Notes taken from inboxes: `(session_id, text)`.
pub fn taken(root: &Path, state: &Path) -> Result<Vec<(String, String)>> {
    todo!()
}
