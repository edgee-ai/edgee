//! The session's local proxy: `edgee launch` points the agent at it, and it passes every request
//! on to the Edgee gateway, streaming the answer back. On the way it shows each model request
//! (Messages, Chat Completions, Responses, Gemini: [`Api`]) to Reflex ([`Session::observe`]),
//! which labels the turns the developer starts. A request that starts a turn waits for its label, at most
//! [`LABEL_BUDGET`], and carries it to the gateway in `x-edgee-reflex`
//! (`tier=…;confidence=…;task=…;reaction=…;run=…`); later, or without one, it goes without.
//! Only that one request of a turn waits: the tool loop's do not.
//!
//! Paths under `/_edgee/` are the annotation page's ([`crate::page`]) and never passed on.
//!
//! It listens on 127.0.0.1 only. The agent sends the gateway's headers (the Edgee key among
//! them) itself: the proxy adds only `x-edgee-reflex`, and `x-edgee-annotate` while the
//! developer annotates ([`Session::annotating`]), and keeps none.

use std::borrow::Cow;
use std::convert::Infallible;
use std::io::Read;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::header::{self, HeaderMap, HeaderName, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use serde_json::json;

use crate::session::Session;
use crate::turns::{wait, Api};
use crate::{clean, page, Answer, Label};

/// Longest a turn's first request waits for Reflex's label before going without it.
pub const LABEL_BUDGET: Duration = Duration::from_secs(3);

/// The header that carries a turn's label to the gateway.
const REFLEX_HEADER: &str = "x-edgee-reflex";

/// Marks an annotated session's requests independently of the local Reflex label.
const ANNOTATE_HEADER: &str = "x-edgee-annotate";

/// The gateway's id for a request's usage row, on its response.
const REQUEST_ID_HEADER: &str = "x-edgee-request-id";

/// What agents mark their subagents' requests with: Codex the first two, OpenCode the last.
const SUBAGENT_HEADERS: [&str; 3] = [
    "x-openai-subagent",
    "x-codex-parent-thread-id",
    "x-parent-session-id",
];

/// The largest request passed on: a long session with images stays far below it.
const MAX_BODY: usize = 256 << 20;

type Body = BoxBody<Bytes, Box<dyn std::error::Error + Send + Sync>>;

/// Headers about one connection, not the request: each hop sets its own.
const HOP_BY_HOP: [&str; 8] = [
    "connection",
    "keep-alive",
    "proxy-connection",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "upgrade",
];

/// A proxy to `gateway`: cheap to clone, every clone the same proxy.
#[derive(Clone)]
pub struct Proxy {
    gateway: String,
    client: reqwest::Client,
    reflex: Session,
}

impl Proxy {
    pub fn new(gateway: &str, reflex: Session) -> anyhow::Result<Self> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            // Bodies pass as they came, compressed or not.
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .no_zstd()
            .build()?;
        Ok(Self {
            gateway: gateway.trim_end_matches('/').to_string(),
            client,
            reflex,
        })
    }

    /// Serves connections from `listener` until the task is dropped.
    pub async fn serve(self, listener: tokio::net::TcpListener) {
        while let Ok((stream, _)) = listener.accept().await {
            let proxy = self.clone();
            tokio::spawn(async move {
                let service = hyper::service::service_fn(move |r| proxy.clone().forward(r));
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                    .await;
            });
        }
    }

    async fn forward(self, request: Request<Incoming>) -> Result<Response<Body>, Infallible> {
        let (parts, body) = request.into_parts();
        // The annotation page's requests stop here: their path holds its token.
        if parts.uri.path().starts_with(page::PREFIX) {
            let body = match Limited::new(body, page::MAX_BODY).collect().await {
                Ok(body) => body.to_bytes(),
                Err(_) => return Ok(error(StatusCode::PAYLOAD_TOO_LARGE, "request too large")),
            };
            let response = self.reflex.page(&parts, &body).await;
            return Ok(response.map(|b| Full::new(b).map_err(|e| match e {}).boxed()));
        }
        let body = match Limited::new(body, MAX_BODY).collect().await {
            Ok(body) => body.to_bytes(),
            Err(_) => return Ok(error(StatusCode::PAYLOAD_TOO_LARGE, "request too large")),
        };
        // Off (`/edgee annotate off`), the gateway is not told, and nothing is labelled unless
        // the organization runs Reflex for the session.
        let annotating = self.reflex.annotating();
        let labels = self.reflex.labels();
        let api = Api::of_path(parts.uri.path()).filter(|_| labels && parts.method == Method::POST);
        let turn = api.and_then(|api| {
            let json = decoded(&parts.headers, &body)?;
            let subagent = from_subagent(&parts.headers, &json);
            self.reflex.observe(api, &json, subagent)
        });
        let path = parts.uri.path_and_query().map_or("/", |p| p.as_str());
        let mut headers = parts.headers;
        strip(&mut headers);
        headers.remove(header::HOST);
        headers.remove(header::CONTENT_LENGTH);
        // Never the client's own: only a label Reflex gave this request, and the session's
        // annotation as the developer last set it.
        headers.remove(REFLEX_HEADER);
        headers.remove(ANNOTATE_HEADER);
        if annotating {
            headers.insert(ANNOTATE_HEADER, HeaderValue::from_static("1"));
        }
        let request = turn.as_ref().map(|(_, request)| request.clone());
        if let Some((label, _)) = turn {
            if let Some(Ok(label)) = wait(label, LABEL_BUDGET).await {
                if let Some(value) = reflex_header(&label) {
                    headers.insert(REFLEX_HEADER, value);
                }
            }
        }
        let sent = self
            .client
            .request(parts.method, format!("{}{path}", self.gateway))
            .headers(headers)
            .body(body)
            .send()
            .await;
        let response = match sent {
            Ok(response) => response,
            Err(e) => {
                return Ok(error(
                    StatusCode::BAD_GATEWAY,
                    &format!("Edgee gateway unreachable: {e}"),
                ))
            }
        };
        // The gateway's id for the turn's usage row, for the mod's annotation.
        if let Some(request) = request {
            if let Some(id) = response
                .headers()
                .get(REQUEST_ID_HEADER)
                .and_then(|v| v.to_str().ok())
            {
                request.set(id);
            }
        }
        let mut response: Response<reqwest::Body> = response.into();
        strip(response.headers_mut());
        Ok(response.map(|b| b.map_err(Into::into).boxed()))
    }
}

