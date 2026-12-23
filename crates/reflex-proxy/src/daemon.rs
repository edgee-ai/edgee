//! Reflex's daemon: one proxy and one model for every session `edgee launch` starts on this
//! machine.
//!
//! The CLI runs it in the background (`edgee reflex daemon`). It serves two things:
//!
//! - One port on 127.0.0.1, the proxy between agents and the gateway ([`crate::proxy`]). Each
//!   session has its own path on it, `/<session id>`, taken off before the request goes on.
//! - A Unix socket in a folder only this user can open, over HTTP/1, for launches:
//!   - `GET /v1/status`: [`Status`], what it serves and whether the model is ready.
//!   - `POST /v1/sessions` with a [`Registration`]: opens the session, or renews its lease;
//!     answers [`Status`].
//!   - `POST /v1/shutdown`: stops it.
//!
//! The daemon starts without a model and loads the one the first session wants ([`Wanted`]). A
//! session that wants another shares it while other sessions label with it, and has it switched
//! in place once they are gone: the proxy never stops for it.
//!
//! Each session registers again every [`HEARTBEAT`], and as soon as the daemon goes away
//! ([`gone`]): a registration holds all a new daemon needs to serve the session where the last
//! one left it. A lease lapses after [`LEASE`] without registration or request. The daemon stops
//! by itself once no session holds a lease and nothing has asked it anything for its idle time.
//! Texts are never logged.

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
use tokio::io::AsyncReadExt;
use tokio::sync::Notify;

use crate::model::{Model, Readiness};
use crate::proxy::{self, Proxy};
use crate::session::{Labeller, Session};
use crate::{Answer, Ask, Label};

/// The protocol this build speaks. It names the daemon's socket and lock, so an edgee that
/// speaks another runs its own daemon beside this one instead of taking its sessions down.
pub const PROTOCOL: u32 = 2;

/// How often a session renews its lease.
pub const HEARTBEAT: Duration = Duration::from_secs(60);

/// How long a lease lasts without renewal: a few missed heartbeats (a sleeping laptop, a busy
/// machine) before the session counts as gone.
pub const LEASE: Duration = Duration::from_secs(3 * 60);

/// The largest request the daemon's socket reads: a registration.
const MAX_BODY: usize = 1 << 20;

/// How long an answer on the daemon's socket may take.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);

/// How long to wait when a connection cannot be accepted (too many open files) to try again.
const ACCEPT_RETRY: Duration = Duration::from_millis(50);

/// The model a session wants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Wanted {
    /// Its folder, an absolute path.
    pub bundle: PathBuf,
    /// Its run name.
    pub run: String,
    /// Where to run it: `EDGEE_REFLEX_DEVICE` as the launch has it (`auto`, `gpu`, `cpu`).
    pub setting: String,
}

/// A session, as its launch describes it: the same at each renewal.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Registration {
    /// The session's path on the proxy: random, so only its agent knows it.
    pub id: String,
    /// Where its requests go.
    pub gateway: String,
    /// Where to serve the Claude Code mod: a socket to create in a private folder of the
    /// launch's, which removes it.
    pub socket: PathBuf,
    /// The developer annotates from the start. What they set later is kept beside the socket.
    pub annotating: bool,
    /// The organization runs Reflex for this session: its turns are labelled whatever the
    /// developer annotates.
    pub always: bool,
    /// The model to label with, or why there is none.
    pub model: Result<Wanted, String>,
}

/// Loads the wanted model into the given one ([`Model::load`]), and says where it runs: `GPU`
/// or `CPU`.
pub type Loader = Arc<dyn Fn(&Model, &Wanted) -> Result<String> + Send + Sync>;

/// The daemon's state, as `GET /v1/status` answers it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Status {
    /// The edgee version that runs it.
    pub edgee: String,
    pub pid: u32,
    /// The proxy's port on 127.0.0.1.
    pub port: u16,
    /// The model's run name; empty until a session wants one.
    pub run: String,
    /// Where the model runs: `GPU` or `CPU`.
    pub device: String,
    /// Where it was asked to run ([`Wanted::setting`]).
    pub setting: String,
    /// The sessions holding a lease.
    pub sessions: usize,
    /// The model's: `none`, `loading`, `ready` or `failed`.
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Status {
    pub fn is_ready(&self) -> bool {
        self.state == "ready"
    }

    /// Where the agent of session `id` sends its requests, without a trailing slash.
    pub fn base_url(&self, id: &str) -> String {
        format!("http://127.0.0.1:{}/{id}", self.port)
    }
}

