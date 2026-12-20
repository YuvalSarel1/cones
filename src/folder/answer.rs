//! Piece 3: the answer to a note, read from the transcript after its saved offset.
// ponytail: stub until its piece lands; that piece deletes this line.
#![allow(unused_variables)]
use super::{Note, Outcome, command::Env};
use anyhow::Result;
use std::time::Duration;

pub fn answer(env: &Env, note: &Note, timeout: Option<Duration>) -> Result<Outcome> {
    todo!()
}
