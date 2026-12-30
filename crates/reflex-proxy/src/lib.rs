//! The local proxy `edgee launch` puts between a coding agent and the Edgee gateway, and the
//! Reflex session behind it.
//!
//! - [`proxy`]: passes every request on to the gateway and streams the answer back; a request
//!   that starts a turn (Messages, Chat Completions, Responses or Gemini) carries Reflex's
//!   label in `x-edgee-reflex`.
//! - [`session`]: the labeller (behind [`session::Labeller`]) and the optional annotation
//!   page, served to the daemon over a Unix socket.
//! - [`turns`]: which requests start a turn, in each API agents speak, and their labels.
//! - [`page`]: a session's turns on the annotation page, and the answers given to them.
//! - [`board`]: the annotation page, served by Reflex's daemon to the developer's browser for
//!   every session on the machine.
//! - [`daemon`]: one model for every session on the machine, served on a Unix socket, and
//!   [`daemon::Remote`], the labeller a session asks it with.
//! - [`model`]: a labeller, loading or loaded, labelling one message at a time.
//!
//! The model itself is not here: the CLI loads it and hands it over as a [`session::Labeller`].

use std::collections::BTreeMap;

use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::{Response, StatusCode};
use serde::{Deserialize, Serialize};

#[cfg(unix)]
pub mod board;
#[cfg(unix)]
pub mod daemon;
pub mod model;
pub mod page;
pub mod proxy;
// The session socket is Unix only: elsewhere its handler goes unused.
#[cfg_attr(not(unix), allow(dead_code))]
pub mod session;
pub mod turns;

/// `value` as a header or the API takes a name: letters, digits, `.`, `_`, `-`, at most 80.
fn clean(value: &str) -> String {
    value
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .take(80)
        .collect()
}

/// The next connection `accept` takes. Accepting fails only for that connection, or until
/// descriptors free up: a server waits and tries again instead of ending.
async fn accepted<S, A, F>(mut accept: impl FnMut() -> F) -> S
where
    F: std::future::Future<Output = std::io::Result<(S, A)>>,
{
    loop {
        match accept().await {
            Ok((stream, _)) => return stream,
            Err(_) => tokio::time::sleep(std::time::Duration::from_millis(100)).await,
        }
    }
}

/// A request's whole body, unless it is longer than `max`.
async fn limited(body: Incoming, max: usize) -> Option<Bytes> {
    Some(Limited::new(body, max).collect().await.ok()?.to_bytes())
}

/// A JSON response on a private socket: the daemon's or a session's.
#[cfg_attr(not(unix), allow(dead_code))]
fn json_reply(status: StatusCode, body: &serde_json::Value) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header(hyper::header::CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(body.to_string())))
        .expect("a valid response")
}

/// A client for the HTTP server on the Unix socket `socket`: the daemon's or a session's.
#[cfg(unix)]
fn unix_client(
    socket: &std::path::Path,
    timeout: std::time::Duration,
) -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .unix_socket(socket.to_path_buf())
        // A replaced daemon can still be serving connections to the old socket.
        .pool_max_idle_per_host(0)
        .timeout(timeout)
        .build()
}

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