/// Whether a request says a subagent sent it. Agents that do not say are taken at their word:
/// their subagents' first messages read as the developer's.
fn from_subagent(headers: &HeaderMap, body: &[u8]) -> bool {
    SUBAGENT_HEADERS.iter().any(|h| headers.contains_key(*h)) || claude_subagent(body)
}

/// Claude Code marks a subagent's request in the attribution line that opens its system prompt.
fn claude_subagent(body: &[u8]) -> bool {
    const MARK: &str = "cc_is_subagent=true";
    if !body.windows(MARK.len()).any(|w| w == MARK.as_bytes()) {
        return false;
    }
    let body: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
    let marks = |text: &serde_json::Value| {
        text.as_str().is_some_and(|t| {
            t.trim_start().starts_with("x-anthropic-billing-header:") && t.contains(MARK)
        })
    };
    let system = &body["system"];
    marks(system)
        || system
            .as_array()
            .is_some_and(|blocks| blocks.iter().any(|b| marks(&b["text"])))
}

/// A label as `x-edgee-reflex` gives it: `tier=…;confidence=…;task=…;reaction=…;run=…`, each
/// field only when Reflex answered it. None without a tier.
fn reflex_header(label: &Label) -> Option<HeaderValue> {
    let choice = |question: &str| match label.answers.get(question) {
        Some(Answer::Choice { choice, .. }) => Some(clean(choice)),
        _ => None,
    };
    let Some(Answer::Capability {
        tier, confidence, ..
    }) = label.answers.get("capability")
    else {
        return None;
    };
    let mut fields = vec![
        format!("tier={}", clean(tier)),
        format!("confidence={:.2}", confidence.clamp(0.0, 1.0)),
    ];
    fields.extend(choice("task_type").map(|task| format!("task={task}")));
    fields.extend(choice("reaction_context").map(|reaction| format!("reaction={reaction}")));
    fields.push(format!("run={}", clean(&label.run)));
    HeaderValue::from_str(&fields.join(";")).ok()
}

