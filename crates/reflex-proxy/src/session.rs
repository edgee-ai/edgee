//! Reflex for one Claude Code session: the model, loaded in the background, and the turns it
//! has labelled. The session's proxy ([`crate::proxy`]) shows it each Messages API request on
//! its way to the gateway; a request that starts a turn has its message labelled, with the
//! exchange before it when the model reads one.
//!
//! The Claude Code mod reads a turn's label on a Unix socket in a private folder: `POST
//! /v1/turn` with `{"text", "turnId"}`, the message it saw start the turn and its own id for it,
//! claims that turn ([`crate::turns::Turns::claim`]) and answers its label (`run`, `answers`),
//! 503 when Reflex could not label it (still loading, failed), or 404 when no request started a
//! turn with that message. `POST /v1/turn/request` with `{"turnId"}` answers `{"requestId"}`,
//! the gateway's id for the usage row of the turn's first request, once the gateway answered.
//! `POST /v1/annotate` with `{"on"}` follows `/edgee annotate on|off`: off, the proxy stops
//! marking the session annotated ([`Session::annotating`]), and stops labelling its turns
//! unless the organization runs Reflex for the session ([`Session::labels`]). `POST /v1/page`
//! keeps the annotation page and the mod in step ([`Page::sync`]), 404 without a page.
//!
//! Reflex's daemon serves the annotation page ([`crate::board`]) and reads the session's part of
//! it on the same socket: `GET /v1/page/state` (`?visible=1|0`: whether the page is in view)
//! answers its turns, and `POST /v1/page/answer` with `{"turnId", "field", "value"}` saves an
//! answer given on it, 404 without a page.
//!
//! The labeller is a model loaded in this process ([`Session::load`]) or Reflex's daemon, which
//! serves one model to every session ([`crate::daemon`]); a turn that starts before it is ready
//! is not labelled. Texts are never logged.

use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::Result;
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::{Method, Request, Response, StatusCode};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::model::Model;
use crate::page::{self, Page};
use crate::turns::{Api, Pending, Prompt, RequestId, Turns};
use crate::{Ask, Label};

/// The largest request body the mod's socket reads: a message, cut short anyway.
const MAX_BODY: usize = 1 << 20;

/// How long `/v1/turn` waits for its message's request, then for its label.
const TURN_WAIT: Duration = Duration::from_secs(60);

fn reply(status: StatusCode, body: Value) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(body.to_string())))
        .expect("a valid response")
}

/// What Reflex reads on a message alone, and on the exchange before it.
const MESSAGE_QUESTIONS: [&str; 2] = ["capability", "task_type"];
const EXCHANGE_QUESTION: &str = "reaction_context";

/// What a session labels with: the CLI's loaded Reflex bundle, Reflex's daemon
/// ([`crate::daemon::Remote`]), or a stand-in in tests.
pub trait Labeller: Send + Sync + 'static {
    fn run(&self) -> &str;
    fn questions(&self) -> Vec<String>;
    fn label(&self, ask: &Ask) -> Result<Label>;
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

        use crate::Answer;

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

/// Reflex for a session: cheap to clone, every clone the same.
#[derive(Clone)]
pub struct Session {
    /// What labels its turns: the model, loading or loaded.
    model: Model,
    /// The turns the proxy saw start, and their labels.
    turns: Turns,
    /// Whether the developer annotates: `/edgee annotate on|off` in the mod switches it.
    annotating: Arc<AtomicBool>,
    /// Whether the organization runs Reflex for this session ([`Session::labelling_always`]):
    /// its turns are labelled whether the developer annotates or not.
    always: bool,
    /// The annotation page, once the launch opened it.
    page: Arc<OnceLock<Page>>,
}

impl Default for Session {
    fn default() -> Self {
        Self {
            model: Model::default(),
            turns: Turns::default(),
            annotating: Arc::new(AtomicBool::new(true)),
            always: false,
            page: Arc::default(),
        }
    }
}

