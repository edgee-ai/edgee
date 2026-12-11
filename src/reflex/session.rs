//! Reflex for one Claude Code session: the model, loaded in the background, and the turns it
//! has labelled. The session's proxy ([`super::proxy`]) shows it each Messages API request on
//! its way to the gateway; a request that starts a turn has its message labelled, with the
//! exchange before it when the model reads one.
//!
//! The Claude Code mod reads a turn's label on a Unix socket in a private folder: `POST
//! /v1/turn` with `{"text": ...}`, the message it saw start the turn, answers the label (`run`,
//! `answers`), 503 when Reflex could not label it (still loading, failed), or 404 when no
//! request started a turn with that message.
//!
//! The model labels a warm-up message once loaded, so the GPU has compiled its kernels before
//! the first real one; a turn that starts before then is not labelled. One message is labelled
//! at a time. Texts are never logged.

use std::convert::Infallible;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use anyhow::{bail, Result};
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::{Method, Request, Response, StatusCode};
use serde::Deserialize;
use serde_json::{json, Value};

use super::turns::{Pending, Prompt, Turns};
use super::{Ask, Bundle, Label};

/// The largest request body the mod's socket reads: a message, cut short anyway.
const MAX_BODY: usize = 1 << 20;

/// How long `/v1/turn` waits for its message's request, then for its label.
const TURN_WAIT: Duration = Duration::from_secs(60);

/// What Reflex reads on a message alone, and on the exchange before it.
const MESSAGE_QUESTIONS: [&str; 2] = ["capability", "task_type"];
const EXCHANGE_QUESTION: &str = "reaction_context";

/// What a session labels with: a loaded bundle, or a stand-in in tests.
pub trait Labeller: Send + Sync + 'static {
    fn run(&self) -> &str;
    fn questions(&self) -> Vec<String>;
    fn label(&self, ask: &Ask) -> Result<Label>;
}

impl Labeller for Bundle {
    fn run(&self) -> &str {
        &self.manifest.run
    }

    fn questions(&self) -> Vec<String> {
        self.manifest
            .questions
            .iter()
            .map(|q| q.name.clone())
            .collect()
    }

    fn label(&self, ask: &Ask) -> Result<Label> {
        Bundle::label(self, ask)
    }
}

/// A stand-in for Reflex with fixed rules, for trying a session end to end without a model
/// (`EDGEE_REFLEX_SIMULATE=1`, debug builds only): the tier from the message's length, the kind
/// of work from its words, and a follow-up's reaction from how it opens.
#[cfg(any(test, debug_assertions))]
pub struct Simulated;

#[cfg(any(test, debug_assertions))]
impl Labeller for Simulated {
    fn run(&self) -> &str {
        "simulated"
    }

    fn questions(&self) -> Vec<String> {
        ["capability", "task_type", EXCHANGE_QUESTION]
            .map(String::from)
            .to_vec()
    }

    fn label(&self, ask: &Ask) -> Result<Label> {
        use std::collections::BTreeMap;

        use super::Answer;

        let text = ask.text.to_lowercase();
        let words = text.split_whitespace().count();
        let tier = match words {
            0..=5 => "low",
            6..=19 => "medium",
            20..=59 => "high",
            _ => "max",
        };
        let has = |keys: &[&str]| keys.iter().any(|k| text.contains(k));
        let task = if has(&["fix", "bug", "error", "crash", "fails"]) {
            "debugging"
        } else if has(&["test"]) {
            "testing"
        } else if has(&["button", "css", "page", "style", "ui"]) {
            "frontend"
        } else if has(&["readme", "doc"]) {
            "documentation"
        } else if has(&["refactor", "rename", "clean"]) {
            "refactoring"
        } else if text.trim_end().ends_with('?') {
            "question"
        } else {
            "backend"
        };
        let choice = |value: &str| Answer::Choice {
            choice: value.to_string(),
            confidence: 0.8,
            probabilities: BTreeMap::from([(value.to_string(), 0.8)]),
        };
        let asked = |name: &str| ask.questions.is_none_or(|q| q.iter().any(|n| n == name));
        let mut answers = BTreeMap::new();
        if asked("capability") {
            answers.insert(
                "capability".to_string(),
                Answer::Capability {
                    score: words as f64 / 100.0,
                    tier: tier.to_string(),
                    confidence: 0.75,
                    probabilities: vec![],
                },
            );
        }
        if asked("task_type") {
            answers.insert("task_type".to_string(), choice(task));
        }
        if ask.has_exchange() && asked(EXCHANGE_QUESTION) {
            let reaction = if has(&["no", "wrong", "not what", "revert"]) {
                "correction"
            } else if has(&["thanks", "great", "perfect", "lgtm"]) {
                "approval"
            } else if text.trim_end().ends_with('?') {
                "question"
            } else {
                "refinement"
            };
            answers.insert(EXCHANGE_QUESTION.to_string(), choice(reaction));
        }
        Ok(Label {
            run: "simulated".to_string(),
            answers,
            ms: 0.0,
            tokens: words,
        })
    }
}