/// A session the daemon serves.
struct Hosted {
    proxy: Proxy,
    /// When its lease lapses.
    until: Instant,
    /// Whether it labels with the daemon's model.
    labels: bool,
    /// What serves its mod socket.
    socket: tokio::task::JoinHandle<()>,
}

impl Drop for Hosted {
    fn drop(&mut self) {
        self.socket.abort();
    }
}

/// The model loaded last: what was wanted, and where it runs.
#[derive(Default)]
struct Served {
    run: String,
    setting: String,
    device: String,
}

#[derive(Clone)]
struct Daemon {
    edgee: Arc<str>,
    port: u16,
    model: Model,
    served: Arc<Mutex<Served>>,
    loader: Loader,
    /// What every session's proxy reaches its gateway with.
    client: reqwest::Client,
    sessions: Arc<Mutex<HashMap<String, Hosted>>>,
    last_seen: Arc<Mutex<Instant>>,
    stop: Arc<Notify>,
}

/// Serves launches on `listener` and their agents on `proxy`, with the models `loader` loads,
/// until asked to stop, or until no session holds a lease and nothing has asked it anything for
/// `idle`. `edgee` is the version that runs it.
pub async fn serve(
    edgee: &str,
    loader: Loader,
    listener: tokio::net::UnixListener,
    proxy: tokio::net::TcpListener,
    idle: Duration,
) -> Result<()> {
    let daemon = Daemon {
        edgee: edgee.into(),
        port: proxy.local_addr()?.port(),
        model: Model::failed("No Reflex model loaded"),
        served: Arc::default(),
        loader,
        client: proxy::client()?,
        sessions: Arc::default(),
        last_seen: Arc::new(Mutex::new(Instant::now())),
        stop: Arc::new(Notify::new()),
    };
    loop {
        let deadline = *daemon.last_seen.lock().unwrap() + idle;
        tokio::select! {
            accepted = listener.accept() => {
                let Ok((stream, _)) = accepted else {
                    tokio::time::sleep(ACCEPT_RETRY).await;
                    continue;
                };
                let daemon = daemon.clone();
                tokio::spawn(async move {
                    let service = hyper::service::service_fn(move |r| daemon.clone().handle(r));
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                        .await;
                });
            }
            accepted = proxy.accept() => {
                let Ok((stream, _)) = accepted else {
                    tokio::time::sleep(ACCEPT_RETRY).await;
                    continue;
                };
                let daemon = daemon.clone();
                tokio::spawn(async move {
                    let service = hyper::service::service_fn(move |r| daemon.clone().forward(r));
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                        .await;
                });
            }
            _ = daemon.stop.notified() => break,
            _ = tokio::time::sleep_until(deadline.into()) => {
                // Held by a session: look again once the lease could have lapsed.
                if daemon.sessions() > 0 {
                    daemon.seen();
                } else if daemon.last_seen.lock().unwrap().elapsed() >= idle {
                    break;
                }
            }
        }
    }
    Ok(())
}

impl Daemon {
    fn seen(&self) {
        *self.last_seen.lock().unwrap() = Instant::now();
    }

    /// The sessions holding a lease, the lapsed ones dropped.
    fn sessions(&self) -> usize {
        let mut sessions = self.sessions.lock().unwrap();
        let now = Instant::now();
        sessions.retain(|_, session| session.until > now);
        sessions.len()
    }

