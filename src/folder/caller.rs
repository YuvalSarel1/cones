//! Piece 1: who called, and one delivery with the sender where the harness keeps it.
// ponytail: stub until its piece lands; that piece deletes this line.
#![allow(unused_variables)]
use super::{Caller, Delivery, Sender};
use crate::fleet::Session;
use std::path::Path;

pub fn caller(rows: &[Session]) -> Caller<'_> {
    todo!()
}

pub fn deliver_once(
    row: &Session,
    state: &Path,
    claude: &Path,
    text: &str,
    from: &Sender,
) -> Result<(), Delivery> {
    todo!()
}
