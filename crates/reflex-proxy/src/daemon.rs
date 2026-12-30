//! Reflex's daemon: one model, loaded once, for every session on this machine, and the
//! annotation page for all of them ([`crate::board`]).
//!
//! The CLI runs it in the background (`edgee reflex daemon`); each launch keeps its own proxy
//! (and, when annotating, a session socket), and labels its turns with [`Remote`], which asks
//! the daemon. It answers on a Unix socket in a folder only this user can open, over HTTP/1:
//!
//! - `GET /v1/status`: [`Status`], what it serves and whether it is ready.
//! - `GET /v1/page`: a new one-time link for `edgee reflex annotate`, or null without a page.
//! - `POST /v1/label` with `{"text", "previous", "reply", "questions"}`: the [`Label`], or 503
//!   with `{"detail"}` while the model loads or when it failed.
//! - `POST /v1/sessions` with `{"id", "page"}`: a session's lease, taken or renewed; answers
//!   [`Status`]. `page`, the session's socket, puts its turns on the annotation page.
//! - `POST /v1/shutdown`: stops it.
//!
//! Each session renews its lease every [`HEARTBEAT`]; a lease lapses after [`LEASE`]. [`Status`]
//! counts the sessions holding one, so a launch that wants another model, edgee or device knows
//! whether replacing the daemon would cut other sessions off. The daemon stops by itself once no
//! session holds a lease and nothing has asked it anything for its idle time. Texts are never
//! logged.

use std::collections::HashMap;
use std::convert::Infallible;
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::{Method, Request, Response, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::Notify;

use crate::board::{Board, Registered};
use crate::model::{Model, Readiness};
use crate::session::Labeller;
use crate::{Answer, Ask, Label};

/// Bump only for incompatible changes: clients replace a daemon on protocol mismatch
/// even while other sessions hold leases. The annotation page is an optional v1 capability.
pub const PROTOCOL: u32 = 1;

/// How often a session renews its lease.
pub const HEARTBEAT: Duration = Duration::from_secs(60);

/// How long a lease lasts without renewal: a few missed heartbeats (a sleeping laptop, a busy
/// machine) before the session counts as gone.
pub const LEASE: Duration = Duration::from_secs(3 * 60);

/// The largest request the daemon reads: a message and the exchange before it, cut short anyway.
const MAX_BODY: usize = 4 << 20;

/// How long a label may take, waiting for others' included.
const LABEL_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a status may take: the daemon answers it at once, loading or not.
const STATUS_TIMEOUT: Duration = Duration::from_secs(2);

/// What a daemon serves, set when it starts.
#[derive(Debug, Clone)]
pub struct About {
    /// The edgee version that runs it.
    pub edgee: String,
    /// The model's run name: its folder under the models directory.
    pub run: String,
    /// Where it runs: `GPU` or `CPU`.
    pub device: String,
    /// Where it was asked to run: `EDGEE_REFLEX_DEVICE` as it started (`auto`, `gpu`, `cpu`).
    pub setting: String,
}

/// The daemon's state, as `GET /v1/status` answers it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Status {
    pub protocol: u32,
    pub edgee: String,
    pub pid: u32,
    pub run: String,
    pub device: String,
    /// Where it was asked to run ([`About::setting`]); empty from a daemon before leases.
    #[serde(default)]
    pub setting: String,
    /// The sessions holding a lease.
    #[serde(default)]
    pub sessions: usize,
    /// `loading`, `ready` or `failed`.
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The questions the model answers; empty until it is ready.
    #[serde(default)]
    pub questions: Vec<String>,
    /// Whether the daemon serves the annotation page; false from a daemon predating it. The
    /// private link itself is never part of status or a lease renewal.
    #[serde(default)]
    pub annotation_page: bool,
}

impl Status {
    pub fn is_ready(&self) -> bool {
        self.state == "ready"
    }

    pub fn is_failed(&self) -> bool {
        self.state == "failed"
    }
}

/// [`Ask`], owned, as it travels to the daemon.
#[derive(Debug, Serialize, Deserialize)]
struct AskBody {
    text: String,
    #[serde(default)]
    previous: Option<String>,
    #[serde(default)]
    reply: Option<String>,
    #[serde(default)]
    questions: Option<Vec<String>>,
}

impl AskBody {
    fn from_ask(ask: &Ask) -> Self {
        Self {
            text: ask.text.to_string(),
            previous: ask.previous.map(String::from),
            reply: ask.reply.map(String::from),
            questions: ask.questions.map(<[String]>::to_vec),
        }
    }
}

