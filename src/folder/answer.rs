//! Piece 3: the answer to a note, read from the transcript after its saved offset.
// ponytail: stub until its piece lands; that piece deletes this line.
#![allow(unused_variables)]
use super::{Note, Outcome};
use crate::fleet::Session;
use anyhow::Result;
use std::{path::Path, time::Duration};

pub fn answer(
    state: &Path,
    rows: &[Session],
    note: &Note,
    timeout: Option<Duration>,
) -> Result<Outcome> {
    todo!()
}
