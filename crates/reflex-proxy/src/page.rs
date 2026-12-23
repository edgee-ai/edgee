//! A session's part of the annotation page: its turns, as the developer's browser shows them. The
//! page itself is Reflex's daemon's, one for every session on this machine ([`crate::board`]);
//! it asks each session for its turns on the session's socket (`GET /v1/page/state`) and hands
//! it the answers given to them (`POST /v1/page/answer`). It asks what the mod's band asks, with
//! the message and the agent's reply in view.
//!
//! The mod pushes what it knows of its turns on its socket (`POST /v1/page`, [`Page::sync`]):
//! when each started, whether it ended, its answers. It hears back the answers given on the page
//! and whether the page is in view, in which case the band stays quiet. A turn's message and
//! Reflex's label come from [`Turns`].
//!
//! Agents other than Claude Code have no mod ([`Page::without_mod`]): the page lists the turns
//! the proxy sees start ([`Page::started`]), under the time it saw them. The reply to a turn is
//! known once the next message carries it.
//!
//! An answer given here is saved like the mod's, through the Edgee API's `annotateTurn` and
//! with a mod under the turn start it saw, so both write the same row. Only labels are sent.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use hyper::{header, StatusCode};
use serde::Deserialize;
use serde_json::{json, Value};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use crate::turns::{Prompt, Snapshot, Turns};
use crate::{Answer, Label};

/// How many turns the page lists: as many as Claude Code's mod keeps.
const KEPT: usize = 50;

/// The longest text shown of a message or a reply.
const MAX_TEXT: usize = 20_000;

/// How long after its last read a page in view still counts as in view.
const IN_VIEW: Duration = Duration::from_secs(5);

const SAVE_TIMEOUT: Duration = Duration::from_secs(20);

/// What saved an answer, next to the mod's own version.
const VERSION: &str = "edgee-page/annotate-1";

/// The fields a turn is annotated with and their values, as the Edgee API takes them.
const FIELDS: [(&str, &[&str]); 3] = [
    ("tier", &["low", "medium", "high", "max"]),
    (
        "task_type",
        &[
            "code_review",
            "debugging",
            "testing",
            "documentation",
            "question",
            "frontend",
            "backend",
            "data",
            "infrastructure",
            "refactoring",
            "other",
        ],
    ),
    (
        "reaction",
        &[
            "approval",
            "refinement",
            "correction",
            "abandon",
            "question",
            "new_task",
            "other",
        ],
    ),
];

fn allowed(field: &str, value: &str) -> bool {
    FIELDS
        .iter()
        .any(|(name, values)| *name == field && values.contains(&value))
}

/// Where answers are saved: the Edgee MCP server, as the launched session reaches it.
pub struct Api {
    pub url: String,
    pub headers: HashMap<String, String>,
    pub session_id: String,
}