#[derive(Clone)]
struct Daemon {
    model: Model,
    about: Arc<About>,
    last_seen: Arc<Mutex<Instant>>,
    /// Each session's lease.
    leases: Arc<Mutex<HashMap<String, Held>>>,
    stop: Arc<Notify>,
    /// The annotation page, which hands out the browser's one-time links. Never log one or
    /// include it in `Status`.
    board: Option<Board>,
}

/// A session's lease: when it lapses, and the socket its annotated turns are read on.
struct Held {
    until: Instant,
    page: Option<PathBuf>,
}

/// A session's lease request.
#[derive(Debug, Serialize, Deserialize)]
struct Lease {
    id: String,
    /// The session's socket, once it has an annotation page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    page: Option<PathBuf>,
}

/// Serves `model` on `listener` until asked to stop, or until no session holds a lease and
/// nothing has asked it anything for `idle`; and the annotation page, `board`, on its own
/// listener. The browser reading the page does not keep the daemon up: the sessions do.
pub async fn serve(
    model: Model,
    about: About,
    listener: tokio::net::UnixListener,
    idle: Duration,
    board: Option<(Board, tokio::net::TcpListener)>,
) {
    let mut daemon = Daemon {
        model,
        about: Arc::new(about),
        last_seen: Arc::new(Mutex::new(Instant::now())),
        leases: Arc::new(Mutex::new(HashMap::new())),
        stop: Arc::new(Notify::new()),
        board: None,
    };
    let board = board.map(|(board, listener)| {
        daemon.board = Some(board.clone());
        let leases = daemon.clone();
        tokio::spawn(board.serve(listener, move || leases.pages()))
    });
    daemon.serve(listener, idle).await;
    if let Some(board) = board {
        board.abort();
    }
}

impl Daemon {
    async fn serve(&self, listener: tokio::net::UnixListener, idle: Duration) {
        loop {
            let deadline = *self.last_seen.lock().unwrap() + idle;
            tokio::select! {
                stream = crate::accepted(|| listener.accept()) => {
                    let daemon = self.clone();
                    tokio::spawn(async move {
                        let service = hyper::service::service_fn(move |r| daemon.clone().handle(r));
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                            .await;
                    });
                }
                _ = self.stop.notified() => break,
                _ = tokio::time::sleep_until(deadline.into()) => {
                    if self.sessions() == 0 && self.last_seen.lock().unwrap().elapsed() >= idle {
                        break;
                    }
                    // Held by a session: look again once the lease could have lapsed.
                    if self.sessions() > 0 {
                        self.seen();
                    }
                }
            }
        }
    }

    fn seen(&self) {
        *self.last_seen.lock().unwrap() = Instant::now();
    }

    /// The sessions holding a lease, the lapsed ones dropped.
    fn sessions(&self) -> usize {
        let mut leases = self.leases.lock().unwrap();
        let now = Instant::now();
        leases.retain(|_, held| held.until > now);
        leases.len()
    }

    /// The sessions on the annotation page: their lease and socket, while the lease holds.
    fn pages(&self) -> Vec<Registered> {
        let now = Instant::now();
        let leases = self.leases.lock().unwrap();
        leases
            .iter()
            .filter(|(_, held)| held.until > now)
            .filter_map(|(id, held)| Some((id.clone(), held.page.clone()?)))
            .collect()
    }

    /// Renews lease `id`; `page`, when given, is where its annotated turns are read from then on.
    fn renew(&self, id: String, page: Option<PathBuf>) {
        let mut leases = self.leases.lock().unwrap();
        let until = Instant::now() + LEASE;
        let page = page.or_else(|| leases.get(&id).and_then(|held| held.page.clone()));
        leases.insert(id, Held { until, page });
    }