    /// An agent's request, passed on by the proxy of the session its path names.
    async fn forward(
        self,
        request: Request<Incoming>,
    ) -> Result<Response<proxy::Body>, Infallible> {
        let path = request.uri().path_and_query().map_or("/", |p| p.as_str());
        let (id, path) = split(path);
        let proxy = self.sessions.lock().unwrap().get_mut(id).map(|session| {
            // An agent at work holds its session, whatever became of its launch's heartbeat.
            session.until = session.until.max(Instant::now() + LEASE);
            session.proxy.clone()
        });
        match proxy {
            Some(proxy) => proxy.forward_as(&path, request).await,
            // Agents try a 503 again: a daemon that just restarted hears of its sessions at once.
            None => Ok(proxy::error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Edgee's local proxy does not know this session. If this persists, start it again with `edgee launch`.",
            )),
        }
    }

    async fn handle(self, request: Request<Incoming>) -> Result<Response<Full<Bytes>>, Infallible> {
        self.seen();
        let route = (request.method().clone(), request.uri().path().to_string());
        let (status, body) = match (&route.0, route.1.as_str()) {
            (&Method::GET, "/v1/status") => (StatusCode::OK, json!(self.status())),
            (&Method::POST, "/v1/sessions") => {
                let body = Limited::new(request.into_body(), MAX_BODY).collect().await;
                let registration = body
                    .ok()
                    .and_then(|body| serde_json::from_slice::<Registration>(&body.to_bytes()).ok());
                match registration.filter(|r| is_id(&r.id)) {
                    Some(registration) => match self.register(registration) {
                        Ok(()) => (StatusCode::OK, json!(self.status())),
                        Err(e) => (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            json!({"detail": format!("{e:#}")}),
                        ),
                    },
                    None => (
                        StatusCode::UNPROCESSABLE_ENTITY,
                        json!({"detail": "Expected a session's registration"}),
                    ),
                }
            }
            (&Method::POST, "/v1/shutdown") => {
                self.stop.notify_one();
                (StatusCode::OK, json!({"detail": "Stopping"}))
            }
            _ => (StatusCode::NOT_FOUND, json!({"detail": "Not Found"})),
        };
        Ok(Response::builder()
            .status(status)
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(body.to_string())))
            .expect("a valid response"))
    }

    /// Opens the session, or renews its lease, and sees to the model it wants.
    fn register(&self, registration: Registration) -> Result<()> {
        self.sessions();
        let mut sessions = self.sessions.lock().unwrap();
        let until = Instant::now() + LEASE;
        let new = match sessions.get_mut(&registration.id) {
            Some(session) => {
                session.until = until;
                false
            }
            None => {
                let session = self.host(&registration, until)?;
                sessions.insert(registration.id.clone(), session);
                true
            }
        };
        if let Ok(wanted) = &registration.model {
            let others = sessions
                .iter()
                .any(|(id, session)| *id != registration.id && session.labels);
            self.want(wanted, new, others);
        }
        Ok(())
    }

    /// Starts serving a session.
    fn host(&self, registration: &Registration, until: Instant) -> Result<Hosted> {
        let session = match &registration.model {
            Ok(_) => Session::with_model(self.model.clone()),
            Err(why) => Session::without_model(why),
        };
        let session = session.annotated(registration.annotating);
        let session = if registration.always {
            session.labelling_always()
        } else {
            session
        };
        let session = session.keeping(registration.socket.with_extension("annotate"));
        // Left by the daemon that served the session before this one.
        let _ = std::fs::remove_file(&registration.socket);
        let listener = tokio::net::UnixListener::bind(&registration.socket)
            .with_context(|| format!("Listening on {}", registration.socket.display()))?;
        Ok(Hosted {
            proxy: Proxy::with_client(self.client.clone(), &registration.gateway, session.clone()),
            until,
            labels: registration.model.is_ok(),
            socket: tokio::spawn(session.serve_unix(listener)),
        })
    }

    /// Loads `wanted` unless it is served already, or `others` label with what is. A model that
    /// failed is tried again for each `new` session, not at each heartbeat.
    fn want(&self, wanted: &Wanted, new: bool, others: bool) {
        let mut served = self.served.lock().unwrap();
        let differs = served.run != wanted.run || served.setting != wanted.setting;
        let failed = matches!(self.model.readiness(), Readiness::Failed(_));
        if served.run.is_empty() || (new && failed) || (differs && !others) {
            let device = (self.loader)(&self.model, wanted).unwrap_or_else(|e| {
                self.model.fail(&format!("{e:#}"));
                String::new()
            });
            *served = Served {
                run: wanted.run.clone(),
                setting: wanted.setting.clone(),
                device,
            };
        }
    }

    fn status(&self) -> Status {
        let sessions = self.sessions();
        let served = self.served.lock().unwrap();
        let (state, error) = match self.model.readiness() {
            _ if served.run.is_empty() => ("none", None),
            Readiness::Loading => ("loading", None),
            Readiness::Ready => ("ready", None),
            Readiness::Failed(e) => ("failed", Some(e)),
        };
        Status {
            edgee: self.edgee.to_string(),
            pid: std::process::id(),
            port: self.port,
            run: served.run.clone(),
            device: served.device.clone(),
            setting: served.setting.clone(),
            sessions,
            state: state.to_string(),
            error,
        }
    }
}

