//! The annotation page: every annotated session's turns in the developer's browser, served by
//! Reflex's daemon ([`crate::daemon`]) on 127.0.0.1.
//!
//! The page keeps no turns. Each session holds its own ([`crate::page::Page`]) and registers its
//! socket with its lease on the daemon. When the browser reads `/state`, the page asks each
//! session for its turns (`GET /v1/page/state` on its socket); an answer posted to `/answer`
//! goes to the session whose turn it is (`POST /v1/page/answer`), which saves it. A turn's id
//! on the page is `<lease>:<turn id>`. A daemon that restarts loses nothing: the sessions
//! register again with their next lease.
//!
//! `edgee reflex annotate` opens the page with a one-time code in the URL fragment, which the
//! page spends on `POST /token` for the per-daemon bearer token. The code is fit for a browser
//! launcher's arguments, which other users can see: spent within seconds, and it expires.
//! Static assets are public; every read or write of session data requires the token.

use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::{header, Method, Request, Response, StatusCode};
use serde_json::{json, Value};
use subtle::ConstantTimeEq;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

/// The largest request the page sends: one answer.
const MAX_BODY: usize = 16 << 10;

/// How long a session may take to tell its turns: one that does not is left out of this read.
const STATE_TIMEOUT: Duration = Duration::from_secs(2);

/// How long a session may take to save an answer: it waits on the turn's gateway request id
/// (`page::REQUEST_WAIT`), then on Edgee (`page::SAVE_TIMEOUT`).
const ANSWER_TIMEOUT: Duration = Duration::from_secs(35);

/// The page loads itself from here and its fonts from Edgee's site, and nothing else.
const POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; \
    connect-src 'self'; font-src https://www.edgee.ai; base-uri 'none'; form-action 'none'; \
    frame-ancestors 'none'";

/// How long a link's code can be spent: time for a browser to start.
const CODE_LIFETIME: Duration = Duration::from_secs(120);

/// The most codes not yet spent: a new one replaces the oldest.
const MAX_CODES: usize = 8;

/// A session on the page: its lease on the daemon, and its socket.
pub type Registered = (String, PathBuf);

/// The page's state; clones share it, so the daemon can hand out links while it serves.
#[derive(Clone)]
pub struct Board(Arc<Inner>);

struct Inner {
    /// The daemon's address for the browser, `http://127.0.0.1:<port>`.
    origin: String,
    token: String,
    /// Links' codes not yet spent, and when each was issued.
    codes: Mutex<Vec<(String, Instant)>>,
}

impl Board {
    /// The page at `origin`.
    pub fn new(origin: &str) -> Self {
        Self(Arc::new(Inner {
            origin: origin.trim_end_matches('/').to_string(),
            token: uuid::Uuid::new_v4().simple().to_string(),
            codes: Mutex::default(),
        }))
    }

    /// A link to the page with a new one-time code. Only hand it to the CLI over the private
    /// daemon socket.
    pub(crate) fn link(&self) -> String {
        let code = uuid::Uuid::new_v4().simple().to_string();
        let mut codes = self.0.codes.lock().unwrap();
        codes.retain(|(_, issued)| issued.elapsed() < CODE_LIFETIME);
        if codes.len() == MAX_CODES {
            codes.remove(0);
        }
        codes.push((code.clone(), Instant::now()));
        format!("{}/#{code}", self.0.origin)
    }

    /// Spends `code`: whether it was a live one.
    fn redeem(&self, code: &str) -> bool {
        let mut codes = self.0.codes.lock().unwrap();
        codes.retain(|(_, issued)| issued.elapsed() < CODE_LIFETIME);
        let found = codes
            .iter()
            .position(|(live, _)| bool::from(live.as_bytes().ct_eq(code.as_bytes())));
        found.map(|at| codes.swap_remove(at)).is_some()
    }

    /// The page's address with the bearer token, as tests read and answer with it.
    #[cfg(test)]
    pub(crate) fn url(&self) -> String {
        format!("{}/#{}", self.0.origin, self.0.token)
    }