    async fn handle(self, request: Request<Incoming>) -> Result<Response<Full<Bytes>>, Infallible> {
        self.seen();
        let route = (request.method().clone(), request.uri().path().to_string());
        let (status, body) = match (&route.0, route.1.as_str()) {
            (&Method::GET, "/v1/status") => (StatusCode::OK, json!(self.status())),
            (&Method::GET, "/v1/page") => {
                (StatusCode::OK, json!(self.board.as_ref().map(Board::link)))
            }
            (&Method::POST, "/v1/label") => {
                match Limited::new(request.into_body(), MAX_BODY).collect().await {
                    Ok(body) => match serde_json::from_slice::<AskBody>(&body.to_bytes()) {
                        Ok(ask) => self.label(ask).await,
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
            }
            (&Method::POST, "/v1/sessions") => {
                match Limited::new(request.into_body(), MAX_BODY).collect().await {
                    Ok(body) => match serde_json::from_slice::<Lease>(&body.to_bytes()) {
                        Ok(lease) if !lease.id.is_empty() && lease.id.len() <= 128 => {
                            self.renew(lease.id, lease.page);
                            (StatusCode::OK, json!(self.status()))
                        }
                        _ => (
                            StatusCode::UNPROCESSABLE_ENTITY,
                            json!({"detail": "Expected {\"id\": ...}"}),
                        ),
                    },
                    Err(_) => (
                        StatusCode::PAYLOAD_TOO_LARGE,
                        json!({"detail": "Request too large"}),
                    ),
                }
            }
            (&Method::POST, "/v1/shutdown") => {
                self.stop.notify_one();
                (StatusCode::OK, json!({"detail": "Stopping"}))
            }
            _ => (StatusCode::NOT_FOUND, json!({"detail": "Not Found"})),
        };
        self.seen();
        Ok(Response::builder()
            .status(status)
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(body.to_string())))
            .expect("a valid response"))
    }

    fn status(&self) -> Status {
        let (state, error) = match self.model.readiness() {
            Readiness::Loading => ("loading", None),
            Readiness::Ready => ("ready", None),
            Readiness::Failed(e) => ("failed", Some(e)),
        };
        Status {
            protocol: PROTOCOL,
            edgee: self.about.edgee.clone(),
            pid: std::process::id(),
            run: self.about.run.clone(),
            device: self.about.device.clone(),
            setting: self.about.setting.clone(),
            sessions: self.sessions(),
            state: state.to_string(),
            error,
            questions: self.model.questions().unwrap_or_default(),
            annotation_page: self.board.is_some(),
        }
    }

    async fn label(&self, ask: AskBody) -> (StatusCode, Value) {
        let started = Instant::now();
        let exchange = ask.previous.is_some() || ask.reply.is_some();
        let model = self.model.clone();
        let labelled = tokio::task::spawn_blocking(move || {
            model.label(&Ask {
                text: &ask.text,
                previous: ask.previous.as_deref(),
                reply: ask.reply.as_deref(),
                questions: ask.questions.as_deref(),
            })
        })
        .await;
        let wall_ms = started.elapsed().as_secs_f64() * 1000.0;
        match labelled {
            Ok(Ok(label)) => {
                eprintln!("{}", format_label(&label, exchange, wall_ms));
                (
                    StatusCode::OK,
                    serde_json::to_value(label).unwrap_or(Value::Null),
                )
            }
            Ok(Err(e)) => {
                eprintln!("Reflex daemon: label 503 (wall {wall_ms:.0}ms): {e:#}");
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    json!({"detail": format!("{e:#}")}),
                )
            }
            Err(_) => {
                eprintln!("Reflex daemon: label 500 (wall {wall_ms:.0}ms): crashed");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({"detail": "Reflex crashed labelling the message"}),
                )
            }
        }
    }
}

/// One log line for a labelled request: costs and answers only, never message text.
fn format_label(label: &Label, exchange: bool, wall_ms: f64) -> String {
    let kind = if exchange { " [exchange]" } else { "" };
    let mut line = format!(
        "Reflex daemon: label {} tok in {:.0}ms (wall {wall_ms:.0}ms){kind}:",
        label.tokens, label.ms
    );
    for (name, answer) in &label.answers {
        match answer {
            Answer::Capability {
                tier,
                score,
                confidence,
                ..
            } => {
                let _ = write!(
                    line,
                    " {name}={tier}(score={score:.2}, conf={confidence:.2})"
                );
            }
            Answer::Choice {
                choice, confidence, ..
            } => {
                let _ = write!(line, " {name}={choice}({confidence:.2})");
            }
        }
    }
    line
}

fn client(socket: &Path, timeout: Duration) -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .unix_socket(socket.to_path_buf())
        .timeout(timeout)
        .build()?)
}

/// The status of the daemon on `socket`; an error when none answers.
pub async fn status(socket: &Path) -> Result<Status> {
    fetch_status(&client(socket, STATUS_TIMEOUT)?).await
}

async fn fetch_status(client: &reqwest::Client) -> Result<Status> {
    let response = client
        .get("http://reflex/v1/status")
        .timeout(STATUS_TIMEOUT)
        .send()
        .await?
        .error_for_status()?;
    Ok(response.json().await?)
}