/// Removes the hop-by-hop headers, and those the `connection` header names.
fn strip(headers: &mut HeaderMap) {
    let named: Vec<HeaderName> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .filter_map(|name| HeaderName::try_from(name.trim()).ok())
        .collect();
    for name in named {
        headers.remove(name);
    }
    for name in HOP_BY_HOP {
        headers.remove(name);
    }
    headers.remove(header::TRANSFER_ENCODING);
}

/// An error in the Messages API's shape, so Claude Code shows it as it shows the gateway's.
/// The request's JSON as the agent wrote it: Codex signed in with ChatGPT compresses its bodies.
/// The gateway gets the bytes unchanged; only Reflex reads them decoded. None for an encoding
/// this does not know, or a body that inflates past [`MAX_BODY`].
fn decoded<'a>(headers: &HeaderMap, body: &'a Bytes) -> Option<Cow<'a, [u8]>> {
    let encoding = headers
        .get(header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok());
    let reader: Box<dyn Read + '_> = match encoding.map(str::trim) {
        None | Some("" | "identity") => return Some(Cow::Borrowed(body)),
        Some("zstd") => Box::new(zstd::Decoder::new(&body[..]).ok()?),
        Some("gzip" | "x-gzip") => Box::new(flate2::read::GzDecoder::new(&body[..])),
        Some("deflate") => Box::new(flate2::read::ZlibDecoder::new(&body[..])),
        Some(_) => return None,
    };
    let mut json = Vec::new();
    reader
        .take(MAX_BODY as u64 + 1)
        .read_to_end(&mut json)
        .ok()?;
    (json.len() <= MAX_BODY).then_some(Cow::Owned(json))
}

