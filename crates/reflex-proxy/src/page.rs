//! A session's part of the annotation page: its turns, as the developer's browser shows them. The
//! page itself is Reflex's daemon's, one for every session on this machine ([`crate::board`]);
//! it asks each session for its turns on the session's socket (`GET /v1/page/state`) and hands
//! it the answers given to them (`POST /v1/page/answer`).
//!
//! The proxy reports new turns ([`Page::started`]). The next request carries the previous
//! reply in its conversation history. Only labels and turn metadata go to the Edgee API.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use hyper::StatusCode;
use serde::Deserialize;
use serde_json::{json, Value};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use crate::turns::{Pending, Prompt, RequestId};
use crate::{Answer, Label};

/// How many turns each session keeps for the browser.
const KEPT: usize = 50;

/// The longest text shown of a message or a reply.
const MAX_TEXT: usize = 20_000;

const SAVE_TIMEOUT: Duration = Duration::from_secs(20);

/// How long an answer given before the gateway answered the turn's request waits for its id.
const REQUEST_WAIT: Duration = Duration::from_secs(10);

/// Identifies the client that saved an answer.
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

/// An authenticated client and the annotation endpoint for this launch.
pub struct Api {
    pub url: reqwest::Url,
    pub client: reqwest::Client,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Given {
    turn_id: String,
    field: String,
    value: String,
}

struct Turn {
    id: String,
    /// Unique in the session: the API keys a turn's annotations by launch and millisecond.
    started: OffsetDateTime,
    started_at: String,
    prompt: Arc<Prompt>,
    label: Pending,
    request: RequestId,
    reply: Option<String>,
    answers: BTreeMap<String, String>,
}

pub struct Page {
    /// The agent's name, as the page writes it.
    agent: String,
    turn_counter: AtomicUsize,
    api: Api,
    turns: Mutex<VecDeque<Turn>>,
}

impl Page {
    pub fn new(api: Api, agent: &str) -> Self {
        Self {
            agent: agent.to_owned(),
            turn_counter: AtomicUsize::new(0),
            api,
            turns: Mutex::default(),
        }
    }

    /// Keep the same label and request ID handles as the proxy: both can arrive later.
    pub(crate) fn started(&self, prompt: Arc<Prompt>, label: Pending, request: RequestId) {
        let mut turns = self.turns.lock().unwrap();
        let now = OffsetDateTime::now_utc();
        // The API keys a turn by its millisecond: turns of one session never share one.
        let Ok(mut started) = now.replace_millisecond(now.millisecond()) else {
            return;
        };
        if let Some(last) = turns.back().map(|turn| turn.started) {
            started = started.max(last + time::Duration::milliseconds(1));
        }
        let Ok(started_at) = started.format(&Rfc3339) else {
            return;
        };
        if let Some(reply) = &prompt.reply {
            let mut matches = turns.iter_mut().filter(|turn| prompt.follows(&turn.prompt));
            // An old request outside the retry window can have multiple page entries.
            if let (Some(turn), None) = (matches.next(), matches.next()) {
                turn.reply = Some(cut(reply));
            }
        }
        if turns.len() == KEPT {
            turns.pop_front();
        }
        let id = self.turn_counter.fetch_add(1, Ordering::Relaxed);
        turns.push_back(Turn {
            id: format!("turn-{id}"),
            started,
            started_at,
            prompt,
            label,
            request,
            reply: None,
            answers: BTreeMap::new(),
        });
    }

    pub(crate) fn view(&self) -> Value {
        let turns = self.turns.lock().unwrap();
        let turns: Vec<Value> = turns
            .iter()
            .map(|turn| {
                let label = turn.label.borrow();
                let (reflex, suggested) = match label.as_ref() {
                    None => ("reading", None),
                    Some(Ok(label)) => ("ready", Some(Suggested::from(label))),
                    Some(Err(_)) => ("none", None),
                };
                json!({
                    "id": turn.id,
                    "startedAt": turn.started_at,
                    "follows": turn.prompt.previous.is_some(),
                    "message": cut(&turn.prompt.text),
                    "before": turn.prompt.reply.as_deref().map(cut),
                    "reply": turn.reply,
                    "reflex": reflex,
                    "suggested": suggested.map(|s| s.fields).unwrap_or_default(),
                    "answers": turn.answers,
                })
            })
            .collect();
        let mut state = json!({"agent": self.agent});
        state["turns"] = Value::Array(turns);
        state
    }