/// A one-time browser link to the annotation page, over the user's private socket, never over
/// loopback HTTP.
pub async fn page_url(socket: &Path) -> Result<Option<String>> {
    let response = client(socket, STATUS_TIMEOUT)?
        .get("http://reflex/v1/page")
        .send()
        .await?;
    if response.status() == StatusCode::NOT_FOUND {
        // A daemon predating authenticated browser access.
        return Ok(None);
    }
    Ok(response.error_for_status()?.json().await?)
}

/// Takes or renews the lease of session `id` on the daemon on `socket`, its turns on the
/// annotation page when it gives its own socket, `page`: the daemon's status, this session
/// counted.
pub async fn renew(socket: &Path, id: &str, page: Option<&Path>) -> Result<Status> {
    let lease = Lease {
        id: id.to_string(),
        page: page.map(Path::to_path_buf),
    };
    let response = client(socket, STATUS_TIMEOUT)?
        .post("http://reflex/v1/sessions")
        .json(&lease)
        .send()
        .await?
        .error_for_status()?;
    Ok(response.json().await?)
}

/// Asks the daemon on `socket` to stop.
pub async fn shutdown(socket: &Path) -> Result<()> {
    client(socket, STATUS_TIMEOUT)?
        .post("http://reflex/v1/shutdown")
        .send()
        .await?
        .error_for_status()?;
    Ok(())
}

/// The daemon on a socket, as a session's labeller. Its calls block: the session makes them on
/// a blocking thread of the runtime it was made in.
pub struct Remote {
    client: reqwest::Client,
    run: String,
    /// Once the model is ready.
    questions: Mutex<Vec<String>>,
    runtime: tokio::runtime::Handle,
}

impl Remote {
    /// The daemon on `socket`, which answered `status`. Call it within a Tokio runtime.
    pub fn new(socket: &Path, status: &Status) -> Result<Self> {
        Ok(Self {
            client: client(socket, LABEL_TIMEOUT)?,
            run: status.run.clone(),
            questions: Mutex::new(status.questions.clone()),
            runtime: tokio::runtime::Handle::current(),
        })
    }
}

impl Labeller for Remote {
    fn run(&self) -> &str {
        &self.run
    }

    fn questions(&self) -> Vec<String> {
        let known = self.questions.lock().unwrap().clone();
        if !known.is_empty() {
            return known;
        }
        match self.runtime.block_on(fetch_status(&self.client)) {
            Ok(status) if !status.questions.is_empty() => {
                *self.questions.lock().unwrap() = status.questions.clone();
                status.questions
            }
            _ => Vec::new(),
        }
    }

