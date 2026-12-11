//! Reflex over HTTP on this machine: `GET /health`, and `POST /v1/label` with
//! `{"text": ..., "questions": [...]}`, plus
//! `"previous"` and `"reply"` (the developer's previous message and the agent's last reply)
//! for the questions that read the exchange, such as `reaction_context`.
//!
//! The model loads in the background, then labels a warm-up message so the GPU has compiled
//! its kernels before the first real one; until then `/health` and `/v1/label` answer 503. One
//! message is labelled at a time. Texts are never logged.
//!
//! It listens on a Unix socket: what `edgee launch claude --annotate` gives the Claude Code
//! mod, in a private folder, so nothing else on the machine reaches it. Its tests listen on
//! 127.0.0.1.

use std::convert::Infallible;
use std::sync::{Arc, Mutex, RwLock};

use anyhow::Result;
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::{Method, Request, Response, StatusCode};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncWrite};

use super::{Ask, Bundle, Label};

/// The largest request body read: a message is cut to a few thousand characters anyway.
const MAX_BODY: usize = 1 << 20;

/// What the server labels with: a loaded bundle, or a stand-in in tests.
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

enum State {
    Loading,
    Ready(Arc<dyn Labeller>),
    Failed(String),
}

/// A Reflex server: cheap to clone, every clone the same server.
#[derive(Clone)]
pub struct Server {
    state: Arc<RwLock<State>>,
    /// One message at a time: the machine has one GPU.
    busy: Arc<Mutex<()>>,
}

impl Default for Server {
    fn default() -> Self {
        Self {
            state: Arc::new(RwLock::new(State::Loading)),
            busy: Arc::new(Mutex::new(())),
        }
    }
}

impl Server {
    /// Loads the labeller on a blocking thread and warms it up; `on_done` hears how it went.
    /// A panic while loading fails the server like an error does, rather than leaving it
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

    #[cfg(test)]
    fn ready(labeller: impl Labeller) -> Self {
        let server = Self::default();
        *server.state.write().unwrap() = State::Ready(Arc::new(labeller));
        server
    }