enum State {
    Loading,
    Ready(Arc<dyn Labeller>),
    Failed(String),
}

/// Reflex for a session: cheap to clone, every clone the same.
#[derive(Clone)]
pub struct Session {
    state: Arc<RwLock<State>>,
    /// One message at a time: the machine has one GPU.
    busy: Arc<Mutex<()>>,
    /// The turns the proxy saw start, and their labels.
    turns: Turns,
}

impl Default for Session {
    fn default() -> Self {
        Self {
            state: Arc::new(RwLock::new(State::Loading)),
            busy: Arc::new(Mutex::new(())),
            turns: Turns::default(),
        }
    }
}

impl Session {
    /// Loads the labeller on a blocking thread and warms it up; `on_done` hears how it went.
    /// A panic while loading fails the session like an error does, rather than leaving it
    /// loading for ever.
    pub fn load<L, F>(&self, load: F, on_done: impl FnOnce(&Result<String>) + Send + 'static)
    where
        L: Labeller,
        F: FnOnce() -> Result<L> + Send + 'static,
    {
        let state = self.state.clone();
        tokio::task::spawn_blocking(move || {
            let loaded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                load().and_then(|labeller| {
                    labeller.label(&Ask {
                        text: "Warm-up.",
                        ..Ask::default()
                    })?;
                    Ok(labeller)
                })
            }))
            .unwrap_or_else(|_| Err(anyhow::anyhow!("Reflex: the model crashed while loading")));
            let outcome = match loaded {
                Ok(labeller) => {
                    let run = labeller.run().to_string();
                    *state.write().unwrap() = State::Ready(Arc::new(labeller));
                    Ok(run)
                }
                Err(e) => {
                    *state.write().unwrap() = State::Failed(format!("{e:#}"));
                    Err(e)
                }
            };
            on_done(&outcome);
        });
    }

    /// A session whose labeller is already loaded: a stand-in for the model.
    #[cfg(any(test, debug_assertions))]
    pub(crate) fn ready(labeller: impl Labeller) -> Self {
        let session = Self::default();
        *session.state.write().unwrap() = State::Ready(Arc::new(labeller));
        session
    }

    /// A Messages API request on its way to the gateway: the label of the turn it starts, if
    /// it starts one. A new turn has Reflex label its message in the background, with the
    /// exchange before it when the model reads one; a resent request shares the first one's.
    pub fn observe(&self, body: &[u8]) -> Option<Pending> {
        let prompt = Prompt::from_request(body)?;
        let (label, sender) = self.turns.begin(prompt.clone());
        if let Some(sender) = sender {
            let session = self.clone();
            tokio::task::spawn_blocking(move || {
                let labelled = session.label(&prompt).map_err(|e| format!("{e:#}"));
                let _ = sender.send(Some(labelled));
            });
        }
        Some(label)
    }

    /// Serves the mod's reads of turn labels from `listener` until the task is dropped.
    #[cfg(unix)]
    pub async fn serve_unix(self, listener: tokio::net::UnixListener) {
        while let Ok((stream, _)) = listener.accept().await {
            let session = self.clone();
            tokio::spawn(async move {
                let service = hyper::service::service_fn(move |r| session.clone().handle(r));
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                    .await;
            });
        }
    }

    async fn handle(self, request: Request<Incoming>) -> Result<Response<Full<Bytes>>, Infallible> {
        #[derive(Deserialize)]
        struct Turn {
            text: String,
        }
        let (status, body) =
            if (request.method(), request.uri().path()) == (&Method::POST, "/v1/turn") {
                match Limited::new(request.into_body(), MAX_BODY).collect().await {
                    Ok(body) => match serde_json::from_slice::<Turn>(&body.to_bytes()) {
                        Ok(turn) => self.turn(&turn.text).await,
                        Err(_) => (
                            StatusCode::UNPROCESSABLE_ENTITY,
                            json!({"detail": "Expected {\"text\": ...}"}),
                        ),
                    },
                    Err(_) => (
                        StatusCode::PAYLOAD_TOO_LARGE,
                        json!({"detail": "Request too large"}),
                    ),
                }
            } else {
                (StatusCode::NOT_FOUND, json!({"detail": "Not Found"}))
            };
        Ok(Response::builder()
            .status(status)
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(body.to_string())))
            .expect("a valid response"))
    }

    async fn turn(&self, text: &str) -> (StatusCode, Value) {
        match self.turns.label(text, TURN_WAIT).await {
            Some(Ok(label)) => (
                StatusCode::OK,
                serde_json::to_value(label).unwrap_or(Value::Null),
            ),
            Some(Err(e)) => (StatusCode::SERVICE_UNAVAILABLE, json!({"detail": e})),
            None => (
                StatusCode::NOT_FOUND,
                json!({"detail": "No turn started with this message"}),
            ),
        }
    }

    /// Labels a turn's message: its difficulty and kind of work, and its reaction to the
    /// exchange before it when there is one and the model was trained on it.
    fn label(&self, prompt: &Prompt) -> Result<Label> {
        let labeller = match &*self.state.read().unwrap() {
            State::Ready(l) => l.clone(),
            State::Loading => bail!("Reflex is loading"),
            State::Failed(e) => bail!("{e}"),
        };
        let exchange = prompt.previous.is_some()
            && labeller.questions().iter().any(|q| q == EXCHANGE_QUESTION);
        let mut questions: Vec<String> = MESSAGE_QUESTIONS.map(String::from).to_vec();
        if exchange {
            questions.push(EXCHANGE_QUESTION.to_string());
        }
        let _one_at_a_time = self
            .busy
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        labeller.label(&Ask {
            text: &prompt.text,
            previous: prompt.previous.as_deref().filter(|_| exchange),
            reply: prompt.reply.as_deref().filter(|_| exchange),
            questions: Some(&questions),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::super::turns::wait;
    use super::super::Answer;
    use super::*;

    struct Fake;

    impl Labeller for Fake {
        fn run(&self) -> &str {
            "fake-run"
        }

        fn questions(&self) -> Vec<String> {
            vec![
                "capability".into(),
                "task_type".into(),
                "reaction_context".into(),
            ]
        }

        // Answers what was asked: by default the message's questions, and the reaction
        // when there is an exchange (it echoes the previous message as its choice).
        fn label(&self, ask: &Ask) -> Result<Label> {
            let text = ask.text;
            let wanted = |name: &str| match ask.questions {
                Some(asked) => asked.iter().any(|q| q == name),
                None => name != "reaction_context" || ask.has_exchange(),
            };
            let mut answers = BTreeMap::new();
            answers.insert(
                "capability".to_string(),
                Answer::Capability {
                    score: 0.1,
                    tier: if text.len() > 10 { "medium" } else { "low" }.into(),
                    confidence: 0.9,
                    probabilities: vec![0.7, 0.2, 0.1, 0.0],
                },
            );
            answers.insert(
                "task_type".to_string(),
                Answer::Choice {
                    choice: "debugging".into(),
                    confidence: 0.8,
                    probabilities: BTreeMap::new(),
                },
            );
            answers.insert(
                "reaction_context".to_string(),
                Answer::Choice {
                    choice: ask.previous.unwrap_or("none").into(),
                    confidence: 0.7,
                    probabilities: BTreeMap::new(),
                },
            );
            answers.retain(|name, _| wanted(name));
            Ok(Label {
                run: "fake-run".into(),
                answers,
                ms: 1.0,
                tokens: 3,
            })
        }
    }

    /// Fake, without the reaction: an older bundle.
    struct NoReaction;

    impl Labeller for NoReaction {
        fn run(&self) -> &str {
            "old-run"
        }

        fn questions(&self) -> Vec<String> {
            vec!["capability".into(), "task_type".into()]
        }

        fn label(&self, ask: &Ask) -> Result<Label> {
            Fake.label(ask)
        }
    }

    fn request(messages: Value) -> Vec<u8> {
        json!({"tools": [{"name": "Bash"}], "messages": messages})
            .to_string()
            .into_bytes()
    }

    fn follow_up() -> Vec<u8> {
        request(json!([
            {"role": "user", "content": "add a login page"},
            {"role": "assistant", "content": [{"type": "text", "text": "Done."}]},
            {"role": "user", "content": "bigger"}
        ]))
    }

    async fn labelled(session: &Session, body: &[u8]) -> Result<Label, String> {
        let pending = session.observe(body).unwrap();
        wait(pending, Duration::from_secs(5)).await.unwrap()
    }

    async fn label(session: &Session, body: &[u8]) -> Value {
        serde_json::to_value(labelled(session, body).await.unwrap()).unwrap()
    }

    #[tokio::test]
    async fn labels_a_turns_message_and_its_follow_ups_reaction() {
        let session = Session::ready(Fake);
        let first = label(
            &session,
            &request(json!([{"role": "user", "content": "add a login page"}])),
        )
        .await;
        assert_eq!(first["answers"]["capability"]["tier"], "medium");
        assert_eq!(first["answers"]["task_type"]["choice"], "debugging");
        assert!(first["answers"].get("reaction_context").is_none());

        let next = label(&session, &follow_up()).await;
        assert_eq!(next["answers"]["capability"]["tier"], "low");
        assert_eq!(
            next["answers"]["reaction_context"]["choice"],
            "add a login page"
        );
    }

    #[tokio::test]
    async fn tool_results_start_no_turn() {
        let session = Session::ready(Fake);
        let tool_results = request(json!([
            {"role": "user", "content": "go"},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "a"}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "a"}]}
        ]));
        assert!(session.observe(&tool_results).is_none());
    }

    #[tokio::test]
    async fn a_model_without_the_reaction_labels_the_message_alone() {
        let next = label(&Session::ready(NoReaction), &follow_up()).await;
        assert_eq!(next["answers"]["capability"]["tier"], "low");
        assert!(next["answers"].get("reaction_context").is_none());
    }

    #[tokio::test]
    async fn a_turn_before_the_model_is_ready_is_not_labelled() {
        let session = Session::default();
        assert!(labelled(&session, &follow_up())
            .await
            .unwrap_err()
            .contains("loading"));
    }

    #[tokio::test]
    async fn a_load_that_panics_fails_the_session_instead_of_loading_for_ever() {
        let session = Session::default();
        let (told, heard) = tokio::sync::oneshot::channel();
        session.load(
            || -> Result<Fake> { panic!("bad bundle") },
            move |outcome| {
                let _ = told.send(outcome.is_err());
            },
        );
        assert!(heard.await.unwrap(), "on_done hears the failure");
        assert!(labelled(&session, &follow_up())
            .await
            .unwrap_err()
            .contains("crashed while loading"));
    }

    #[tokio::test]
    async fn labels_once_loaded() {
        let session = Session::default();
        let (done, loaded) = tokio::sync::oneshot::channel();
        session.load(
            || Ok(Fake),
            move |outcome| {
                let _ = done.send(outcome.as_ref().ok().cloned());
            },
        );
        assert_eq!(loaded.await.unwrap().unwrap(), "fake-run");
        let next = label(&session, &follow_up()).await;
        assert_eq!(next["run"], "fake-run");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_mod_reads_a_turns_label_on_the_socket() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("reflex.sock");
        let session = Session::ready(Fake);
        tokio::spawn(
            session
                .clone()
                .serve_unix(tokio::net::UnixListener::bind(&socket).unwrap()),
        );
        session.observe(&follow_up());
        let ask = |body: &'static str| {
            let socket = socket.clone();
            async move {
                let mut stream = tokio::net::UnixStream::connect(&socket).await.unwrap();
                let request = format!(
                    "POST /v1/turn HTTP/1.1\r\nhost: reflex\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(request.as_bytes()).await.unwrap();
                let mut response = String::new();
                stream.read_to_string(&mut response).await.unwrap();
                response
            }
        };
        let response = ask(r#"{"text":"bigger"}"#).await;
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(
            response.contains(r#""choice":"add a login page""#),
            "{response}"
        );
        assert!(ask(r#"{"words":"bigger"}"#)
            .await
            .starts_with("HTTP/1.1 422"));
    }
}