impl Session {
    /// Loads the labeller on a blocking thread and warms it up; `on_done` hears how it went
    /// ([`Model::load`]).
    pub fn load<L, F>(&self, load: F, on_done: impl FnOnce(&Result<String>) + Send + 'static)
    where
        L: Labeller,
        F: FnOnce() -> Result<L> + Send + 'static,
    {
        self.model.load(load, on_done);
    }

    /// A session whose labeller is already loaded: Reflex's daemon, or a stand-in for the
    /// model.
    pub fn ready(labeller: impl Labeller) -> Self {
        Self {
            model: Model::ready(labeller),
            ..Self::default()
        }
    }

    /// A session without Reflex (no model installed, or it is off), `why`: its turns are still
    /// claimed and their request ids kept, but none is labelled.
    pub fn without_model(why: &str) -> Self {
        Self {
            model: Model::failed(why),
            ..Self::default()
        }
    }

    /// The same session, its turns labelled whether the developer annotates or not: the
    /// organization runs Reflex for this session.
    pub fn labelling_always(self) -> Self {
        Self {
            always: true,
            ..self
        }
    }

    /// The same session, annotated from the start or not (`on`).
    pub fn annotated(self, on: bool) -> Self {
        self.set_annotating(on);
        self
    }

    /// Whether the developer annotates this session's turns. Off, the proxy does not tell the
    /// gateway the session is annotated, and labels a turn only when the organization runs
    /// Reflex for the session ([`Session::labels`]).
    pub fn annotating(&self) -> bool {
        self.annotating.load(Ordering::Relaxed)
    }

    /// Whether the proxy labels this session's turns: the organization runs Reflex on every
    /// session, or the developer annotates.
    pub fn labels(&self) -> bool {
        self.always || self.annotating()
    }

    pub fn set_annotating(&self, on: bool) {
        self.annotating.store(on, Ordering::Relaxed);
    }

    /// Serves `page` for this session; its address.
    pub fn open_page(&self, page: Page) -> String {
        self.page.get_or_init(|| page).url()
    }

    /// The session's turns as the annotation page draws them, `visible` or not when it says;
    /// None without a page.
    pub(crate) fn page_state(&self, visible: Option<bool>) -> Option<Value> {
        let page = self.page.get()?;
        Some(page.view(&self.turns, self.annotating(), visible))
    }

    /// Takes an answer given on the annotation page; None without a page.
    pub(crate) async fn page_answer(&self, body: &[u8]) -> Option<(StatusCode, Value)> {
        let page = self.page.get()?;
        Some(page.give(body, &self.turns, self.annotating()).await)
    }

    /// Exchanges answers between the mod and the page; None without a page.
    pub(crate) fn sync_page(&self, sync: page::Sync) -> Option<Value> {
        Some(self.page.get()?.sync(sync))
    }

    #[cfg(test)]
    pub(crate) async fn claim(&self, turn_id: &str, text: &str) {
        self.turn(text, Some(turn_id)).await;
    }

    /// A model request in `api` on its way to the gateway: the label of the turn it starts, if
    /// it starts one. A new turn has Reflex label its message in the background, with the
    /// exchange before it when the model reads one; a resent request shares the first one's.
    /// Without a mod, the annotation page lists the turn, unless a `subagent` started it.
    pub fn observe(&self, api: Api, body: &[u8], subagent: bool) -> Option<(Pending, RequestId)> {
        let prompt = Prompt::from_api(api, body)?;
        let page = self.page.get().filter(|_| !subagent);
        let turn_id = page.and_then(Page::next_turn);
        let begun = self.turns.begin_as(prompt.clone(), turn_id.clone());
        if let Some(sender) = begun.sender {
            if let (Some(page), Some(turn_id)) = (page, turn_id) {
                page.started(turn_id, &prompt, &self.turns);
            }
            let session = self.clone();
            tokio::task::spawn_blocking(move || {
                let labelled = session.label(&prompt).map_err(|e| format!("{e:#}"));
                let _ = sender.send(Some(labelled));
            });
        }
        Some((begun.label, begun.request))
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
            #[serde(default, rename = "turnId")]
            turn_id: Option<String>,
        }
        #[derive(Deserialize)]
        struct TurnRequest {
            #[serde(rename = "turnId")]
            turn_id: String,
        }
        #[derive(Deserialize)]
        struct Annotate {
            on: bool,
        }
        let route = (request.method().clone(), request.uri().path().to_string());
        let no_page = || {
            reply(
                StatusCode::NOT_FOUND,
                json!({"detail": "This session has no annotation page"}),
            )
        };
        // Reflex's daemon, for the annotation page it serves.
        if route == (Method::GET, "/v1/page/state".to_string()) {
            let visible = match request.uri().query() {
                Some("visible=1") => Some(true),
                Some("visible=0") => Some(false),
                _ => None,
            };
            return Ok(match self.page_state(visible) {
                Some(state) => reply(StatusCode::OK, state),
                None => no_page(),
            });
        }
        let body = match (&route.0, route.1.as_str()) {
            (
                &Method::POST,
                "/v1/turn" | "/v1/turn/request" | "/v1/annotate" | "/v1/page" | "/v1/page/answer",
            ) => Limited::new(request.into_body(), MAX_BODY).collect().await,
            _ => return Ok(reply(StatusCode::NOT_FOUND, json!({"detail": "Not Found"}))),
        };
        let Ok(body) = body.map(|b| b.to_bytes()) else {
            return Ok(reply(
                StatusCode::PAYLOAD_TOO_LARGE,
                json!({"detail": "Request too large"}),
            ));
        };
        let (status, body) = if route.1 == "/v1/annotate" {
            match serde_json::from_slice::<Annotate>(&body) {
                Ok(annotate) => {
                    self.set_annotating(annotate.on);
                    (StatusCode::OK, json!({"on": annotate.on}))
                }
                Err(_) => (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    json!({"detail": "Expected {\"on\": true|false}"}),
                ),
            }
        } else if route.1 == "/v1/page/answer" {
            match self.page_answer(&body).await {
                Some(answered) => answered,
                None => return Ok(no_page()),
            }
        } else if route.1 == "/v1/page" {
            match serde_json::from_slice(&body).map(|sync| self.sync_page(sync)) {
                Ok(Some(answer)) => (StatusCode::OK, answer),
                Ok(None) => (
                    StatusCode::NOT_FOUND,
                    json!({"detail": "This session has no annotation page"}),
                ),
                Err(_) => (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    json!({"detail": "Expected {\"turns\": [...]}"}),
                ),
            }
        } else if route.1 == "/v1/turn" {
            match serde_json::from_slice::<Turn>(&body) {
                Ok(turn) => self.turn(&turn.text, turn.turn_id.as_deref()).await,
                Err(_) => (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    json!({"detail": "Expected {\"text\": ..., \"turnId\": ...}"}),
                ),
            }
        } else {
            match serde_json::from_slice::<TurnRequest>(&body) {
                Ok(turn) => match self.turns.request_id(&turn.turn_id, TURN_WAIT).await {
                    Some(id) => (StatusCode::OK, json!({"requestId": id})),
                    None => (
                        StatusCode::NOT_FOUND,
                        json!({"detail": "No request id for this turn"}),
                    ),
                },
                Err(_) => (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    json!({"detail": "Expected {\"turnId\": ...}"}),
                ),
            }
        };
        Ok(reply(status, body))
    }