    /// Serves the page on `listener`, for the sessions `registered` names when asked.
    pub async fn serve<F>(self, listener: tokio::net::TcpListener, registered: F)
    where
        F: Fn() -> Vec<Registered> + Send + Sync + 'static,
    {
        let board = self;
        let registered = Arc::new(registered);
        loop {
            let stream = crate::accepted(|| listener.accept()).await;
            let (board, registered) = (board.clone(), registered.clone());
            tokio::spawn(async move {
                let service = hyper::service::service_fn(move |r| {
                    let (board, registered) = (board.clone(), registered.clone());
                    async move { Ok::<_, Infallible>(board.handle(r, &*registered).await) }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                    .await;
            });
        }
    }

    /// Only data requests need a snapshot of the daemon's registered sessions.
    async fn handle(
        &self,
        request: Request<Incoming>,
        registered: &impl Fn() -> Vec<Registered>,
    ) -> Response<Full<Bytes>> {
        let (parts, body) = request.into_parts();
        let given = |name| parts.headers.get(name).and_then(|v| v.to_str().ok());
        let origin = self.0.origin.as_str();
        if given(header::HOST) != Some(origin.trim_start_matches("http://")) {
            return not_found();
        }
        if matches!(parts.uri.path(), "/state" | "/answer") {
            let token = given(header::AUTHORIZATION)
                .and_then(|value| value.strip_prefix("Bearer "))
                .unwrap_or_default();
            if !bool::from(self.0.token.as_bytes().ct_eq(token.as_bytes())) {
                return refuse(
                    StatusCode::UNAUTHORIZED,
                    "Run `edgee reflex annotate` to open the page",
                );
            }
        }
        // A form on another site can post here, but not as JSON, and it says its origin.
        let from_page = given(header::CONTENT_TYPE)
            .is_some_and(|t| t.starts_with("application/json"))
            && given(header::ORIGIN).is_none_or(|o| o == origin);
        match (&parts.method, parts.uri.path()) {
            (&Method::GET, "/") => asset(
                "text/html; charset=utf-8",
                include_bytes!("../assets/page.html"),
            ),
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
            (&Method::GET, "/state") => reply(StatusCode::OK, merged(registered()).await),
            (&Method::POST, "/answer" | "/token") if !from_page => not_found(),
            (&Method::POST, "/answer") => match crate::limited(body, MAX_BODY).await {
                Some(body) => answer(registered(), &body).await,
                None => too_large(),
            },
            (&Method::POST, "/token") => match crate::limited(body, MAX_BODY).await {
                Some(body) => self.token_for(&body),
                None => too_large(),
            },
            _ => not_found(),
        }
    }

    /// The bearer token, for a body that names a live code; the code is spent.
    fn token_for(&self, body: &[u8]) -> Response<Full<Bytes>> {
        let given = serde_json::from_slice::<Value>(body).unwrap_or_default();
        if self.redeem(given["code"].as_str().unwrap_or_default()) {
            reply(StatusCode::OK, json!({"token": self.0.token}))
        } else {
            refuse(
                StatusCode::UNAUTHORIZED,
                "This link was used or expired. Run `edgee reflex annotate` again",
            )
        }
    }
}

/// Hands an answer to the session whose turn it is; every session's turns after it.
async fn answer(sessions: Vec<Registered>, body: &[u8]) -> Response<Full<Bytes>> {
    let Ok(mut given) = serde_json::from_slice::<Value>(body) else {
        return refuse(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Expected a turn, a field and a value",
        );
    };
    let id = given["turnId"].as_str().unwrap_or_default();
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
        Ok((StatusCode::OK, _)) => reply(StatusCode::OK, merged(sessions).await),
        Ok((StatusCode::NOT_FOUND, _)) | Err(_) => {
            refuse(StatusCode::BAD_GATEWAY, "This session has ended")
        }
        Ok((status, said)) => reply(status, said),
    }
}

/// Every session's turns, oldest first, as the page draws them.
async fn merged(sessions: Vec<Registered>) -> Value {
    let mut asked = tokio::task::JoinSet::new();
    for (lease, socket) in sessions {
        asked.spawn(async move {
            let said = ask(&socket, STATE_TIMEOUT, |client| {
                client.get("http://reflex/v1/page/state")
            })
            .await;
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
    let mut turns = Vec::new();
    for (lease, mut view) in views {
        let agent = view["agent"].as_str().unwrap_or("your agent").to_string();
        let Value::Array(session_turns) = view["turns"].take() else {
            continue;
        };
        for mut turn in session_turns {
            let id = turn["id"].as_str().unwrap_or_default();
            turn["id"] = Value::String(format!("{lease}:{id}"));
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
    turns.sort_by_cached_key(started);
    let agent = match agents.as_slice() {
        [one] => one.as_str(),
        _ => "your agent",
    };
    let mut state = json!({"agent": agent, "agents": agents});
    state["turns"] = Value::Array(turns);
    state
}

/// Asks the session on `socket`: its answer's status and body.
async fn ask(
    socket: &Path,
    timeout: Duration,
    request: impl FnOnce(&reqwest::Client) -> reqwest::RequestBuilder,
) -> anyhow::Result<(StatusCode, Value)> {
    let client = crate::unix_client(socket, timeout)?;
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

fn too_large() -> Response<Full<Bytes>> {
    refuse(StatusCode::PAYLOAD_TOO_LARGE, "Request too large")
}
