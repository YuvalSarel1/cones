//! The agents folder: agentsfs' SPEC.md published by cones as plain files under `~/agents`, and
//! the commands that need an identity, an answer or a wait. Nothing is mounted. See
//! docs/folder.md.

use serde::{Deserialize, Serialize};
use std::time::{Duration, SystemTime};

pub mod answer;
pub mod caller;
pub mod command;
pub mod files;
pub mod inbox;
pub mod notes;
mod peer;

pub use answer::answer;
pub use caller::{caller, deliver_once};
pub use files::publish;
pub use inbox::taken;
pub use notes::{notes, recover, submit};

/// Poll disposable folders more often without changing command deadlines.
fn poll(interval: Duration) -> Duration {
    if cfg!(debug_assertions) && std::env::var_os("CONES_TEST_FAST").is_some() {
        interval / 5
    } else {
        interval
    }
}

/// An agent's folder number: its process id, or 100000 and up for one with no process.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Number(pub u32);

/// Who ran a folder command, placed from the real parent chain, never from what it says.
#[derive(Debug)]
pub enum Caller<'a> {
    Agent(&'a crate::fleet::Session),
    User,
    /// Neither, with why: "no agent above" for a caller with no agent and no terminal.
    Other(String),
}

/// One note to one agent, from `send` or an `inbox`, journaled before it is delivered.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Note {
    pub id: u64,
    /// The recipient's session id.
    pub to: String,
    pub from: Sender,
    pub text: String,
    pub at: SystemTime,
    pub phase: Phase,
    /// Sent, and the recipient holds it until its user approves it.
    #[serde(default)]
    pub held: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Sender {
    User,
    Agent {
        number: u32,
        session_id: String,
        harness: String,
    },
    Other(String),
}

/// Each phase is written before the next step is taken; see the design's §3.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Phase {
    Queued,
    /// `offset` is the recipient's transcript length when delivery began.
    Delivering {
        offset: u64,
    },
    Sent {
        offset: u64,
    },
    Unsent {
        why: String,
    },
}

/// How the turn that answers a note ended.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Outcome {
    Answer(String),
    Interrupted,
    Gone,
    NeedsYou(String),
    Failed(String),
    /// The transcript was cut or replaced after the note's offset: compaction, say.
    Unclear,
    /// The timeout passed first.
    RanOut,
}

/// A delivery that failed: `NotSent` left no byte with the harness and is safe to retry;
/// `Unclear` may have arrived.
#[derive(Debug)]
pub enum Delivery {
    NotSent(anyhow::Error),
    Unclear(anyhow::Error),
}