    /// The label of the mod's turn: claimed by its id ([`Turns::claim`]), or for a mod that
    /// sends none, the newest turn with its text.
    async fn turn(&self, text: &str, turn_id: Option<&str>) -> (StatusCode, Value) {
        let labelled = match turn_id {
            Some(id) => match self.turns.claim(id, text, TURN_WAIT).await {
                Some((label, _)) => crate::turns::wait(label, TURN_WAIT).await,
                None => None,
            },
            None => self.turns.label(text, TURN_WAIT).await,
        };
        match labelled {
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
        let exchange = prompt.previous.is_some()
            && self
                .model
                .questions()?
                .iter()
                .any(|q| q == EXCHANGE_QUESTION);
        let mut questions: Vec<String> = MESSAGE_QUESTIONS.map(String::from).to_vec();
        if exchange {
            questions.push(EXCHANGE_QUESTION.to_string());
        }
        self.model.label(&Ask {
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

    use super::*;
    use crate::turns::wait;
    use crate::Answer;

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
        let (pending, _) = session.observe(Api::Messages, body, false).unwrap();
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
    async fn a_session_without_a_model_claims_turns_but_labels_none() {
        let session = Session::without_model("No Reflex model installed");
        assert!(labelled(&session, &follow_up())
            .await
            .unwrap_err()
            .contains("No Reflex model installed"));
    }

    #[tokio::test]
    async fn tool_results_start_no_turn() {
        let session = Session::ready(Fake);
        let tool_results = request(json!([
            {"role": "user", "content": "go"},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "a"}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "a"}]}
        ]));
        assert!(session
            .observe(Api::Messages, &tool_results, false)
            .is_none());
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
        session.observe(Api::Messages, &follow_up(), false);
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