/// What the mod pushes: its turns, and the agent's reply to the one that just ended.
#[derive(Deserialize)]
pub struct Sync {
    #[serde(default)]
    turns: Vec<SyncedTurn>,
    reply: Option<SyncedReply>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SyncedTurn {
    turn_id: String,
    /// RFC 3339, exactly as the mod saves the turn: it is the annotation's key.
    started_at: String,
    #[serde(default)]
    ended: bool,
    #[serde(default)]
    aborted: bool,
    /// A turn came before it: its message reacts to that one.
    #[serde(default)]
    follows: bool,
    #[serde(default)]
    answers: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SyncedReply {
    turn_id: String,
    text: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Given {
    turn_id: String,
    field: String,
    value: String,
}

struct Turn {
    seen: SyncedTurn,
    reply: Option<String>,
    /// The fields answered on the page that the mod has not heard of yet: until it has, what it
    /// pushes for them is older.
    unheard: BTreeSet<String>,
}

/// What an agent without a mod needs of the page.
struct Unmodded {
    /// How many turns were given an id.
    begun: AtomicUsize,
    /// Told the page's address when the first turn starts.
    on_first_turn: Mutex<Option<OnFirstTurn>>,
}

type OnFirstTurn = Box<dyn FnOnce(String) + Send>;

pub struct Page {
    /// The page's address, the daemon's.
    url: String,
    /// The agent's name, as the page writes it.
    agent: String,
    /// None when Claude Code's mod tells the turns.
    unmodded: Option<Unmodded>,
    api: Api,
    client: reqwest::Client,
    turns: Mutex<Vec<Turn>>,
    in_view: Mutex<Option<Instant>>,
}

impl Page {
    /// The session's part of the page at `url`, saving its answers to `api`.
    pub fn new(url: String, api: Api) -> Result<Self> {
        Ok(Self {
            url,
            agent: "Claude Code".to_string(),
            unmodded: None,
            api,
            client: reqwest::Client::builder().timeout(SAVE_TIMEOUT).build()?,
            turns: Mutex::default(),
            in_view: Mutex::default(),
        })
    }

    /// The same page for `agent`, which has no mod: it lists the turns the proxy sees start.
    /// `on_first_turn` hears its address when the first one does.
    pub fn without_mod(
        self,
        agent: &str,
        on_first_turn: impl FnOnce(String) + Send + 'static,
    ) -> Self {
        Self {
            agent: agent.to_string(),
            unmodded: Some(Unmodded {
                begun: AtomicUsize::new(0),
                on_first_turn: Mutex::new(Some(Box::new(on_first_turn))),
            }),
            ..self
        }
    }

    /// The id of a turn about to start; None when the mod gives them.
    pub(crate) fn next_turn(&self) -> Option<String> {
        let begun = self
            .unmodded
            .as_ref()?
            .begun
            .fetch_add(1, Ordering::Relaxed);
        Some(format!("turn-{begun}"))
    }

    /// Lists the turn `prompt` just started as `turn_id`, and gives the turn it follows the
    /// reply it carries.
    pub(crate) fn started(&self, turn_id: String, prompt: &Prompt, observed: &Turns) {
        let now = OffsetDateTime::now_utc();
        // The API keeps milliseconds.
        let started_at = now
            .replace_millisecond(now.millisecond())
            .ok()
            .and_then(|at| at.format(&Rfc3339).ok());
        let Some(started_at) = started_at else {
            return;
        };
        let mut turns = self.turns.lock().unwrap();
        if let (Some(previous), Some(reply)) = (&prompt.previous, &prompt.reply) {
            let followed = turns.iter_mut().rev().find(|t| {
                observed
                    .claimed(&t.seen.turn_id)
                    .is_some_and(|s| s.prompt.text == *previous)
            });
            if let Some(turn) = followed {
                turn.reply = Some(cut(reply));
            }
        }
        turns.push(Turn {
            seen: SyncedTurn {
                turn_id,
                started_at,
                // The proxy cannot tell when a turn ends: none is shown as in progress.
                ended: true,
                aborted: false,
                follows: prompt.previous.is_some(),
                answers: BTreeMap::new(),
            },
            reply: None,
            unheard: BTreeSet::new(),
        });
        let extra = turns.len().saturating_sub(KEPT);
        turns.drain(..extra);
        drop(turns);
        let first = self
            .unmodded
            .as_ref()
            .and_then(|u| u.on_first_turn.lock().unwrap().take());
        if let Some(first) = first {
            first(self.url());
        }
    }

    pub fn url(&self) -> String {
        self.url.clone()
    }

    /// Takes in what the mod knows; answers the page's address, whether it is in view, and the
    /// answers given on it since the last time.
    pub fn sync(&self, sync: Sync) -> Value {
        let mut turns = self.turns.lock().unwrap();
        for mut seen in sync.turns {
            seen.answers.retain(|field, value| allowed(field, value));
            match turns.iter_mut().find(|t| t.seen.turn_id == seen.turn_id) {
                Some(turn) => {
                    for field in &turn.unheard {
                        if let Some(value) = turn.seen.answers.get(field) {
                            seen.answers.insert(field.clone(), value.clone());
                        }
                    }
                    turn.seen = seen;
                }
                None => turns.push(Turn {
                    seen,
                    reply: None,
                    unheard: BTreeSet::new(),
                }),
            }
        }
        if let Some(reply) = sync.reply {
            if let Some(turn) = turns.iter_mut().find(|t| t.seen.turn_id == reply.turn_id) {
                turn.reply = Some(cut(&reply.text));
            }
        }
        let extra = turns.len().saturating_sub(KEPT);
        turns.drain(..extra);
        let mut answers = serde_json::Map::new();
        for turn in turns.iter_mut().filter(|t| !t.unheard.is_empty()) {
            let given: BTreeMap<String, String> = std::mem::take(&mut turn.unheard)
                .into_iter()
                .filter_map(|field| {
                    let value = turn.seen.answers.get(&field)?.clone();
                    Some((field, value))
                })
                .collect();
            answers.insert(turn.seen.turn_id.clone(), json!(given));
        }
        let in_view = self
            .in_view
            .lock()
            .unwrap()
            .is_some_and(|at| at.elapsed() < IN_VIEW);
        json!({"url": self.url(), "inView": in_view, "answers": answers})
    }

    /// The session's turns as the page draws them. `visible` is whether the page is in view,
    /// when it says: the band stays quiet while it is.
    pub(crate) fn view(&self, observed: &Turns, annotating: bool, visible: Option<bool>) -> Value {
        match visible {
            Some(true) => *self.in_view.lock().unwrap() = Some(Instant::now()),
            Some(false) => *self.in_view.lock().unwrap() = None,
            None => {}
        }
        self.state(observed, annotating)
    }

    /// Takes the answer given on the page, `body`: the session's turns after it, or why it was
    /// not saved.
    pub(crate) async fn give(
        &self,
        body: &[u8],
        observed: &Turns,
        annotating: bool,
    ) -> (StatusCode, Value) {
        let Ok(given) = serde_json::from_slice::<Given>(body) else {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({"detail": "Expected a turn, a field and a value"}),
            );
        };
        match self.answer(given, observed).await {
            Ok(()) => (StatusCode::OK, self.state(observed, annotating)),
            Err(e) => (StatusCode::BAD_GATEWAY, json!({"detail": format!("{e:#}")})),
        }
    }

    /// The session's turns as the page draws them.
    fn state(&self, observed: &Turns, annotating: bool) -> Value {
        let turns = self.turns.lock().unwrap();
        let turns: Vec<Value> = turns
            .iter()
            .map(|turn| {
                let snapshot = observed.claimed(&turn.seen.turn_id);
                let message = snapshot.as_ref().map(|s| cut(&s.prompt.text));
                let before = snapshot.as_ref().and_then(|s| s.prompt.reply.as_deref());
                let (reflex, suggested) = match snapshot.as_ref().map(|s| &s.label) {
                    Some(None) => ("reading", None),
                    Some(Some(Ok(label))) => ("ready", Some(Suggested::from(label))),
                    _ => ("none", None),
                };
                json!({
                    "id": turn.seen.turn_id,
                    "startedAt": turn.seen.started_at,
                    "ended": turn.seen.ended,
                    "aborted": turn.seen.aborted,
                    "follows": turn.seen.follows,
                    "message": message,
                    "before": before.map(cut),
                    "reply": turn.reply,
                    "reflex": reflex,
                    "suggested": suggested.map(|s| s.fields).unwrap_or_default(),
                    "answers": turn.seen.answers,
                })
            })
            .collect();
        json!({"agent": self.agent, "annotating": annotating, "turns": turns})
    }

    /// Saves an answer, then keeps it for the page and the mod.
    async fn answer(&self, given: Given, observed: &Turns) -> Result<()> {
        let Given {
            turn_id,
            field,
            value,
        } = given;
        if !allowed(&field, &value) {
            bail!("Unknown {field}: {value}");
        }
        let (started_at, aborted) = {
            let turns = self.turns.lock().unwrap();
            let turn = turns.iter().find(|t| t.seen.turn_id == turn_id);
            turn.map(|t| (t.seen.started_at.clone(), t.seen.aborted))
                .context("This turn is no longer in the session")?
        };
        let snapshot = observed.claimed(&turn_id);
        let mut args = self.arguments(&started_at, &field, &value, snapshot.as_ref());
        // As the mod saves it: both write the same row.
        if aborted {
            args["aborted"] = json!(true);
        }
        self.save(args).await?;
        let mut turns = self.turns.lock().unwrap();
        if let Some(turn) = turns.iter_mut().find(|t| t.seen.turn_id == turn_id) {
            turn.seen.answers.insert(field.clone(), value);
            turn.unheard.insert(field);
        }
        Ok(())
    }

    /// `annotateTurn`'s arguments for one answer: the mod's (`saveAnswers`), with what Reflex
    /// said of the turn.
    fn arguments(
        &self,
        started_at: &str,
        field: &str,
        value: &str,
        snapshot: Option<&Snapshot>,
    ) -> Value {
        let mut args = json!({
            "sessionId": self.api.session_id,
            "turnStartedAt": started_at,
            "modVersion": VERSION,
        });
        args[if field == "task_type" {
            "taskType"
        } else {
            field
        }] = json!(value);
        let Some(snapshot) = snapshot else {
            return args;
        };
        if let Some(id) = &snapshot.request_id {
            args["requestId"] = json!(id);
        }
        if let Some(Ok(label)) = &snapshot.label {
            let suggested = Suggested::from(label);
            if let Some(value) = suggested.fields.get(field) {
                args["suggested"] = json!({field: {"value": value, "source": "reflex"}});
            }
            if let Some(tier) = suggested.fields.get("tier") {
                let mut reflex = json!({
                    "tier": tier,
                    "confidence": suggested.confidence,
                    "run": crate::clean(&label.run),
                });
                for (name, field) in [("taskType", "task_type"), ("reaction", "reaction")] {
                    if let Some(value) = suggested.fields.get(field) {
                        reflex[name] = json!(value);
                    }
                }
                args["reflex"] = reflex;
            }
        }
        args
    }

    /// Calls `annotateTurn` on the Edgee MCP server.
    async fn save(&self, arguments: Value) -> Result<()> {
        let mut request = self
            .client
            .post(&self.api.url)
            .header(header::ACCEPT, "application/json, text/event-stream");
        for (name, value) in &self.api.headers {
            request = request.header(name, value);
        }
        let response = request
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {"name": "annotateTurn", "arguments": arguments},
            }))
            .send()
            .await
            .map_err(|e| anyhow!("Edgee could not be reached: {}", e.without_url()))?;
        let status = response.status();
        if status == StatusCode::UNAUTHORIZED {
            bail!("Your Edgee login expired. Run `edgee auth login`, then launch again");
        }
        if !status.is_success() {
            bail!("Edgee answered {status}");
        }
        let answer: Value = response
            .json()
            .await
            .context("Edgee's answer is not JSON")?;
        if let Some(message) = answer["error"]["message"].as_str() {
            bail!("{message}");
        }
        if answer["result"]["isError"] == true {
            let said = answer["result"]["content"][0]["text"].as_str();
            bail!("{}", said.unwrap_or("Edgee refused the answer"));
        }
        if !answer["result"].is_object() {
            bail!("Edgee did not confirm the answer");
        }
        Ok(())
    }
}

