//! The local proxy `edgee launch` puts between a coding agent and the Edgee gateway, and the
//! Reflex session behind it.
//!
//! - [`proxy`]: passes every request on to the gateway and streams the answer back; a request
//!   that starts a turn (Messages, Chat Completions, Responses or Gemini) carries Reflex's
//!   label in `x-edgee-reflex`.
//! - [`session`]: the labeller (behind [`session::Labeller`]) and the turns it labelled, served
//!   to the Claude Code mod on a Unix socket.
//! - [`turns`]: which requests start a turn, in each API agents speak, and their labels.
//! - [`daemon`]: one model for every session on the machine, served on a Unix socket, and
//!   [`daemon::Remote`], the labeller a session asks it with.
//! - [`model`]: a labeller, loading or loaded, labelling one message at a time.
//!
//! The model itself is not here: the CLI loads it and hands it over as a [`session::Labeller`].

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[cfg(unix)]
pub mod daemon;
pub mod model;
pub mod proxy;
// The mod socket is Unix only: elsewhere its handler goes unused.
#[cfg_attr(not(unix), allow(dead_code))]
pub mod session;
pub mod turns;

/// Optional question advertised by daemons that can score the Space's beta signal.
pub const DATA_SENSITIVITY: &str = "data_sensitivity";

/// Read in the launch or playground process. A daemon can serve sessions with different settings.
pub fn sensitivity_enabled() -> bool {
    std::env::var("REFLEX_SENSITIVITY").as_deref() != Ok("0")
}

/// What to label: a message and, after a turn, the exchange that led to it.
#[derive(Debug, Clone, Copy, Default)]
pub struct Ask<'a> {
    pub text: &'a str,
    /// The developer's previous message and the agent's last reply.
    pub previous: Option<&'a str>,
    pub reply: Option<&'a str>,
    /// The questions to answer. None: those on the message, and those on the exchange
    /// when there is one.
    pub questions: Option<&'a [String]>,
}

impl Ask<'_> {
    pub fn has_exchange(&self) -> bool {
        self.previous.is_some() || self.reply.is_some()
    }
}

/// One question's answer.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Answer {
    /// The capability: a 0..1 score, its tier, how likely the message needs at least that
    /// tier, and each level's probability.
    Capability {
        score: f64,
        tier: String,
        confidence: f64,
        probabilities: Vec<f64>,
    },
    /// Any other question: the likeliest value and each value's probability.
    Choice {
        choice: String,
        confidence: f64,
        probabilities: BTreeMap<String, f64>,
    },
}

/// A message's labels: one answer per question, and what the pass cost.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Label {
    pub run: String,
    pub answers: BTreeMap<String, Answer>,
    pub ms: f64,
    pub tokens: usize,
}
