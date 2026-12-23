//! The annotation page: every annotated session's turns in the developer's browser, served by
//! Reflex's daemon ([`crate::daemon`]) on 127.0.0.1. It asks what the
//! mod's band asks, with the message and the agent's reply in view.
//!
//! The page keeps no turns. Each session holds its own ([`crate::page::Page`]) and registers its
//! socket with its lease on the daemon; the page asks each one for its turns when the browser
//! reads it (`GET /v1/page/state`) and hands an answer to the session whose turn it is
//! (`POST /v1/page/answer`), which saves it. A turn's id on the page is `<lease>:<turn id>`. A
//! daemon that restarts loses nothing: the sessions register again with their next lease.
//!
//! The page shows the developer's messages, so it answers only requests that name this address
//! as their host (another site cannot reach it by pointing its own name here), and takes answers
//! only as JSON from its own origin. Any process on the machine can still read it.

use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::{header, Method, Request, Response, StatusCode};
use serde_json::{json, Value};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

/// The largest request the page sends: one answer.
const MAX_BODY: usize = 16 << 10;

/// How long a session may take to tell its turns: one that does not is left out of this read.
const STATE_TIMEOUT: Duration = Duration::from_secs(2);

/// How long a session may take to save an answer: it waits on Edgee.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(30);

/// The page loads itself from here and its fonts from Edgee's site, and nothing else.
const POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; \
    connect-src 'self'; font-src https://www.edgee.ai; base-uri 'none'; form-action 'none'; \
    frame-ancestors 'none'";

/// A session on the page: its lease on the daemon, and its socket.
pub type Registered = (String, PathBuf);

pub struct Board {
    /// The daemon's address for the browser, `http://127.0.0.1:<port>`.
    origin: String,
}

impl Board {
    /// The page at `origin`.
    pub fn new(origin: &str) -> Self {
        Self {
            origin: origin.trim_end_matches('/').to_string(),
        }
    }

    pub fn url(&self) -> String {
        self.origin.clone()
    }