/// Whether `id` can name a session: one segment of a path.
fn is_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// A request's path on the proxy as the session it names and the path for the gateway.
fn split(path: &str) -> (&str, String) {
    let path = path.strip_prefix('/').unwrap_or(path);
    let end = path.find(['/', '?']).unwrap_or(path.len());
    let (id, rest) = path.split_at(end);
    let slash = if rest.starts_with('/') { "" } else { "/" };
    (id, format!("{slash}{rest}"))
}

/// A labeller that logs what each label cost and answers.
pub struct Logged<L>(pub L);

impl<L: Labeller> Labeller for Logged<L> {
    fn run(&self) -> &str {
        self.0.run()
    }

    fn questions(&self) -> Vec<String> {
        self.0.questions()
    }

    fn label(&self, ask: &Ask) -> Result<Label> {
        let labelled = self.0.label(ask);
        match &labelled {
            Ok(label) => eprintln!("{}", format_label(label, ask.has_exchange())),
            Err(e) => eprintln!("Reflex daemon: not labelled: {e:#}"),
        }
        labelled
    }
}

/// One log line for a labelled request: costs and answers only, never message text.
fn format_label(label: &Label, exchange: bool) -> String {
    let kind = if exchange { " [exchange]" } else { "" };
    let mut line = format!(
        "Reflex daemon: label {} tok in {:.0}ms{kind}:",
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

fn client(socket: &Path) -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .unix_socket(socket.to_path_buf())
        .timeout(ANSWER_TIMEOUT)
        .build()?)
}

/// The status of the daemon on `socket`; an error when none answers.
pub async fn status(socket: &Path) -> Result<Status> {
    let response = client(socket)?
        .get("http://reflex/v1/status")
        .send()
        .await?
        .error_for_status()?;
    Ok(response.json().await?)
}

/// Opens a session on the daemon on `socket`, or renews its lease: the daemon's status, this
/// session counted.
pub async fn register(socket: &Path, registration: &Registration) -> Result<Status> {
    let response = client(socket)?
        .post("http://reflex/v1/sessions")
        .json(registration)
        .send()
        .await?;
    let status = response.status();
    if !status.is_success() {
        let detail = response.json::<Value>().await.unwrap_or_default();
        bail!(
            "Reflex's daemon answered {status}: {}",
            detail["detail"].as_str().unwrap_or("no detail")
        );
    }
    Ok(response.json().await?)
}

/// Asks the daemon on `socket` to stop.
pub async fn shutdown(socket: &Path) -> Result<()> {
    client(socket)?
        .post("http://reflex/v1/shutdown")
        .send()
        .await?
        .error_for_status()?;
    Ok(())
}