    /// Serves connections from `listener` until the task is dropped: its tests' transport.
    #[cfg(test)]
    pub async fn serve_tcp(self, listener: tokio::net::TcpListener) {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(self.clone().connection(stream));
        }
    }

    #[cfg(unix)]
    pub async fn serve_unix(self, listener: tokio::net::UnixListener) {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(self.clone().connection(stream));
        }
    }

    async fn connection<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(self, stream: S) {
        let service = hyper::service::service_fn(move |request| self.clone().handle(request));
        let _ = hyper::server::conn::http1::Builder::new()
            .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
            .await;
    }

    async fn handle(self, request: Request<Incoming>) -> Result<Response<Full<Bytes>>, Infallible> {
        let (status, body) = match (request.method(), request.uri().path()) {
            (&Method::GET, "/health") => self.health(),
            (&Method::POST, "/v1/label") => {
                match Limited::new(request.into_body(), MAX_BODY).collect().await {
                    Ok(body) => self.label(&body.to_bytes()).await,
                    Err(_) => (
                        StatusCode::PAYLOAD_TOO_LARGE,
                        json!({"detail": "Request too large"}),
                    ),
                }
            }
            _ => (StatusCode::NOT_FOUND, json!({"detail": "Not Found"})),
        };
        Ok(Response::builder()
            .status(status)
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(body.to_string())))
            .expect("a valid response"))
    }

    fn health(&self) -> (StatusCode, Value) {
        match &*self.state.read().unwrap() {
            State::Ready(l) => (
                StatusCode::OK,
                json!({"ready": true, "run": l.run(), "questions": l.questions()}),
            ),
            State::Loading => (
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"ready": false, "loading": true}),
            ),
            State::Failed(error) => (
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"ready": false, "error": error}),
            ),
        }
    }

    async fn label(&self, body: &[u8]) -> (StatusCode, Value) {
        #[derive(Deserialize)]
        struct Request {
            text: String,
            questions: Option<Vec<String>>,
            previous: Option<String>,
            reply: Option<String>,
        }
        let labeller = match &*self.state.read().unwrap() {
            State::Ready(l) => l.clone(),
            State::Loading => {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    json!({"detail": "Reflex is loading"}),
                )
            }
            State::Failed(e) => return (StatusCode::SERVICE_UNAVAILABLE, json!({"detail": e})),
        };
        let Ok(ask) = serde_json::from_slice::<Request>(body) else {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({"detail": "Expected {\"text\": ..., \"questions\": [...]}"}),
            );
        };
        if ask.text.is_empty() {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({"detail": "text must not be empty"}),
            );
        }
        let known = labeller.questions();
        let unknown: Vec<_> = ask
            .questions
            .iter()
            .flatten()
            .filter(|q| !known.contains(q))
            .cloned()
            .collect();
        if !unknown.is_empty() {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({"detail": format!("{} was not trained on {}; it answers {}", labeller.run(), unknown.join(", "), known.join(", "))}),
            );
        }
        let busy = self.busy.clone();
        let labelled = tokio::task::spawn_blocking(move || {
            let _one_at_a_time = busy.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            // The labeller answers exactly the asked questions, or by default those on the
            // message and, when an exchange is given, those on the exchange.
            labeller.label(&Ask {
                text: &ask.text,
                previous: ask.previous.as_deref(),
                reply: ask.reply.as_deref(),
                questions: ask.questions.as_deref(),
            })
        })
        .await;
        match labelled {
            Ok(Ok(label)) => (
                StatusCode::OK,
                serde_json::to_value(label).unwrap_or(Value::Null),
            ),
            Ok(Err(e)) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"detail": format!("{e:#}")}),
            ),
            Err(_) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"detail": "Reflex stopped"}),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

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

    async fn serve(server: Server) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(server.serve_tcp(listener));
        address
    }

    async fn post(address: &str, body: Value) -> (u16, Value) {
        let response = reqwest::Client::new()
            .post(format!("{address}/v1/label"))
            .json(&body)
            .send()
            .await
            .unwrap();
        (response.status().as_u16(), response.json().await.unwrap())
    }

    #[tokio::test]
    async fn a_load_that_panics_fails_the_server_instead_of_loading_for_ever() {
        let server = Server::default();
        let (told, heard) = tokio::sync::oneshot::channel();
        server.load(
            || -> Result<Fake> { panic!("bad bundle") },
            move |outcome| {
                let _ = told.send(outcome.is_err());
            },
        );
        assert!(heard.await.unwrap(), "on_done hears the failure");
        let (status, health) = server.health();
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            health.to_string().contains("crashed while loading"),
            "{health}"
        );
    }

    #[tokio::test]
    async fn labels_a_message_over_http() {
        let address = serve(Server::ready(Fake)).await;
        let (status, label) = post(
            &address,
            json!({"text": "fix the flaky test", "questions": ["capability", "task_type"]}),
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(label["run"], "fake-run");
        assert_eq!(label["answers"]["capability"]["tier"], "medium");
        assert_eq!(label["answers"]["task_type"]["choice"], "debugging");
        let health: Value = reqwest::get(format!("{address}/health"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            health,
            json!({"ready": true, "run": "fake-run", "questions": ["capability", "task_type", "reaction_context"]})
        );
        // No exchange given: the reaction is not answered.
        assert!(label["answers"].get("reaction_context").is_none());
    }

    #[tokio::test]
    async fn answers_only_the_questions_asked() {
        let address = serve(Server::ready(Fake)).await;
        let (_, label) = post(&address, json!({"text": "hi", "questions": ["capability"]})).await;
        assert!(label["answers"].get("task_type").is_none());
        assert_eq!(label["answers"]["capability"]["tier"], "low");
    }

    #[tokio::test]
    async fn passes_the_exchange_to_the_questions_that_read_it() {
        let address = serve(Server::ready(Fake)).await;
        let (status, label) = post(
            &address,
            json!({"text": "now commit it", "previous": "add a test", "reply": "Done."}),
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(label["answers"]["reaction_context"]["choice"], "add a test");
        assert_eq!(label["answers"]["capability"]["tier"], "medium");
    }

    #[tokio::test]
    async fn refuses_what_it_cannot_answer() {
        let address = serve(Server::ready(Fake)).await;
        assert_eq!(
            post(&address, json!({"text": "hi", "questions": ["reaction"]}))
                .await
                .0,
            422
        );
        assert_eq!(post(&address, json!({"text": ""})).await.0, 422);
        assert_eq!(post(&address, json!({"words": "hi"})).await.0, 422);
        let missing = reqwest::get(format!("{address}/nothing")).await.unwrap();
        assert_eq!(missing.status().as_u16(), 404);
    }

    #[tokio::test]
    async fn answers_503_until_loaded_then_labels() {
        let server = Server::default();
        let address = serve(server.clone()).await;
        assert_eq!(post(&address, json!({"text": "hi"})).await.0, 503);
        let health = reqwest::get(format!("{address}/health")).await.unwrap();
        assert_eq!(health.status().as_u16(), 503);

        let (done, loaded) = std::sync::mpsc::channel();
        server.load(
            || Ok(Fake),
            move |outcome| {
                let _ = done.send(match outcome {
                    Ok(run) => Ok(run.clone()),
                    Err(e) => Err(e.to_string()),
                });
            },
        );
        let outcome = loaded
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert_eq!(outcome.unwrap(), "fake-run");
        assert_eq!(post(&address, json!({"text": "hi"})).await.0, 200);
    }

    #[tokio::test]
    async fn a_failed_load_says_why() {
        let server = Server::default();
        let address = serve(server.clone()).await;
        let (done, loaded) = std::sync::mpsc::channel();
        server.load(
            || -> Result<Fake> { anyhow::bail!("no model.safetensors") },
            move |outcome| {
                let _ = done.send(outcome.is_err());
            },
        );
        assert!(loaded
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap());
        let (status, body) = post(&address, json!({"text": "hi"})).await;
        assert_eq!(status, 503);
        assert!(body["detail"]
            .as_str()
            .unwrap()
            .contains("no model.safetensors"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn serves_over_a_unix_socket() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("reflex.sock");
        tokio::spawn(
            Server::ready(Fake).serve_unix(tokio::net::UnixListener::bind(&socket).unwrap()),
        );
        let mut stream = tokio::net::UnixStream::connect(&socket).await.unwrap();
        let body = r#"{"text":"hello"}"#;
        let request = format!(
            "POST /v1/label HTTP/1.1\r\nhost: reflex\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(response.contains(r#""tier":"low""#), "{response}");
    }
}