    /// Serves the page on `listener`, for the sessions `registered` names when asked.
    pub async fn serve<F>(self, listener: tokio::net::TcpListener, registered: F)
    where
        F: Fn() -> Vec<Registered> + Send + Sync + 'static,
    {
        let board = Arc::new(self);
        let registered = Arc::new(registered);
        while let Ok((stream, _)) = listener.accept().await {
            let (board, registered) = (board.clone(), registered.clone());
            tokio::spawn(async move {
                let service = hyper::service::service_fn(move |r| {
                    let (board, registered) = (board.clone(), registered.clone());
                    async move { Ok::<_, Infallible>(board.handle(r, registered()).await) }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                    .await;
            });
        }
    }

    /// Answers a browser's `request`, for the `sessions` registered.
    async fn handle(
        &self,
        request: Request<Incoming>,
        sessions: Vec<Registered>,
    ) -> Response<Full<Bytes>> {
        let (parts, body) = request.into_parts();
        let given = |name| parts.headers.get(name).and_then(|v| v.to_str().ok());
        let host = self.origin.trim_start_matches("http://");
        if given(header::HOST) != Some(host) {
            return not_found();
        }
        let route = match parts.uri.path() {
            "/" => "",
            path => path,
        };
        match (&parts.method, route) {
            (&Method::GET, "") => {
                let html = include_str!("../assets/page.html").replace("{{base}}", "");
                respond(StatusCode::OK, "text/html; charset=utf-8", html.into())
            }
            (&Method::GET, "/page.css") => asset("text/css", include_bytes!("../assets/page.css")),
            (&Method::GET, "/page.js") => {
                asset("text/javascript", include_bytes!("../assets/page.js"))
            }
            (&Method::GET, "/night.webp") => {
                asset("image/webp", include_bytes!("../assets/night.webp"))
            }
            (&Method::GET, "/edgee.svg") => {
                asset("image/svg+xml", include_bytes!("../assets/edgee.svg"))
            }
            (&Method::GET, "/reflex.svg") => {
                asset("image/svg+xml", include_bytes!("../assets/reflex.svg"))
            }
            (&Method::GET, "/reflex-icon.svg") => {
                asset("image/svg+xml", include_bytes!("../assets/reflex-icon.svg"))
            }
            (&Method::GET, "/state") => {
                let visible = match parts.uri.query() {
                    Some("visible=1") => Some(true),
                    Some("visible=0") => Some(false),
                    _ => None,
                };
                reply(StatusCode::OK, merged(&sessions, visible).await)
            }
            (&Method::POST, "/answer") => {
                // A form on another site can post here, but not as JSON, and it says its origin.
                let json =
                    given(header::CONTENT_TYPE).is_some_and(|t| t.starts_with("application/json"));
                if !json || given(header::ORIGIN).is_some_and(|o| o != self.origin) {
                    return not_found();
                }
                let Ok(body) = Limited::new(body, MAX_BODY).collect().await else {
                    return refuse(StatusCode::PAYLOAD_TOO_LARGE, "Request too large");
                };
                answer(&sessions, &body.to_bytes()).await
            }
            _ => not_found(),
        }
    }
}

/// Hands an answer to the session whose turn it is; every session's turns after it.
async fn answer(sessions: &[Registered], body: &[u8]) -> Response<Full<Bytes>> {
    let Ok(mut given) = serde_json::from_slice::<Value>(body) else {
        return refuse(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Expected a turn, a field and a value",
        );
    };
    let id = given["turnId"].as_str().unwrap_or_default().to_string();
    let Some((lease, turn_id)) = id.split_once(':') else {
        return refuse(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Expected a turn, a field and a value",
        );
    };
    let Some((_, socket)) = sessions.iter().find(|(l, _)| l == lease) else {
        return refuse(StatusCode::BAD_GATEWAY, "This session has ended");
    };
    given["turnId"] = json!(turn_id);
    let said = ask(socket, ANSWER_TIMEOUT, |client| {
        client.post("http://reflex/v1/page/answer").json(&given)
    })
    .await;
    match said {
        Ok((StatusCode::OK, _)) => reply(StatusCode::OK, merged(sessions, None).await),
        Ok((StatusCode::NOT_FOUND, _)) | Err(_) => {
            refuse(StatusCode::BAD_GATEWAY, "This session has ended")
        }
        Ok((status, said)) => reply(status, said),
    }
}

/// Every session's turns, oldest first, as the page draws them; tells each whether the page is
/// `visible`, when it says.
async fn merged(sessions: &[Registered], visible: Option<bool>) -> Value {
    let path = match visible {
        Some(true) => "http://reflex/v1/page/state?visible=1",
        Some(false) => "http://reflex/v1/page/state?visible=0",
        None => "http://reflex/v1/page/state",
    };
    let mut asked = tokio::task::JoinSet::new();
    for (lease, socket) in sessions.iter().cloned() {
        asked.spawn(async move {
            let said = ask(&socket, STATE_TIMEOUT, |client| client.get(path)).await;
            (lease, said)
        });
    }
    let mut views = Vec::new();
    while let Some(joined) = asked.join_next().await {
        if let Ok((lease, Ok((StatusCode::OK, view)))) = joined {
            views.push((lease, view));
        }
    }
    views.sort_by(|a, b| a.0.cmp(&b.0));
    let mut agents: Vec<String> = Vec::new();
    // No session yet: nothing is off, there is just nothing to label.
    let mut annotating = views.is_empty();
    let mut turns = Vec::new();
    for (lease, view) in views {
        let agent = view["agent"].as_str().unwrap_or("your agent").to_string();
        annotating |= view["annotating"] == true;
        for mut turn in view["turns"].as_array().cloned().unwrap_or_default() {
            let id = turn["id"].as_str().unwrap_or_default();
            turn["id"] = json!(format!("{lease}:{id}"));
            turn["agent"] = json!(agent);
            turns.push(turn);
        }
        if !agents.contains(&agent) {
            agents.push(agent);
        }
    }
    let started = |turn: &Value| {
        let at = turn["startedAt"].as_str().unwrap_or_default();
        OffsetDateTime::parse(at, &Rfc3339).ok()
    };
    turns.sort_by_key(started);
    let agent = match agents.as_slice() {
        [one] => one.clone(),
        _ => "your agent".to_string(),
    };
    json!({"agent": agent, "agents": agents, "annotating": annotating, "turns": turns})
}

/// Asks the session on `socket`: its answer's status and body.
async fn ask(
    socket: &Path,
    timeout: Duration,
    request: impl FnOnce(&reqwest::Client) -> reqwest::RequestBuilder,
) -> anyhow::Result<(StatusCode, Value)> {
    let client = reqwest::Client::builder()
        .unix_socket(socket.to_path_buf())
        .timeout(timeout)
        .build()?;
    let response = request(&client).send().await?;
    let status = response.status();
    Ok((status, response.json().await.unwrap_or(Value::Null)))
}

fn respond(status: StatusCode, kind: &str, body: Bytes) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, kind)
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::CONTENT_SECURITY_POLICY, POLICY)
        .header(header::REFERRER_POLICY, "no-referrer")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(Full::new(body))
        .expect("a valid response")
}

fn asset(kind: &str, body: &'static [u8]) -> Response<Full<Bytes>> {
    respond(StatusCode::OK, kind, Bytes::from_static(body))
}

fn reply(status: StatusCode, body: Value) -> Response<Full<Bytes>> {
    respond(status, "application/json", body.to_string().into())
}

fn refuse(status: StatusCode, why: &str) -> Response<Full<Bytes>> {
    reply(status, json!({"detail": why}))
}

fn not_found() -> Response<Full<Bytes>> {
    refuse(StatusCode::NOT_FOUND, "Not found")
}