/// Returns when the daemon on `socket` goes away, or at once when there is none: it holds a
/// connection open, which ends with the daemon.
pub async fn gone(socket: &Path) {
    if let Ok(mut stream) = tokio::net::UnixStream::connect(socket).await {
        let _ = stream.read(&mut [0]).await;
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncWriteExt;

    use super::*;
    use crate::session::Simulated;

    /// A daemon in a folder, its models simulated; it records the runs it loads.
    struct Running {
        dir: tempfile::TempDir,
        loads: Arc<Mutex<Vec<String>>>,
        task: tokio::task::JoinHandle<Result<()>>,
    }

    impl Running {
        async fn start(idle: Duration) -> Self {
            Self::start_in(tempfile::tempdir().unwrap(), 0, idle).await
        }

        async fn start_in(dir: tempfile::TempDir, port: u16, idle: Duration) -> Self {
            let socket = dir.path().join("daemon.sock");
            let _ = std::fs::remove_file(&socket);
            let listener = tokio::net::UnixListener::bind(&socket).unwrap();
            let proxy = tokio::net::TcpListener::bind(("127.0.0.1", port))
                .await
                .unwrap();
            let loads = Arc::new(Mutex::new(Vec::new()));
            let seen = loads.clone();
            let loader: Loader = Arc::new(move |model, wanted| {
                seen.lock().unwrap().push(wanted.run.clone());
                if wanted.run == "broken" {
                    bail!("bad bundle");
                }
                model.load(|| Ok(Simulated), |_| {});
                Ok("CPU".into())
            });
            let task = tokio::spawn(serve("0.0.0-test", loader, listener, proxy, idle));
            Self { dir, loads, task }
        }

        fn socket(&self) -> PathBuf {
            self.dir.path().join("daemon.sock")
        }

        fn session(&self, id: &str, gateway: &str, run: Option<&str>) -> Registration {
            Registration {
                id: id.into(),
                gateway: gateway.into(),
                socket: self.dir.path().join(format!("{id}.sock")),
                annotating: false,
                always: true,
                model: run.ok_or("no model".to_string()).map(|run| Wanted {
                    bundle: run.into(),
                    run: run.into(),
                    setting: "auto".into(),
                }),
            }
        }

        async fn register(&self, registration: &Registration) -> Status {
            register(&self.socket(), registration).await.unwrap()
        }

        async fn ready(&self) {
            for _ in 0..200 {
                if status(&self.socket()).await.unwrap().is_ready() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("the model never got ready");
        }

        fn loads(&self) -> Vec<String> {
            self.loads.lock().unwrap().clone()
        }
    }

    const LONG: Duration = Duration::from_secs(60);

    /// A gateway that answers with its name, the path it got and Reflex's and the annotation's
    /// headers.
    async fn gateway(name: &'static str) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let service =
                        hyper::service::service_fn(move |r: Request<Incoming>| async move {
                            let header = |name: &str| {
                                r.headers()
                                    .get(name)
                                    .map(|v| v.to_str().unwrap().to_string())
                            };
                            let body = json!({
                                "gateway": name,
                                "path": r.uri().to_string(),
                                "reflex": header("x-edgee-reflex"),
                                "annotate": header("x-edgee-annotate"),
                            });
                            Ok::<_, Infallible>(Response::new(Full::new(Bytes::from(
                                body.to_string(),
                            ))))
                        });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        address
    }

    async fn send(base_url: &str) -> Value {
        let body = json!({"tools": [{"name": "Bash"}], "messages": [{"role": "user", "content": "fix the login page"}]});
        reqwest::Client::new()
            .post(format!("{base_url}/v1/messages?beta=true"))
            .json(&body)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    async fn annotate(socket: &Path, on: bool) {
        let body = json!({ "on": on }).to_string();
        let mut stream = tokio::net::UnixStream::connect(socket).await.unwrap();
        let request = format!(
            "POST /v1/annotate HTTP/1.1\r\nhost: reflex\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    }

    #[test]
    fn a_path_names_its_session_then_the_gateways_path() {
        assert_eq!(
            split("/a-1/v1/messages?x=/y"),
            ("a-1", "/v1/messages?x=/y".into())
        );
        assert_eq!(split("/a-1"), ("a-1", "/".into()));
        assert_eq!(split("/a-1?x=1"), ("a-1", "/?x=1".into()));
        assert_eq!(split("/"), ("", "/".into()));
        assert!(is_id("a-1") && !is_id("") && !is_id("a/b") && !is_id("a?b"));
    }

    #[tokio::test]
    async fn one_port_serves_every_session_to_its_own_gateway() {
        let daemon = Running::start(LONG).await;
        let first = daemon.session("a", &gateway("one").await, Some("run-1"));
        let second = daemon.session("b", &gateway("two").await, None);
        let status = daemon.register(&first).await;
        assert_eq!(daemon.register(&second).await.port, status.port);
        daemon.ready().await;

        let one = send(&status.base_url("a")).await;
        assert_eq!(one["gateway"], "one");
        assert_eq!(one["path"], "/v1/messages?beta=true");
        assert!(
            one["reflex"].as_str().unwrap().contains("task=debugging"),
            "{one}"
        );
        let two = send(&status.base_url("b")).await;
        assert_eq!(two["gateway"], "two");
        assert_eq!(two["reflex"], Value::Null, "it wants no model");

        let unknown = reqwest::get(status.base_url("c")).await.unwrap();
        assert_eq!(unknown.status(), 503);
    }

    #[tokio::test]
    async fn annotation_is_each_sessions_own_and_outlives_the_daemon() {
        let daemon = Running::start(LONG).await;
        let gateway = gateway("one").await;
        let mut first = daemon.session("a", &gateway, None);
        first.annotating = true;
        let mut second = daemon.session("b", &gateway, None);
        second.annotating = true;
        let status = daemon.register(&first).await;
        daemon.register(&second).await;
        annotate(&first.socket, false).await;
        daemon.register(&first).await;
        assert_eq!(send(&status.base_url("a")).await["annotate"], Value::Null);
        assert_eq!(send(&status.base_url("b")).await["annotate"], "1");

        // The daemon goes; its sessions hear of it, and register with the next on the same port.
        let socket = daemon.socket();
        let gone = tokio::spawn(async move { gone(&socket).await });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!gone.is_finished());
        shutdown(&daemon.socket()).await.unwrap();
        let Running { dir, task, .. } = daemon;
        task.await.unwrap().unwrap();
        // In life the daemon's process ends, and its connections with it.
        gone.abort();

        let daemon = Running::start_in(dir, status.port, LONG).await;
        daemon.register(&first).await;
        daemon.register(&second).await;
        assert_eq!(send(&status.base_url("a")).await["annotate"], Value::Null);
        assert_eq!(send(&status.base_url("b")).await["annotate"], "1");
    }

    #[tokio::test]
    async fn a_model_is_switched_only_once_no_other_session_labels_with_it() {
        let daemon = Running::start(LONG).await;
        let none = daemon.session("n", "http://127.0.0.1:1", None);
        assert_eq!(daemon.register(&none).await.state, "none");
        assert!(daemon.loads().is_empty(), "nobody wants a model yet");

        let first = daemon.session("a", "http://127.0.0.1:1", Some("run-1"));
        assert_eq!(daemon.register(&first).await.run, "run-1");
        daemon.register(&first).await;
        assert_eq!(daemon.loads(), ["run-1"], "a renewal loads nothing");
        let second = daemon.session("b", "http://127.0.0.1:1", Some("run-2"));
        let shared = daemon.register(&second).await;
        assert_eq!((shared.run.as_str(), shared.sessions), ("run-1", 3));

        // The other two label nothing with it: a session alone on the model switches it.
        let alone = Running::start(LONG).await;
        alone.register(&none_in(&alone)).await;
        let mut only = alone.session("a", "http://127.0.0.1:1", Some("run-1"));
        alone.register(&only).await;
        only.model = Ok(Wanted {
            bundle: "run-2".into(),
            run: "run-2".into(),
            setting: "auto".into(),
        });
        assert_eq!(alone.register(&only).await.run, "run-2");
        assert_eq!(alone.loads(), ["run-1", "run-2"]);
    }

    fn none_in(daemon: &Running) -> Registration {
        daemon.session("n", "http://127.0.0.1:1", None)
    }

    #[tokio::test]
    async fn a_failed_model_is_tried_again_for_a_new_session_only() {
        let daemon = Running::start(LONG).await;
        let first = daemon.session("a", "http://127.0.0.1:1", Some("broken"));
        let failed = daemon.register(&first).await;
        assert_eq!(failed.state, "failed");
        assert!(failed.error.unwrap().contains("bad bundle"));
        daemon.register(&first).await;
        assert_eq!(daemon.loads().len(), 1);
        let second = daemon.session("b", "http://127.0.0.1:1", Some("run-1"));
        assert_eq!(daemon.register(&second).await.run, "run-1");
        daemon.ready().await;
    }

    #[tokio::test]
    async fn sessions_keep_it_up_past_its_idle_time_and_it_stops_when_asked() {
        let daemon = Running::start(Duration::from_millis(200)).await;
        daemon.register(&none_in(&daemon)).await;
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(!daemon.task.is_finished(), "a session keeps it up");
        shutdown(&daemon.socket()).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), daemon.task)
            .await
            .expect("stopped when asked")
            .unwrap()
            .unwrap();

        let idle = Running::start(Duration::from_millis(200)).await;
        tokio::time::timeout(Duration::from_secs(5), idle.task)
            .await
            .expect("stopped when idle")
            .unwrap()
            .unwrap();
    }
}