    /// The board refreshes all sessions after a save, so only acknowledge the write here.
    pub(crate) async fn give(&self, body: &[u8]) -> (StatusCode, Value) {
        let Ok(given) = serde_json::from_slice::<Given>(body) else {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({"detail": "Expected a turn, a field and a value"}),
            );
        };
        match self.answer(given).await {
            Ok(()) => (StatusCode::OK, json!({})),
            Err(e) => (StatusCode::BAD_GATEWAY, json!({"detail": format!("{e:#}")})),
        }
    }

    /// Only show a saved answer after the API confirms it.
    async fn answer(&self, given: Given) -> Result<()> {
        let Given {
            turn_id,
            field,
            value,
        } = given;
        if !allowed(&field, &value) {
            bail!("Unknown {field}: {value}");
        }
        let request = {
            let turns = self.turns.lock().unwrap();
            let turn = turns
                .iter()
                .find(|t| t.id == turn_id)
                .context("This turn is no longer in the session")?;
            turn.request.clone()
        };
        // An answer can come before the gateway answered: its id links the answer to the turn's
        // usage row, a better match than the time.
        request.wait(REQUEST_WAIT).await;
        let args = {
            let turns = self.turns.lock().unwrap();
            let turn = turns
                .iter()
                .find(|t| t.id == turn_id)
                .context("This turn is no longer in the session")?;
            Self::arguments(turn, &field, &value)
        };
        self.save(args).await?;
        let mut turns = self.turns.lock().unwrap();
        if let Some(turn) = turns.iter_mut().find(|t| t.id == turn_id) {
            turn.answers.insert(field, value);
        }
        Ok(())
    }