    fn label(&self, ask: &Ask) -> Result<Label> {
        let body = AskBody::from_ask(ask);
        self.runtime.block_on(async {
            let response = self
                .client
                .post("http://reflex/v1/label")
                .json(&body)
                .send()
                .await
                .context("Reflex's daemon is not answering")?;
            let status = response.status();
            if status.is_success() {
                return Ok(response.json().await?);
            }
            let detail = response
                .json::<Value>()
                .await
                .ok()
                .and_then(|v| v["detail"].as_str().map(String::from))
                .unwrap_or_else(|| format!("Reflex's daemon answered {status}"));
            bail!("{detail}")
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Simulated;

    fn about() -> About {
        About {
            edgee: "0.0.0-test".into(),
            run: "simulated".into(),
            device: "CPU".into(),
            setting: "auto".into(),
        }
    }

    async fn daemon(model: Model, idle: Duration) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        tokio::spawn(serve(model, about(), listener, idle, None));
        (dir, socket)
    }

    #[tokio::test]
    async fn sessions_label_with_the_daemons_model() {
        let (_dir, socket) = daemon(Model::ready(Simulated), Duration::from_secs(60)).await;
        let status = status(&socket).await.unwrap();
        assert!(status.is_ready());
        assert_eq!(status.protocol, PROTOCOL);
        assert_eq!(status.run, "simulated");
        assert!(status.questions.contains(&"reaction_context".to_string()));

        let remote = Remote::new(&socket, &status).unwrap();
        let label = tokio::task::spawn_blocking(move || {
            remote.label(&Ask {
                text: "no, the button is wrong",
                previous: Some("fix the login page"),
                reply: Some("Done."),
                questions: None,
            })
        })
        .await
        .unwrap()
        .unwrap();
        let label = serde_json::to_value(label).unwrap();
        assert_eq!(label["answers"]["task_type"]["choice"], "frontend");
        assert_eq!(label["answers"]["reaction_context"]["choice"], "correction");
    }

    #[tokio::test]
    async fn a_loading_daemon_says_so() {
        let (_dir, socket) = daemon(Model::default(), Duration::from_secs(60)).await;
        let status = status(&socket).await.unwrap();
        assert_eq!(status.state, "loading");
        assert!(status.questions.is_empty());
        let remote = Remote::new(&socket, &status).unwrap();
        let error = tokio::task::spawn_blocking(move || {
            assert!(remote.questions().is_empty());
            remote.label(&Ask {
                text: "hi",
                ..Ask::default()
            })
        })
        .await
        .unwrap()
        .unwrap_err();
        assert!(format!("{error}").contains("loading"), "{error}");
    }

    #[tokio::test]
    async fn sessions_hold_leases_and_keep_it_up_past_its_idle_time() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let served = tokio::spawn(serve(
            Model::ready(Simulated),
            about(),
            listener,
            Duration::from_millis(200),
            None,
        ));
        let first = renew(&socket, "a", None).await.unwrap();
        assert_eq!(first.sessions, 1);
        assert_eq!(first.setting, "auto");
        assert_eq!(renew(&socket, "b", None).await.unwrap().sessions, 2);
        assert_eq!(
            renew(&socket, "a", None).await.unwrap().sessions,
            2,
            "a renewal is no new session"
        );
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(!served.is_finished(), "leased sessions keep it up");
        assert_eq!(status(&socket).await.unwrap().sessions, 2);
        served.abort();
    }

    #[tokio::test]
    async fn it_serves_the_page_for_the_sessions_that_registered_their_socket() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let page = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", page.local_addr().unwrap());
        let board = Board::new(&origin);
        let model = Model::ready(Simulated);
        let served = tokio::spawn(serve(model, about(), listener, LEASE, Some((board, page))));
        assert!(status(&socket).await.unwrap().annotation_page);
        let link = page_url(&socket).await.unwrap().unwrap();
        let (url, code) = link.split_once("/#").unwrap();
        assert_eq!(url, origin);
        let redeem = || {
            reqwest::Client::new()
                .post(format!("{url}/token"))
                .header("origin", url)
                .json(&json!({"code": code}))
                .send()
        };
        // The link's code is no credential: it is spent once for the token.
        let spent = redeem().await.unwrap();
        assert_eq!(spent.status(), 200);
        let token = spent.json::<Value>().await.unwrap()["token"]
            .as_str()
            .unwrap()
            .to_string();
        assert_ne!(token, code);
        assert_eq!(redeem().await.unwrap().status(), 401, "once only");
        let read = || {
            reqwest::Client::new()
                .get(format!("{url}/state"))
                .bearer_auth(&token)
                .send()
        };
        // Session a has a page, its turn on it; b does not.
        let api = crate::page::Api {
            url: "http://127.0.0.1:1".parse().unwrap(),
            client: reqwest::Client::new(),
        };
        let page = crate::page::Page::new(api, "Claude Code");
        let session = crate::session::Session::ready(Simulated).with_page(page);
        session
            .observe(
                crate::turns::Api::Messages,
                br#"{"tools":[{"name":"Bash"}],"messages":[{"role":"user","content":"fix it"}]}"#,
                false,
                None,
            )
            .unwrap();
        let mine = dir.path().join("session.sock");
        tokio::spawn(session.serve_unix(tokio::net::UnixListener::bind(&mine).unwrap()));
        renew(&socket, "a", Some(&mine)).await.unwrap();
        renew(&socket, "b", None).await.unwrap();
        // A renewal that does not name the socket keeps it.
        renew(&socket, "a", None).await.unwrap();
        let shown: Value = read().await.unwrap().json().await.unwrap();
        let ids: Vec<_> = shown["turns"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["id"].clone())
            .collect();
        assert_eq!(ids, [json!("a:turn-0")]);
        // Its socket gone, the session is left out: the page still answers.
        std::fs::remove_file(&mine).unwrap();
        let shown: Value = read().await.unwrap().json().await.unwrap();
        assert_eq!(shown["turns"], json!([]));
        served.abort();
    }

    #[tokio::test]
    async fn it_stops_when_asked_and_when_idle() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let served = tokio::spawn(serve(
            Model::ready(Simulated),
            about(),
            listener,
            Duration::from_secs(60),
            None,
        ));
        shutdown(&socket).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), served)
            .await
            .expect("stopped when asked")
            .unwrap();

        let socket = dir.path().join("idle.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let idle = tokio::spawn(serve(
            Model::ready(Simulated),
            about(),
            listener,
            Duration::from_millis(200),
            None,
        ));
        tokio::time::timeout(Duration::from_secs(5), idle)
            .await
            .expect("stopped when idle")
            .unwrap();
    }
}
