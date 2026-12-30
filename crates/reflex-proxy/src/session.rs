//! Reflex for one coding agent session. The proxy ([`crate::proxy`]) shows it each model
//! request on its way to the gateway. Reflex labels a new turn's message, with the exchange
//! before it when the model reads one.
//!
//! When the session has an annotation page, Reflex's daemon ([`crate::board`]) reads its
//! turns over a private Unix socket (`GET /v1/page/state`) and hands it answers from the
//! developer's browser (`POST /v1/page/answer`).
//!
//! The labeller is a model loaded in this process ([`Session::load`]) or Reflex's daemon, which
//! serves one model to every session ([`crate::daemon`]); a turn that starts before it is ready
//! is not labelled. Texts are never logged.

use std::convert::Infallible;
use std::sync::Arc;

use anyhow::Result;
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::{Method, Request, Response, StatusCode};
use serde_json::{json, Value};

use crate::model::Model;
use crate::page::Page;
use crate::turns::{Api, Pending, Prompt, RequestId, Turns};
use crate::{Ask, Label};

/// Largest answer accepted over the session socket.
const MAX_BODY: usize = 1 << 20;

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
#[derive(Clone, Default)]
pub struct Session {
    /// What labels its turns: the model, loading or loaded.
    model: Model,
    /// The turns the proxy saw start, and their labels.
    turns: Turns,
    /// Shared by the gateway proxy and the session's Unix socket handler.
    page: Option<Arc<Page>>,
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
            turns: Turns::default(),
            page: None,
        }
    }

    /// Attach the annotation page before serving the session.
    pub fn with_page(mut self, page: Page) -> Self {
        self.page = Some(Arc::new(page));
        self
    }

    /// Only sessions with a browser annotation page are marked at the gateway.
    pub fn annotating(&self) -> bool {
        self.page.is_some()
    }

    /// A model request in `api` on its way to the gateway: the label of the turn it starts, if
    /// it starts one. A new turn has Reflex label its message in the background, with the
    /// exchange before it when the model reads one; a resent request shares the first one's.
    /// Only the developer's turns appear on the annotation page.
    pub fn observe(
        &self,
        api: Api,
        body: &[u8],
        subagent: bool,
        conversation: Option<&str>,
    ) -> Option<(Pending, RequestId)> {
        let prompt = Arc::new(Prompt::from_api(api, body, conversation)?);
        let begun = self.turns.begin(prompt.clone(), subagent);
        if let Some(sender) = begun.sender {
            if let Some(page) = self
                .page
                .as_ref()
                .filter(|_| !subagent && prompt.by_developer)
            {
                page.started(prompt.clone(), begun.label.clone(), begun.request.clone());
            }
            let model = self.model.clone();
            tokio::task::spawn_blocking(move || {
                let labelled = Self::label(&model, &prompt).map_err(|e| format!("{e:#}"));
                let _ = sender.send(Some(labelled));
            });
        }
        Some((begun.label, begun.request))
    }

    /// Serves the annotation page's reads and answers until the task is dropped.
    #[cfg(unix)]
    pub async fn serve_unix(self, listener: tokio::net::UnixListener) {
        loop {
            let stream = crate::accepted(|| listener.accept()).await;
            let page = self.page.clone();
            tokio::spawn(async move {
                let service = hyper::service::service_fn(move |r| Self::handle(page.clone(), r));
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                    .await;
            });
        }
    }

    async fn handle(
        page: Option<Arc<Page>>,
        request: Request<Incoming>,
    ) -> Result<Response<Full<Bytes>>, Infallible> {
        let Some(page) = page else {
            return Ok(reply(
                StatusCode::NOT_FOUND,
                json!({"detail": "This session has no annotation page"}),
            ));
        };
        let (parts, body) = request.into_parts();
        let (status, body) = match (parts.method, parts.uri.path()) {
            (Method::GET, "/v1/page/state") => (StatusCode::OK, page.view()),
            (Method::POST, "/v1/page/answer") => {
                let Ok(body) = Limited::new(body, MAX_BODY).collect().await else {
                    return Ok(reply(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        json!({"detail": "Request too large"}),
                    ));
                };
                page.give(&body.to_bytes()).await
            }
            _ => (StatusCode::NOT_FOUND, json!({"detail": "Not Found"})),
        };
        Ok(reply(status, body))
    }

    /// Labels a turn's message: its difficulty and kind of work, and its reaction to the
    /// exchange before it when there is one and the model was trained on it.
    fn label(model: &Model, prompt: &Prompt) -> Result<Label> {
        let exchange =
            prompt.previous.is_some() && model.questions()?.iter().any(|q| q == EXCHANGE_QUESTION);
        let mut questions: Vec<String> = MESSAGE_QUESTIONS.map(String::from).to_vec();
        if exchange {
            questions.push(EXCHANGE_QUESTION.to_string());
        }
        model.label(&Ask {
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
    use std::time::Duration;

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
        let (pending, _) = session.observe(Api::Messages, body, false, None).unwrap();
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
        assert!(session
            .observe(Api::Messages, &tool_results, false, None)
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
}