fn error(status: StatusCode, message: &str) -> Response<Body> {
    let body = json!({"type": "error", "error": {"type": "api_error", "message": message}});
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(
            Full::new(Bytes::from(body.to_string()))
                .map_err(|e| match e {})
                .boxed(),
        )
        .expect("a valid response")
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use serde_json::Value;

    use super::*;

    /// A gateway that echoes what it got: method, path, a header, the body.
    async fn gateway(seen: Arc<Mutex<Vec<Value>>>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let seen = seen.clone();
                tokio::spawn(async move {
                    let service = hyper::service::service_fn(move |r: Request<Incoming>| {
                        let seen = seen.clone();
                        async move {
                            let key = r.headers().get("x-edgee-api-key").cloned();
                            let reflex = r.headers().get(REFLEX_HEADER).cloned();
                            let annotate = r.headers().get(ANNOTATE_HEADER).cloned();
                            let path = r.uri().to_string();
                            let body = r.into_body().collect().await.unwrap().to_bytes();
                            seen.lock().unwrap().push(json!({
                                "path": path,
                                "key": key.map(|k| k.to_str().unwrap().to_string()),
                                "reflex": reflex.map(|k| k.to_str().unwrap().to_string()),
                                "annotate": annotate.map(|k| k.to_str().unwrap().to_string()),
                                "body": String::from_utf8_lossy(&body),
                            }));
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(201)
                                    .header("x-request-id", "req-1")
                                    .header(REQUEST_ID_HEADER, "edgee-req-1")
                                    .body(Full::new(Bytes::from_static(b"event: done\n\n")))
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
        address
    }

    #[tokio::test]
    async fn passes_requests_and_answers_through() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let gateway = gateway(seen.clone()).await;
        let proxy = Proxy::new(&format!("{gateway}/"), Session::default()).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(proxy.serve(listener));

        let body =
            json!({"tools": [{"name": "Bash"}], "messages": [{"role": "user", "content": "hi"}]});
        let response = reqwest::Client::new()
            .post(format!("{address}/v1/messages?beta=true"))
            .header("x-edgee-api-key", "k")
            .header(REFLEX_HEADER, "tier=max")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 201);
        assert_eq!(response.headers()["x-request-id"], "req-1");
        assert_eq!(response.text().await.unwrap(), "event: done\n\n");
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0]["path"], "/v1/messages?beta=true");
        assert_eq!(seen[0]["key"], "k");
        // Not the client's: Reflex is still loading, so no label at all.
        assert_eq!(seen[0]["reflex"], Value::Null);
        assert_eq!(seen[0]["body"], body.to_string());
    }

    #[tokio::test]
    async fn an_unreachable_gateway_answers_an_api_error() {
        let proxy = Proxy::new("http://127.0.0.1:1", Session::default()).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(proxy.serve(listener));
        let response = reqwest::get(format!("{address}/v1/models")).await.unwrap();
        assert_eq!(response.status().as_u16(), 502);
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["type"], "error");
    }

    #[test]
    fn a_label_travels_as_one_header() {
        use std::collections::BTreeMap;

        let mut answers = BTreeMap::new();
        answers.insert(
            "capability".to_string(),
            Answer::Capability {
                score: 0.4,
                tier: "high".into(),
                confidence: 0.834,
                probabilities: vec![],
            },
        );
        answers.insert(
            "task_type".to_string(),
            Answer::Choice {
                choice: "backend".into(),
                confidence: 0.5,
                probabilities: BTreeMap::new(),
            },
        );
        let label = Label {
            run: "reflex-lite 2026;x".into(),
            answers,
            ms: 12.0,
            tokens: 40,
        };
        assert_eq!(
            reflex_header(&label).unwrap(),
            "tier=high;confidence=0.83;task=backend;run=reflex-lite2026x"
        );
        let mut no_tier = label;
        no_tier.answers.remove("capability");
        assert!(reflex_header(&no_tier).is_none());
    }

    /// The proxy in front of `gateway`, with `reflex` labelling.
    async fn proxy(gateway: &str, reflex: Session) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(Proxy::new(gateway, reflex).unwrap().serve(listener));
        address
    }

    async fn send(address: &str, body: &Value) {
        let response = reqwest::Client::new()
            .post(format!("{address}/v1/messages"))
            .json(body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 201);
    }

    fn turn_start() -> Value {
        json!({"tools": [{"name": "Bash"}], "messages": [
            {"role": "user", "content": "fix the login page"},
            {"role": "assistant", "content": [{"type": "text", "text": "Done."}]},
            {"role": "user", "content": "no, the button is wrong"}
        ]})
    }

    #[test]
    fn a_subagents_request_is_told_by_its_marks() {
        let none = HeaderMap::new();
        let mut codex = HeaderMap::new();
        codex.insert("x-openai-subagent", HeaderValue::from_static("review"));
        assert!(from_subagent(&codex, b"{}"));
        let line = "x-anthropic-billing-header: cc_version=2; cc_is_subagent=true;";
        let marked = json!({"system": [{"type": "text", "text": line}]}).to_string();
        assert!(from_subagent(&none, marked.as_bytes()));
        // The developer may talk about the mark.
        let quoted =
            json!({"system": "Be brief.", "messages": [{"role": "user", "content": line}]});
        assert!(!from_subagent(&none, quoted.to_string().as_bytes()));
    }

    #[tokio::test]
    async fn openai_and_gemini_agents_turns_are_labelled_too() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let gateway = gateway(seen.clone()).await;
        let reflex = Session::ready(crate::session::Simulated).labelling_always();
        let address = proxy(&gateway, reflex).await;
        let post = |path: &'static str, body: Value| {
            let address = address.clone();
            async move {
                let response = reqwest::Client::new()
                    .post(format!("{address}{path}"))
                    .json(&body)
                    .send()
                    .await
                    .unwrap();
                assert_eq!(response.status().as_u16(), 201);
            }
        };

        post(
            "/v1/chat/completions",
            json!({"tools": [{"type": "function"}], "messages": [
                {"role": "system", "content": "You are an agent."},
                {"role": "user", "content": "fix the login page"}
            ]}),
        )
        .await;
        post(
            "/v1/responses",
            json!({"tools": [{"type": "function"}], "input": [
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "add tests"}]}
            ]}),
        )
        .await;
        post(
            "/v1beta/models/gemini-3-pro:streamGenerateContent?alt=sse",
            json!({"tools": [{"functionDeclarations": []}], "contents": [
                {"role": "user", "parts": [{"text": "rename the module"}]}
            ]}),
        )
        .await;
        // A tool's result continues the turn.
        post(
            "/v1/chat/completions",
            json!({"tools": [{"type": "function"}], "messages": [
                {"role": "user", "content": "fix the login page"},
                {"role": "assistant", "tool_calls": [{"id": "a"}]},
                {"role": "tool", "tool_call_id": "a", "content": "ok"}
            ]}),
        )
        .await;

        let seen = seen.lock().unwrap().clone();
        for request in &seen[..3] {
            assert!(
                request["reflex"]
                    .as_str()
                    .is_some_and(|r| r.starts_with("tier=")),
                "{request}"
            );
        }
        assert_eq!(seen[3]["reflex"], Value::Null);
    }

    #[tokio::test]
    async fn a_compressed_request_is_labelled_and_forwarded_as_sent() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let gateway = gateway(seen.clone()).await;
        let reflex = Session::ready(crate::session::Simulated).labelling_always();
        let address = proxy(&gateway, reflex).await;
        let body = json!({"input": [
            {"type": "additional_tools", "tools": [{"type": "function"}]},
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "add tests"}]}
        ]});
        let compressed = zstd::encode_all(body.to_string().as_bytes(), 0).unwrap();
        let response = reqwest::Client::new()
            .post(format!("{address}/v1/responses"))
            .header("content-encoding", "zstd")
            .body(compressed.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 201);

        let seen = seen.lock().unwrap().clone();
        assert!(
            seen[0]["reflex"]
                .as_str()
                .is_some_and(|r| r.starts_with("tier=")),
            "{}",
            seen[0]
        );
        assert_eq!(
            seen[0]["body"],
            String::from_utf8_lossy(&compressed).as_ref()
        );
    }

    #[tokio::test]
    async fn a_turns_first_request_carries_reflexs_label_and_the_tool_loop_does_not() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let gateway = gateway(seen.clone()).await;
        let reflex = Session::ready(crate::session::Simulated);
        let address = proxy(&gateway, reflex.clone()).await;

        send(&address, &turn_start()).await;
        let mut tool_loop = turn_start();
        tool_loop["messages"].as_array_mut().unwrap().extend([
            json!({"role": "assistant", "content": [{"type": "tool_use", "id": "a"}]}),
            json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "a"}]}),
        ]);
        send(&address, &tool_loop).await;

        let seen = seen.lock().unwrap().clone();
        assert_eq!(
            seen[0]["reflex"],
            "tier=low;confidence=0.75;task=frontend;reaction=correction;run=simulated"
        );
        assert_eq!(seen[1]["reflex"], Value::Null);
    }

    /// Asks the session's mod socket `path` for `body`, as the mod does.
    #[cfg(unix)]
    async fn ask_socket(socket: &std::path::Path, path: &str, body: Value) -> Value {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mut stream = tokio::net::UnixStream::connect(socket).await.unwrap();
        let body = body.to_string();
        let request = format!(
            "POST {path} HTTP/1.1\r\nhost: reflex\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        serde_json::from_str(response.split("\r\n\r\n").nth(1).unwrap()).unwrap()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_mod_gets_its_turns_label_and_the_gateways_request_id() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let gateway = gateway(seen.clone()).await;
        let reflex = Session::ready(crate::session::Simulated);
        let address = proxy(&gateway, reflex.clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("reflex.sock");
        tokio::spawn(
            reflex
                .clone()
                .serve_unix(tokio::net::UnixListener::bind(&socket).unwrap()),
        );

        send(&address, &turn_start()).await;
        let label = ask_socket(
            &socket,
            "/v1/turn",
            json!({"text": "no, the button is wrong", "turnId": "turn-1"}),
        )
        .await;
        assert_eq!(label["run"], "simulated");
        let request = ask_socket(&socket, "/v1/turn/request", json!({"turnId": "turn-1"})).await;
        assert_eq!(request["requestId"], "edgee-req-1");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn annotation_off_stops_labelling_and_marking_the_session() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let gateway = gateway(seen.clone()).await;
        let reflex = Session::ready(crate::session::Simulated);
        let address = proxy(&gateway, reflex.clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("reflex.sock");
        tokio::spawn(
            reflex
                .clone()
                .serve_unix(tokio::net::UnixListener::bind(&socket).unwrap()),
        );

        send(&address, &turn_start()).await;
        let off = ask_socket(&socket, "/v1/annotate", json!({"on": false})).await;
        assert_eq!(off["on"], false);
        let mut next = turn_start();
        next["messages"]
            .as_array_mut()
            .unwrap()
            .push(json!({"role": "user", "content": "now the footer"}));
        send(&address, &next).await;
        ask_socket(&socket, "/v1/annotate", json!({"on": true})).await;
        send(&address, &next).await;

        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen[0]["annotate"], "1");
        assert!(seen[0]["reflex"].is_string(), "on: labelled");
        assert_eq!(seen[1]["annotate"], Value::Null, "off: not marked");
        assert_eq!(seen[1]["reflex"], Value::Null, "off: not labelled");
        assert_eq!(seen[2]["annotate"], "1", "on again");
    }

    #[tokio::test]
    async fn an_organization_running_reflex_labels_sessions_nobody_annotates() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let gateway = gateway(seen.clone()).await;
        let reflex = Session::ready(crate::session::Simulated)
            .labelling_always()
            .annotated(false);
        let address = proxy(&gateway, reflex).await;
        send(&address, &turn_start()).await;
        let seen = seen.lock().unwrap().clone();
        assert!(seen[0]["reflex"].is_string(), "labelled");
        assert_eq!(seen[0]["annotate"], Value::Null, "not annotated");
    }

    /// Simulated, too slow for the budget.
    struct Slow;

    impl crate::session::Labeller for Slow {
        fn run(&self) -> &str {
            "slow"
        }

        fn questions(&self) -> Vec<String> {
            crate::session::Simulated.questions()
        }

        fn label(&self, ask: &crate::Ask) -> anyhow::Result<Label> {
            std::thread::sleep(LABEL_BUDGET * 3);
            crate::session::Simulated.label(ask)
        }
    }

    #[tokio::test]
    async fn a_late_label_lets_the_request_go_without_it() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let gateway = gateway(seen.clone()).await;
        let address = proxy(&gateway, Session::ready(Slow)).await;
        let started = std::time::Instant::now();
        send(&address, &turn_start()).await;
        assert!(
            started.elapsed() < LABEL_BUDGET * 3,
            "waited past the budget"
        );
        assert_eq!(seen.lock().unwrap()[0]["reflex"], Value::Null);
    }
}