/// Reflex's label by annotated field, only with values the API takes.
struct Suggested {
    fields: BTreeMap<&'static str, String>,
    confidence: f64,
}

impl From<&Label> for Suggested {
    fn from(label: &Label) -> Self {
        let mut fields = BTreeMap::new();
        let mut confidence = 0.0;
        if let Some(Answer::Capability {
            tier,
            confidence: sure,
            ..
        }) = label.answers.get("capability")
        {
            fields.insert("tier", tier.clone());
            confidence = sure.clamp(0.0, 1.0);
        }
        for (field, question) in [("task_type", "task_type"), ("reaction", "reaction_context")] {
            if let Some(Answer::Choice { choice, .. }) = label.answers.get(question) {
                fields.insert(field, choice.clone());
            }
        }
        fields.retain(|field, value| allowed(field, value));
        Self { fields, confidence }
    }
}

/// `text`, at most [`MAX_TEXT`] characters of it.
fn cut(text: &str) -> String {
    match text.char_indices().nth(MAX_TEXT) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use bytes::Bytes;
    use http_body_util::{BodyExt, Full};
    use hyper::body::Incoming;
    use hyper::header::HeaderMap;
    use hyper::{Request, Response};

    use super::*;
    use crate::board::Board;
    use crate::proxy::Proxy;
    use crate::session::{Session, Simulated};

    /// An HTTP server that answers `body` to all and keeps what it was sent.
    async fn server(body: Value) -> (String, Arc<Mutex<Vec<(HeaderMap, Value)>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let kept = seen.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (seen, body) = (seen.clone(), body.to_string());
                tokio::spawn(async move {
                    let service = hyper::service::service_fn(move |r: Request<Incoming>| {
                        let (seen, body) = (seen.clone(), body.clone());
                        async move {
                            let headers = r.headers().clone();
                            let sent = r.into_body().collect().await.unwrap().to_bytes();
                            let sent = serde_json::from_slice(&sent).unwrap_or(Value::Null);
                            seen.lock().unwrap().push((headers, sent));
                            Ok::<_, std::convert::Infallible>(
                                Response::builder()
                                    .header("x-edgee-request-id", "req-1")
                                    .body(Full::new(Bytes::from(body)))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        (address, kept)
    }

    /// Serves `session`'s socket, and the annotation page in front of it, the session as `s1`:
    /// the page's address.
    async fn board(session: &Session) -> String {
        let dir = Box::leak(Box::new(tempfile::tempdir().unwrap()));
        let socket = dir.path().join("reflex.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        tokio::spawn(session.clone().serve_unix(listener));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let board = Board::new(&origin);
        let url = board.url();
        tokio::spawn(board.serve(listener, move || vec![("s1".to_string(), socket.clone())]));
        url
    }

    fn sync(session: &Session, body: Value) -> Value {
        session
            .sync_page(serde_json::from_value(body).unwrap())
            .unwrap()
    }

    type Seen = Arc<Mutex<Vec<(HeaderMap, Value)>>>;

    /// A session whose first turn ("fix the login bug", `t1`) went through the proxy, its page's
    /// address, and what the gateway and the API were sent.
    async fn session(api_answer: Value) -> (Session, String, Seen, Seen) {
        let (gateway, forwarded) = server(json!({})).await;
        let (api, saved) = server(api_answer).await;
        let session = Session::ready(Simulated);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let api = Api {
            url: api,
            headers: HashMap::from([("Authorization".to_string(), "Bearer me".to_string())]),
            session_id: "sess-1".into(),
        };
        let page = Page::new(board(&session).await, api).unwrap();
        let url = session.open_page(page);
        tokio::spawn(
            Proxy::new(&gateway, session.clone())
                .unwrap()
                .serve(listener),
        );
        reqwest::Client::new()
            .post(format!("{origin}/v1/messages"))
            .json(&json!({"tools": [{"name": "Bash"}],
                "messages": [{"role": "user", "content": "fix the login bug"}]}))
            .send()
            .await
            .unwrap();
        session.claim("t1", "fix the login bug").await;
        sync(
            &session,
            json!({"turns": [{"turnId": "t1", "startedAt": "2026-01-01T00:00:00.000Z", "ended": true}],
                "reply": {"turnId": "t1", "text": "Fixed."}}),
        );
        (session, url, forwarded, saved)
    }

    fn confirmed() -> Value {
        json!({"jsonrpc": "2.0", "id": 1, "result": {"content": []}})
    }

    async fn state(url: &str) -> Value {
        let state = reqwest::get(format!("{url}/state")).await.unwrap();
        state.json().await.unwrap()
    }

    async fn answer(url: &str, field: &str, value: &str) -> reqwest::Response {
        reqwest::Client::new()
            .post(format!("{url}/answer"))
            .json(&json!({"turnId": "s1:t1", "field": field, "value": value}))
            .send()
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn shows_a_turn_and_saves_its_answer_under_the_mods_key() {
        let (session, url, _, saved) = session(confirmed()).await;
        let shown = state(&url).await;
        let turn = &shown["turns"][0];
        assert_eq!(turn["message"], "fix the login bug");
        assert_eq!(turn["reply"], "Fixed.");
        assert_eq!(turn["suggested"]["task_type"], "debugging");

        assert_eq!(answer(&url, "task_type", "backend").await.status(), 200);
        {
            let saved = saved.lock().unwrap();
            let (headers, call) = &saved[0];
            assert_eq!(headers["authorization"], "Bearer me");
            assert_eq!(call["params"]["name"], "annotateTurn");
            let args = &call["params"]["arguments"];
            assert_eq!(args["sessionId"], "sess-1");
            assert_eq!(args["turnStartedAt"], "2026-01-01T00:00:00.000Z");
            assert_eq!(args["requestId"], "req-1");
            assert_eq!(args["taskType"], "backend");
            assert_eq!(
                args["suggested"],
                json!({"task_type": {"value": "debugging", "source": "reflex"}})
            );
            assert_eq!(args["reflex"]["tier"], "low");
            assert!(!call.to_string().contains("login bug"), "labels only");
        }

        // The mod hears it once, though what it pushed was older; then its own answers win.
        let stale = json!({"turns": [{"turnId": "t1", "startedAt": "2026-01-01T00:00:00.000Z",
            "answers": {"task_type": "testing"}}]});
        assert_eq!(
            sync(&session, stale.clone())["answers"],
            json!({"t1": {"task_type": "backend"}})
        );
        assert_eq!(
            state(&url).await["turns"][0]["answers"]["task_type"],
            "backend"
        );
        assert_eq!(sync(&session, stale)["answers"], json!({}));
        assert_eq!(
            state(&url).await["turns"][0]["answers"]["task_type"],
            "testing"
        );
    }

    #[tokio::test]
    async fn an_interrupted_turn_is_saved_interrupted_as_the_mod_saves_it() {
        let (session, url, _, saved) = session(confirmed()).await;
        sync(
            &session,
            json!({"turns": [{"turnId": "t1", "startedAt": "2026-01-01T00:00:00.000Z",
                "ended": true, "aborted": true}]}),
        );
        assert_eq!(answer(&url, "tier", "high").await.status(), 200);
        let saved = saved.lock().unwrap();
        assert_eq!(saved[0].1["params"]["arguments"]["aborted"], true);
    }

    #[tokio::test]
    async fn one_page_shows_every_session_and_answers_each_in_its_own() {
        let (api, saved) = server(confirmed()).await;
        let dir = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let board = Board::new(&origin);
        let url = board.url();
        let mut registered = Vec::new();
        for (lease, agent, started_at) in [
            ("a", "Claude Code", "2026-01-01T00:00:02.000Z"),
            ("b", "Codex", "2026-01-01T00:00:01.5Z"),
        ] {
            let session = Session::ready(Simulated);
            let api = Api {
                url: api.clone(),
                headers: HashMap::new(),
                session_id: format!("sess-{lease}"),
            };
            let page = Page::new(url.clone(), api).unwrap();
            session.open_page(if agent == "Codex" {
                page.without_mod(agent, |_| {})
            } else {
                page
            });
            sync(
                &session,
                json!({"turns": [{"turnId": "t1", "startedAt": started_at, "ended": true}]}),
            );
            let socket = dir.path().join(format!("{lease}.sock"));
            let listener = tokio::net::UnixListener::bind(&socket).unwrap();
            tokio::spawn(session.serve_unix(listener));
            registered.push((lease.to_string(), socket));
        }
        // Session c has ended: its socket answers no more.
        registered.push(("c".into(), dir.path().join("c.sock")));
        tokio::spawn(board.serve(listener, move || registered.clone()));

        let shown = state(&url).await;
        assert_eq!(shown["agents"], json!(["Claude Code", "Codex"]));
        assert_eq!(shown["agent"], "your agent");
        let turns = shown["turns"].as_array().unwrap();
        // Oldest first, whichever session they come from.
        let ids: Vec<_> = turns.iter().map(|t| t["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["b:t1", "a:t1"]);
        assert_eq!(turns[0]["agent"], "Codex");

        let answered = reqwest::Client::new()
            .post(format!("{url}/answer"))
            .json(&json!({"turnId": "b:t1", "field": "tier", "value": "high"}))
            .send()
            .await
            .unwrap();
        assert_eq!(answered.status(), 200);
        let after: Value = answered.json().await.unwrap();
        assert_eq!(after["turns"][0]["answers"]["tier"], "high");
        assert_eq!(after["turns"][1]["answers"], json!({}));
        assert_eq!(
            saved.lock().unwrap()[0].1["params"]["arguments"]["sessionId"],
            "sess-b"
        );

        let gone = reqwest::Client::new()
            .post(format!("{url}/answer"))
            .json(&json!({"turnId": "c:t1", "field": "tier", "value": "high"}))
            .send()
            .await
            .unwrap();
        assert_eq!(gone.status(), 502);
        assert_eq!(
            gone.json::<Value>().await.unwrap()["detail"],
            "This session has ended"
        );
    }

    #[tokio::test]
    async fn an_answer_edgee_refuses_is_not_kept() {
        let refused = json!({"result": {"isError": true, "content": [{"type": "text", "text": "Session not found"}]}});
        let (session, url, _, _) = session(refused).await;
        let response = answer(&url, "tier", "high").await;
        assert_eq!(response.status(), 502);
        let said: Value = response.json().await.unwrap();
        assert_eq!(said["detail"], "Session not found");
        assert_eq!(state(&url).await["turns"][0]["answers"], json!({}));
        assert_eq!(sync(&session, json!({}))["answers"], json!({}));
    }

    #[tokio::test]
    async fn answers_only_its_host_and_origin() {
        let (_, url, forwarded, saved) = session(confirmed()).await;
        let client = reqwest::Client::new();
        assert_eq!(reqwest::get(&url).await.unwrap().status(), 200);
        assert_eq!(
            reqwest::get(format!("{url}/nothing"))
                .await
                .unwrap()
                .status(),
            404
        );
        let rebound = client.get(&url).header("host", "evil.example").send();
        assert_eq!(rebound.await.unwrap().status(), 404);
        let body = json!({"turnId": "s1:t1", "field": "tier", "value": "low"});
        let post = || client.post(format!("{url}/answer"));
        let foreign = post().header("origin", "https://evil.example").json(&body);
        assert_eq!(foreign.send().await.unwrap().status(), 404);
        let form = post().body(body.to_string()).send();
        assert_eq!(form.await.unwrap().status(), 404);
        assert_eq!(answer(&url, "tier", "extreme").await.status(), 502);
        assert!(saved.lock().unwrap().is_empty());
        // The gateway saw the turn's request, never the page's.
        assert_eq!(forwarded.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn tells_the_mod_while_it_is_in_view() {
        let (session, url, _, _) = session(confirmed()).await;
        reqwest::get(format!("{url}/state?visible=0"))
            .await
            .unwrap();
        assert_eq!(sync(&session, json!({}))["inView"], false);
        reqwest::get(format!("{url}/state?visible=1"))
            .await
            .unwrap();
        let heard = sync(&session, json!({}));
        assert_eq!(heard["inView"], true);
        assert_eq!(heard["url"], url);
    }

    #[tokio::test]
    async fn without_a_mod_lists_the_turns_the_proxy_sees() {
        let (gateway, _) = server(json!({})).await;
        let (api, saved) = server(confirmed()).await;
        let session = Session::ready(Simulated);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let api = Api {
            url: api,
            headers: HashMap::new(),
            session_id: "sess-1".into(),
        };
        let opened = Arc::new(Mutex::new(Vec::new()));
        let kept = opened.clone();
        let page = Page::new(board(&session).await, api)
            .unwrap()
            .without_mod("Codex", move |url| kept.lock().unwrap().push(url));
        let url = session.open_page(page);
        tokio::spawn(Proxy::new(&gateway, session).unwrap().serve(listener));
        let send = |input: Value, subagent: bool| {
            let mut request = reqwest::Client::new()
                .post(format!("{origin}/v1/responses"))
                .json(&json!({"tools": [{"type": "function"}], "input": input}));
            if subagent {
                request = request.header("x-openai-subagent", "collab_spawn");
            }
            async move { request.send().await.unwrap() }
        };
        let said =
            |role: &str, text: &str| json!({"type": "message", "role": role, "content": text});

        assert_eq!(state(&url).await["agent"], "Codex");
        assert!(opened.lock().unwrap().is_empty());
        let first = json!([said("user", "fix the login bug")]);
        send(first.clone(), false).await;
        send(first, false).await; // sent again: the same turn
        send(json!([said("user", "explore the repository")]), true).await;
        send(
            json!([
                said("user", "fix the login bug"),
                said("assistant", "Fixed."),
                said("user", "thanks")
            ]),
            false,
        )
        .await;
        assert_eq!(
            opened.lock().unwrap().as_slice(),
            std::slice::from_ref(&url)
        );

        let shown = state(&url).await;
        let turns = shown["turns"].as_array().unwrap();
        assert_eq!(turns.len(), 2, "{shown}");
        assert_eq!(turns[0]["message"], "fix the login bug");
        assert_eq!(turns[0]["reply"], "Fixed.");
        assert_eq!(turns[0]["follows"], false);
        assert_eq!(turns[1]["message"], "thanks");
        assert_eq!(turns[1]["follows"], true);
        assert_eq!(turns[1]["suggested"]["reaction"], "approval");

        let answered = reqwest::Client::new()
            .post(format!("{url}/answer"))
            .json(&json!({"turnId": turns[1]["id"], "field": "reaction", "value": "approval"}))
            .send()
            .await
            .unwrap();
        assert_eq!(answered.status(), 200);
        let after: Value = answered.json().await.unwrap();
        assert_eq!(after["turns"][1]["answers"]["reaction"], "approval");
        let saved = saved.lock().unwrap();
        let args = &saved[0].1["params"]["arguments"];
        assert_eq!(args["turnStartedAt"], turns[1]["startedAt"]);
        assert_eq!(args["requestId"], "req-1");
        assert_eq!(args["reaction"], "approval");
    }
}