    fn arguments(turn: &Turn, field: &str, value: &str) -> Value {
        let mut args = json!({
            "turn_started_at": turn.started_at,
            "mod_version": VERSION,
        });
        args[field] = json!(value);
        if let Some(id) = turn.request.get() {
            args["request_id"] = Value::String(id);
        }
        if let Some(Ok(label)) = turn.label.borrow().as_ref() {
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
                args["local_reflex"] = reflex;
            }
        }
        args
    }

    async fn save(&self, answer: Value) -> Result<()> {
        let response = self
            .api
            .client
            .post(self.api.url.clone())
            .timeout(SAVE_TIMEOUT)
            .json(&answer)
            .send()
            .await
            .map_err(|e| anyhow!("Edgee could not be reached: {}", e.without_url()))?;
        let status = response.status();
        if status == StatusCode::NO_CONTENT {
            return Ok(());
        }
        if status == StatusCode::UNAUTHORIZED {
            bail!("Your Edgee login expired. Run `edgee auth login`, then launch again");
        }
        if let Ok(body) = response.json::<Value>().await {
            if let Some(message) = body["error"]["message"].as_str() {
                bail!("{message}");
            }
        }
        bail!("Edgee did not confirm the answer ({status})")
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

#[cfg(all(test, unix))]
mod tests {
    use bytes::Bytes;
    use http_body_util::{BodyExt, Full};
    use hyper::body::Incoming;
    use hyper::header::{HeaderMap, AUTHORIZATION};
    use hyper::{Request, Response};

    use super::*;
    use crate::board::Board;
    use crate::proxy::Proxy;
    use crate::session::{Session, Simulated};

    type Seen = Arc<Mutex<Vec<(hyper::http::request::Parts, Value)>>>;
    const SAVED: (StatusCode, &str) = (StatusCode::NO_CONTENT, "");

    async fn server((status, body): (StatusCode, &'static str)) -> (String, Seen) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let kept = seen.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let seen = seen.clone();
                tokio::spawn(async move {
                    let service = hyper::service::service_fn(move |r: Request<Incoming>| {
                        let seen = seen.clone();
                        async move {
                            let (parts, sent) = r.into_parts();
                            let sent = sent.collect().await.unwrap().to_bytes();
                            let sent = serde_json::from_slice(&sent).unwrap_or(Value::Null);
                            seen.lock().unwrap().push((parts, sent));
                            Ok::<_, std::convert::Infallible>(
                                Response::builder()
                                    .status(status)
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

    /// Serve one session under lease `s1`, keeping its private directory until shutdown.
    async fn board(api: Api, agent: &str) -> (Session, String) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let board = Board::new(&format!("http://{}", listener.local_addr().unwrap()));
        let url = board.url();
        let page = Page::new(api, agent);
        let session = Session::ready(Simulated).with_page(page);
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("reflex.sock");
        let unix = tokio::net::UnixListener::bind(&socket).unwrap();
        tokio::spawn(session.clone().serve_unix(unix));
        tokio::spawn(async move {
            let _dir = dir;
            board
                .serve(listener, move || vec![("s1".to_string(), socket.clone())])
                .await;
        });
        (session, url)
    }

    fn annotation_api(base: &str, launch: &str) -> Api {
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, "Bearer me".parse().unwrap());
        Api {
            url: format!("{base}/v1/organizations/org/launch-sessions/{launch}/turn-annotations")
                .parse()
                .unwrap(),
            client: reqwest::Client::builder()
                .default_headers(headers)
                .build()
                .unwrap(),
        }
    }

    /// A Claude Code request through the proxy, its page and what the gateway and API saw.
    async fn session(api_answer: (StatusCode, &'static str)) -> (String, Seen, Seen) {
        let (gateway, forwarded) = server((StatusCode::OK, "{}")).await;
        let (api, saved) = server(api_answer).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let api = annotation_api(&api, "sess-1");
        let (session, url) = board(api, "Claude Code").await;
        tokio::spawn(Proxy::new(&gateway, session).unwrap().serve(listener));
        reqwest::Client::new()
            .post(format!("{origin}/v1/messages"))
            .json(&json!({"tools": [{"name": "Bash"}],
                "messages": [{"role": "user", "content": "fix the login bug"}]}))
            .send()
            .await
            .unwrap();
        (url, forwarded, saved)
    }

    fn request(url: &str, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let (origin, token) = url.split_once("/#").unwrap();
        reqwest::Client::new()
            .request(method, format!("{origin}{path}"))
            .bearer_auth(token)
    }

    async fn state(url: &str) -> Value {
        let state = request(url, reqwest::Method::GET, "/state")
            .send()
            .await
            .unwrap();
        state.json().await.unwrap()
    }

    async fn answer(url: &str, field: &str, value: &str) -> reqwest::Response {
        request(url, reqwest::Method::POST, "/answer")
            .json(&json!({"turnId": "s1:turn-0", "field": field, "value": value}))
            .send()
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_claude_request_is_annotated_from_the_proxy_alone() {
        let (url, forwarded, saved) = session(SAVED).await;
        assert_eq!(
            forwarded.lock().unwrap()[0].0.headers["x-edgee-annotate"],
            "1"
        );
        let shown = state(&url).await;
        let turn = &shown["turns"][0];
        assert_eq!(turn["message"], "fix the login bug");
        assert_eq!(turn["agent"], "Claude Code");
        assert_eq!(turn["suggested"]["task_type"], "debugging");

        assert_eq!(answer(&url, "task_type", "backend").await.status(), 200);
        {
            let saved = saved.lock().unwrap();
            let (request, args) = &saved[0];
            assert_eq!(request.method, "POST");
            assert_eq!(request.headers[AUTHORIZATION], "Bearer me");
            assert_eq!(
                request.uri.path(),
                "/v1/organizations/org/launch-sessions/sess-1/turn-annotations"
            );
            assert_eq!(args["turn_started_at"], turn["startedAt"]);
            assert_eq!(args["request_id"], "req-1");
            assert_eq!(args["task_type"], "backend");
            assert_eq!(
                args["suggested"],
                json!({"task_type": {"value": "debugging", "source": "reflex"}})
            );
            assert_eq!(args["local_reflex"]["tier"], "low");
            assert_eq!(args["local_reflex"]["taskType"], "debugging");
            assert!(!args.to_string().contains("login bug"), "labels only");
        }

        assert_eq!(
            state(&url).await["turns"][0]["answers"]["task_type"],
            "backend"
        );
    }

    #[tokio::test]
    async fn one_page_shows_every_session_and_answers_each_in_its_own() {
        let (api, saved) = server(SAVED).await;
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
            let page = Page::new(annotation_api(&api, &format!("sess-{lease}")), agent);
            let prompt = Prompt::from_api(
                crate::turns::Api::Messages,
                br#"{"tools":[{"name":"Bash"}],"messages":[{"role":"user","content":"fix it"}]}"#,
                None,
            )
            .unwrap();
            let (_, label) = tokio::sync::watch::channel(None);
            let request = RequestId::default();
            request.set(&format!("req-{lease}"));
            page.started(Arc::new(prompt), label, request);
            page.turns.lock().unwrap()[0].started_at = started_at.into();
            let session = Session::ready(Simulated).with_page(page);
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
        assert_eq!(ids, ["b:turn-0", "a:turn-0"]);
        assert_eq!(turns[0]["agent"], "Codex");

        let answered = request(&url, reqwest::Method::POST, "/answer")
            .json(&json!({"turnId": turns[0]["id"], "field": "tier", "value": "high"}))
            .send()
            .await
            .unwrap();
        assert_eq!(answered.status(), 200);
        let after: Value = answered.json().await.unwrap();
        assert_eq!(after["turns"][0]["answers"]["tier"], "high");
        assert_eq!(after["turns"][1]["answers"], json!({}));
        assert_eq!(
            saved.lock().unwrap()[0].0.uri.path(),
            "/v1/organizations/org/launch-sessions/sess-b/turn-annotations"
        );

        let gone = request(&url, reqwest::Method::POST, "/answer")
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
        let (url, _, _) = session((
            StatusCode::NOT_FOUND,
            r#"{"error":{"message":"Session not found"}}"#,
        ))
        .await;
        let response = answer(&url, "tier", "high").await;
        assert_eq!(response.status(), 502);
        let said: Value = response.json().await.unwrap();
        assert_eq!(said["detail"], "Session not found");
        assert_eq!(state(&url).await["turns"][0]["answers"], json!({}));
    }

    #[tokio::test]
    async fn turns_of_one_session_never_share_a_millisecond() {
        let page = Page::new(annotation_api("http://127.0.0.1:1", "sess-1"), "Codex");
        for _ in 0..3 {
            let prompt = Prompt::from_request(
                br#"{"tools":[{"name":"Bash"}],"messages":[{"role":"user","content":"go"}]}"#,
            );
            let (_, label) = tokio::sync::watch::channel(None);
            page.started(Arc::new(prompt.unwrap()), label, RequestId::default());
        }
        let turns = page.turns.lock().unwrap();
        assert!(turns
            .iter()
            .zip(turns.iter().skip(1))
            .all(|(a, b)| a.started < b.started));
    }

    #[tokio::test]
    async fn an_answer_before_the_gateway_answered_waits_for_its_request_id() {
        let (api, saved) = server(SAVED).await;
        let page = Arc::new(Page::new(annotation_api(&api, "sess-1"), "Codex"));
        let prompt = Prompt::from_request(
            br#"{"tools":[{"name":"Bash"}],"messages":[{"role":"user","content":"go"}]}"#,
        );
        let (_, label) = tokio::sync::watch::channel(None);
        let request = RequestId::default();
        page.started(Arc::new(prompt.unwrap()), label, request.clone());
        let answered = tokio::spawn({
            let page = page.clone();
            async move {
                page.give(br#"{"turnId":"turn-0","field":"tier","value":"high"}"#)
                    .await
            }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(saved.lock().unwrap().is_empty(), "waits for the id");
        request.set("req-late");
        assert_eq!(answered.await.unwrap().0, StatusCode::OK);
        assert_eq!(saved.lock().unwrap()[0].1["request_id"], "req-late");
    }

    #[tokio::test]
    async fn a_login_page_or_expired_token_does_not_confirm_a_save() {
        for reply in [
            (StatusCode::OK, "<html>Login</html>"),
            (StatusCode::UNAUTHORIZED, ""),
        ] {
            let (url, _, _) = session(reply).await;
            let response = answer(&url, "tier", "high").await;
            assert_eq!(response.status(), 502);
            assert_eq!(state(&url).await["turns"][0]["answers"], json!({}));
        }
    }

    #[tokio::test]
    async fn reading_and_answering_require_this_daemons_token() {
        let (url, _, saved) = session(SAVED).await;
        let (origin, _) = url.split_once("/#").unwrap();
        let other = Board::new(origin).url();
        let client = reqwest::Client::new();
        let read = "/state";
        for get in [
            client.get(format!("{origin}{read}")),
            request(&other, reqwest::Method::GET, read),
        ] {
            assert_eq!(get.send().await.unwrap().status(), 401);
        }
        let body = json!({"turnId": "s1:turn-0", "field": "tier", "value": "low"});
        for post in [
            client.post(format!("{origin}/answer")),
            request(&other, reqwest::Method::POST, "/answer"),
        ] {
            assert_eq!(post.json(&body).send().await.unwrap().status(), 401);
        }
        assert!(saved.lock().unwrap().is_empty());
        assert_eq!(state(&url).await["turns"][0]["answers"], json!({}));
    }

    #[tokio::test]
    async fn answers_only_its_host_and_origin() {
        let (url, forwarded, saved) = session(SAVED).await;
        let client = reqwest::Client::new();
        let (origin, _) = url.split_once("/#").unwrap();
        assert_eq!(reqwest::get(&url).await.unwrap().status(), 200);
        assert_eq!(
            reqwest::get(format!("{origin}/nothing"))
                .await
                .unwrap()
                .status(),
            404
        );
        let rebound = client.get(&url).header("host", "evil.example").send();
        assert_eq!(rebound.await.unwrap().status(), 404);
        let body = json!({"turnId": "s1:turn-0", "field": "tier", "value": "low"});
        let post = || request(&url, reqwest::Method::POST, "/answer");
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
    async fn repeated_prompts_keep_separate_answers_but_retries_share_the_first_request_id() {
        let (url, saved) = server(SAVED).await;
        let api = annotation_api(&url, "sess-1");
        let (session, url) = board(api, "Claude Code").await;
        let mut messages = Vec::new();
        for id in ["first", "second", "third"] {
            messages.push(json!({"role": "user", "content": "continue"}));
            let body = json!({"tools": [{"name": "Bash"}], "messages": messages}).to_string();
            for attempt in [id, "retry"] {
                let (_, request) = session
                    .observe(crate::turns::Api::Messages, body.as_bytes(), false, None)
                    .unwrap();
                request.set(attempt);
            }
            messages.push(json!({"role": "assistant", "content": "Done."}));
        }

        let shown = state(&url).await;
        let turns = shown["turns"].as_array().unwrap();
        assert_eq!(turns.len(), 3);
        let answered = request(&url, reqwest::Method::POST, "/answer")
            .json(&json!({"turnId": turns[2]["id"], "field": "tier", "value": "low"}))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(answered["turns"][1]["answers"], json!({}));
        assert_eq!(answered["turns"][2]["answers"]["tier"], "low");
        assert_eq!(saved.lock().unwrap()[0].1["request_id"], "third");
    }

    #[test]
    fn identical_openers_require_a_unique_match_in_the_right_conversation() {
        let page = Page::new(annotation_api("http://127.0.0.1:1", "sess-1"), "Codex");
        let start = |conversation: &str, input: &Value| {
            let body = json!({
                "tools": [{"type": "function"}], "conversation": conversation, "input": input
            });
            let prompt = Prompt::from_api(
                crate::turns::Api::Responses,
                body.to_string().as_bytes(),
                None,
            )
            .unwrap();
            let (_, label) = tokio::sync::watch::channel(None);
            page.started(Arc::new(prompt), label, RequestId::default());
        };
        let first = json!([{"role": "user", "content": "Fix the bug"}]);
        let follow_up = json!([
            {"role": "user", "content": "Fix the bug"},
            {"role": "assistant", "content": "Fixed."},
            {"role": "user", "content": "Thanks"}
        ]);
        start("a", &first);
        start("b", &first);
        start("b", &first);
        start("a", &follow_up);
        start("b", &follow_up);
        let shown = page.view();
        assert_eq!(shown["turns"][0]["reply"], "Fixed.");
        assert!(shown["turns"][1]["reply"].is_null());
        assert!(shown["turns"][2]["reply"].is_null());
    }

    #[tokio::test]
    async fn a_reply_belongs_to_the_matching_history_not_the_latest_matching_text() {
        let api = annotation_api("http://127.0.0.1:1", "sess-1");
        let (session, url) = board(api, "Claude Code").await;
        let send = |topic: &str, reply: Option<&str>| {
            let mut messages = vec![
                json!({"role": "user", "content": topic}),
                json!({"role": "assistant", "content": "Ready."}),
                json!({"role": "user", "content": "Fix the bug"}),
            ];
            if let Some(reply) = reply {
                messages.push(json!({"role": "assistant", "content": reply}));
                messages.push(json!({"role": "user", "content": "Thanks"}));
            }
            let body = json!({"tools": [{"name": "Bash"}], "messages": messages});
            session
                .observe(
                    crate::turns::Api::Messages,
                    body.to_string().as_bytes(),
                    false,
                    None,
                )
                .unwrap();
        };
        send("Login", None);
        send("Checkout", None);
        send("Login", Some("Fixed login."));
        // The proxy never saw the original turn in this third conversation.
        send("Search", Some("Fixed search."));

        let shown = state(&url).await;
        let turns = shown["turns"].as_array().unwrap();
        assert_eq!(turns[0]["reply"], "Fixed login.");
        assert!(turns[1]["reply"].is_null());
        assert_eq!(turns[3]["before"], "Fixed search.");
    }

    #[tokio::test]
    async fn lists_new_main_turns_and_fills_in_the_previous_reply() {
        let (gateway, _) = server((StatusCode::OK, "{}")).await;
        let (api, saved) = server(SAVED).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let api = annotation_api(&api, "sess-1");
        let (session, url) = board(api, "Codex").await;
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

        let shown = state(&url).await;
        let turns = shown["turns"].as_array().unwrap();
        assert_eq!(turns.len(), 2, "{shown}");
        assert_eq!(turns[0]["message"], "fix the login bug");
        assert_eq!(turns[0]["reply"], "Fixed.");
        assert_eq!(turns[0]["follows"], false);
        assert_eq!(turns[1]["message"], "thanks");
        assert_eq!(turns[1]["follows"], true);
        assert_eq!(turns[1]["suggested"]["reaction"], "approval");

        let answered = request(&url, reqwest::Method::POST, "/answer")
            .json(&json!({"turnId": turns[1]["id"], "field": "reaction", "value": "approval"}))
            .send()
            .await
            .unwrap();
        assert_eq!(answered.status(), 200);
        let after: Value = answered.json().await.unwrap();
        assert_eq!(after["turns"][1]["answers"]["reaction"], "approval");
        let saved = saved.lock().unwrap();
        let args = &saved[0].1;
        assert_eq!(args["turn_started_at"], turns[1]["startedAt"]);
        assert_eq!(args["request_id"], "req-1");
        assert_eq!(args["reaction"], "approval");
    }
}
