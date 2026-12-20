//! Piece 5: `cones folder ...`. Each returns the exit code: 0 done, 1 could not be done,
// ponytail: stub until its piece lands; that piece deletes this line.
#![allow(unused_variables)]
//! 3 the folder is not installed, 124 `wait` ran out; clap's usage errors are 2.
use anyhow::Result;
use std::{path::Path, time::Duration};

/// What every folder command reads.
pub struct Env<'a> {
    pub state: &'a Path,
    pub claude: &'a Path,
    pub jobs: &'a Path,
}

pub fn install(env: &Env) -> Result<i32> {
    todo!()
}

pub fn uninstall(env: &Env) -> Result<i32> {
    todo!()
}

/// The LaunchAgent's process: publishes the files and drains inboxes until killed.
pub fn serve(env: &Env) -> Result<i32> {
    todo!()
}

/// `to` is `ID[,ID...]` or `all`.
pub fn send(env: &Env, to: &str, text: &str) -> Result<i32> {
    todo!()
}

pub fn wait(env: &Env, ids: &[String], timeout: Option<Duration>) -> Result<i32> {
    todo!()
}

pub struct Start<'a> {
    pub tool: Option<&'a str>,
    pub model: Option<&'a str>,
    pub name: Option<&'a str>,
    pub limits: &'a [String],
    /// `-a` rules: refused on this branch, as a usage error that names them.
    pub allow: &'a [String],
    pub dir: &'a Path,
    pub text: Option<&'a str>,
}

pub fn start(env: &Env, start: Start) -> Result<i32> {
    todo!()
}

pub fn stop(env: &Env, ids: &[String]) -> Result<i32> {
    todo!()
}

pub fn ask(env: &Env, id: &str, text: &str) -> Result<i32> {
    todo!()
}

pub fn fork(env: &Env, name: Option<&str>, id: &str, text: Option<&str>) -> Result<i32> {
    todo!()
}
