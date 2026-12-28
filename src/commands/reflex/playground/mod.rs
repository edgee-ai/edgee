//! Browser-only playground. The embedded UI comes from the edgee/reflex-code Space
//! (c5b9ee0), with local runtime information in place of its hosting instructions.

use std::convert::Infallible;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use bytes::Bytes;
use console::style;
use http::{header, Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;

use crate::reflex::{self, Answer, Ask, Bundle, Label, Reads, SessionDevice};

#[derive(Debug, clap::Args)]
pub(super) struct Options {
    /// Use a specific Reflex Code bundle folder instead of the installed default
    #[arg(long)]
    model: Option<PathBuf>,
    /// Listen on this local port (default: choose a free port)
    #[arg(long, default_value_t = 0, hide_default_value = true)]
    port: u16,
    /// Print the URL without opening a browser
    #[arg(long)]
    no_open: bool,
}

const PREVIOUS: &str =
    "Fix the checkout bug that charges customers twice when a request times out.";
const REPLY: &str = "I added an idempotency key to the payment handler. The tests pass.";
const MESSAGES: [&str; 2] = [
    "That fixed it. Can you add a regression test?",
    "It still charges the customer twice when the request times out. Fix it.",
];

#[derive(Deserialize)]
struct Input {
    text: String,
    #[serde(default)]
    previous: String,
    #[serde(default)]
    reply: String,
}

impl Input {
    fn valid(&self) -> bool {
        !self.text.trim().is_empty()
            && self.text.chars().count() <= 1200
            && self.previous.chars().count() <= 600
            && self.reply.chars().count() <= 800
    }

    fn preset(&self) -> Option<usize> {
        if self.previous != PREVIOUS || self.reply != REPLY {
            return None;
        }
        MESSAGES.iter().position(|&s| s == self.text)
    }

    fn ask(&self) -> Ask<'_> {
        Ask {
            text: &self.text,
            previous: (!self.previous.is_empty()).then_some(&self.previous),
            reply: (!self.reply.is_empty()).then_some(&self.reply),
            questions: None,
        }
    }
}

// The Space's default example policy. The browser recalculates it when the switch changes.
fn prediction(label: Label, hardware: &str, preset: bool) -> Value {
    let demanding = matches!(label.answers.get("capability"),
        Some(Answer::Capability { tier, .. }) if matches!(tier.as_str(), "high" | "max"));
    let correction = matches!(label.answers.get("reaction_context"),
        Some(Answer::Choice { choice, .. }) if choice == "correction");
    json!({
        "signals": label.answers,
        "hardware": hardware,
        "ms": label.ms,
        "preset": preset,
        "route": if demanding || correction { "strong" } else { "standard" }
    })
}

struct Playground {
    authority: String,
    hardware: &'static str,
    model: Bundle,
    page: Bytes,
    presets: [Value; 2],
    inference: Arc<Semaphore>,
}

impl Playground {
    fn load(dir: PathBuf, authority: String) -> Result<Self> {
        let (device, dtype) = SessionDevice::from_env()?.resolve()?.context(
            "Reflex is disabled. Unset EDGEE_REFLEX_DEVICE or set it to cpu to run the playground.",
        )?;
        let hardware = if device.is_cpu() { "CPU" } else { "GPU" };
        let manifest = reflex::Manifest::read(&dir).with_context(|| {
            format!(
                "Cannot open the model in {}. Use --model with a Reflex bundle folder or run `edgee reflex pull`.",
                dir.display()
            )
        })?;
        let has = |name: &str, reads| {
            manifest
                .questions
                .iter()
                .any(|q| q.name == name && q.reads == reads)
        };
        ensure!(
            manifest.capability.question == "capability"
                && manifest.capability.tiers == ["low", "medium", "high", "max"]
                && has("capability", Reads::Message)
                && has("task_type", Reads::Message)
                && has("reaction_context", Reads::Exchange),
            "This bundle lacks the signals the playground needs. Install Reflex Code with `edgee reflex pull hf://edgee/reflex-code`."
        );
        eprintln!(
            "  Loading {} on {hardware} and classifying the examples…",
            manifest.display_name()
        );
        let model = Bundle::load(&dir, &device, dtype)
            .context("Could not load Reflex. Run `edgee reflex check` to diagnose the model.")?;
        let classify = |text| {
            model
                .label(&Ask {
                    text,
                    previous: Some(PREVIOUS),
                    reply: Some(REPLY),
                    questions: None,
                })
                .map(|label| prediction(label, hardware, true))
        };
        let [a, b] = MESSAGES.map(classify);
        let presets = [a?, b?];
        let examples = json!({
            "model": manifest.display_name(),
            "version": manifest.version,
            "previous": PREVIOUS,
            "reply": REPLY,
            "turns": [
                {"text": MESSAGES[0], "result": presets[0]},
                {"text": MESSAGES[1], "result": presets[1]},
            ],
        });
        // A custom bundle's metadata is untrusted, even inside a JSON script element.
        let page = include_str!("index.html").replace(
            "{{examples}}",
            &examples.to_string().replace('<', r"\u003c"),
        );
        Ok(Self {
            authority,
            hardware,
            model,
            page: page.into(),
            presets,
            inference: Arc::new(Semaphore::new(1)),
        })
    }

    async fn handle(self: Arc<Self>, request: Request<Incoming>) -> Reply {
        if !same_origin(&request, &self.authority) {
            return error(
                StatusCode::FORBIDDEN,
                "Open the local URL printed by the CLI.",
            );
        }
        match (request.method(), request.uri().path()) {
            (&Method::GET, "/") => response(
                StatusCode::OK,
                "text/html; charset=utf-8",
                self.page.clone(),
            ),
            (&Method::GET, path) => asset(path),
            (&Method::POST, "/classify") => self.classify(request).await,
            _ => error(StatusCode::NOT_FOUND, "Not found."),
        }
    }

    async fn classify(self: Arc<Self>, request: Request<Incoming>) -> Reply {
        let content_type = request
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        if !content_type
            .split(';')
            .next()
            .is_some_and(|s| s.trim().eq_ignore_ascii_case("application/json"))
        {
            return error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "Expected JSON.");
        }
        let Ok(body) = Limited::new(request.into_body(), 40_000).collect().await else {
            return error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Shorten your example and try again.",
            );
        };
        let input = match serde_json::from_slice::<Input>(&body.to_bytes()) {
            Ok(input) if input.valid() => input,
            _ => {
                return error(
                    StatusCode::BAD_REQUEST,
                    "Enter a developer message within the field limits.",
                )
            }
        };
        if let Some(i) = input.preset() {
            return json_response(StatusCode::OK, &self.presets[i]);
        }
        let Ok(permit) = self.inference.clone().try_acquire_owned() else {
            return error(
                StatusCode::TOO_MANY_REQUESTS,
                "Reflex is busy. Please retry in a moment.",
            );
        };
        // Keep the permit until inference finishes, even if the browser disconnects.
        let work = tokio::task::spawn_blocking(move || -> Result<Reply> {
            let _permit = permit;
            let tokens = self.model.input_tokens(&input.text)?
                + self.model.input_tokens(&input.previous)?
                + self.model.input_tokens(&input.reply)?;
            if tokens > 1000 {
                return Ok(error(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "Please shorten the conversation to 1,000 tokens or fewer.",
                ));
            }
            let label = self.model.label(&input.ask())?;
            Ok(json_response(
                StatusCode::OK,
                &prediction(label, self.hardware, false),
            ))
        });
        match work.await {
            Ok(Ok(reply)) => reply,
            _ => error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Classification failed. Run `edgee reflex check` to check the model.",
            ),
        }
    }
}

fn same_origin<B>(request: &Request<B>, authority: &str) -> bool {
    let headers = request.headers();
    headers
        .get(header::HOST)
        .is_some_and(|host| host == authority)
        && headers
            .get(header::ORIGIN)
            .is_none_or(|origin| origin == format!("http://{authority}").as_str())
}

type Reply = Response<Full<Bytes>>;

fn response(status: StatusCode, mime: &str, body: Bytes) -> Reply {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, mime)
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(
            header::CONTENT_SECURITY_POLICY,
            "default-src 'self'; frame-ancestors 'none'; base-uri 'none'; object-src 'none'",
        )
        .header(header::REFERRER_POLICY, "no-referrer")
        .body(Full::new(body))
        .expect("static response headers")
}

fn json_response(status: StatusCode, value: &Value) -> Reply {
    response(status, "application/json", value.to_string().into())
}

fn error(status: StatusCode, message: &str) -> Reply {
    json_response(status, &json!({"error":message}))
}

fn asset(path: &str) -> Reply {
    macro_rules! assets {
        ($($name:literal => $mime:literal),+ $(,)?) => {
            match path {
                $(concat!("/static/", $name) => response(StatusCode::OK, $mime,
                    Bytes::from_static(include_bytes!(concat!("static/", $name)))),)+
                _ => error(StatusCode::NOT_FOUND, "Not found."),
            }
        };
    }
    assets! {
        "playground.css" => "text/css",
        "playground.js" => "text/javascript",
        "edgee.svg" => "image/svg+xml",
        "reflex-italic-light.svg" => "image/svg+xml",
        "icon-reflex-italic-light.svg" => "image/svg+xml",
        "murmuration.jpg" => "image/jpeg",
        "Supreme-Variable.woff2" => "font/woff2",
        "Sentient-Variable.woff2" => "font/woff2",
        "Sentient-VariableItalic.woff2" => "font/woff2",
    }
}

pub(super) async fn run(options: Options) -> Result<()> {
    let dir = match options.model {
        Some(dir) => dir,
        None => reflex::default_bundle()?,
    };
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, options.port))
        .await
        .with_context(|| {
            format!(
                "Cannot listen on 127.0.0.1:{}. Omit --port to use a free port.",
                options.port
            )
        })?;
    let authority = listener.local_addr()?.to_string();
    let url = format!("http://{authority}/");
    let app =
        Arc::new(tokio::task::spawn_blocking(move || Playground::load(dir, authority)).await??);
    println!(
        "  Reflex Code playground  {}",
        style(&url).cyan().underlined()
    );
    println!("  Messages stay on this machine. Press Ctrl+C to stop.");
    if !options.no_open && open::that_detached(&url).is_err() {
        eprintln!("  Open the URL above in your browser.");
    }

    let stop = tokio::signal::ctrl_c();
    tokio::pin!(stop);
    loop {
        tokio::select! {
            result = &mut stop => return Ok(result?),
            accepted = listener.accept() => {
                let (stream, _) = accepted?;
                let app = app.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |request| {
                        let app = app.clone();
                        async move { Ok::<_, Infallible>(app.handle(request).await) }
                    });
                    let connection = http1::Builder::new().keep_alive(false)
                        .serve_connection(TokioIo::new(stream), service);
                    let _ = tokio::time::timeout(Duration::from_secs(60), connection).await;
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;
    use crate::commands::reflex::{Action, Options as ReflexOptions};

    #[test]
    fn playground_defaults_to_a_free_port_and_accepts_explicit_options() {
        let parse = |args: &[&str]| {
            let opts = ReflexOptions::try_parse_from(args).unwrap();
            let Action::Playground(options) = opts.action else {
                panic!()
            };
            options
        };
        let default = parse(&["reflex", "playground"]);
        assert_eq!(default.port, 0);
        assert!(default.model.is_none());
        assert!(!default.no_open);
        let explicit = parse(&[
            "reflex",
            "playground",
            "--model",
            "bundle",
            "--port",
            "7860",
            "--no-open",
        ]);
        assert_eq!(explicit.port, 7860);
        assert_eq!(explicit.model, Some(PathBuf::from("bundle")));
        assert!(explicit.no_open);
    }

    #[test]
    fn presets_require_the_entire_exchange() {
        let mut input: Input = serde_json::from_value(json!({"text":MESSAGES[0]})).unwrap();
        assert_eq!(input.preset(), None);
        assert!(!input.ask().has_exchange());
        input.previous = PREVIOUS.into();
        assert!(input.ask().has_exchange());
        input.reply = REPLY.into();
        assert_eq!(input.preset(), Some(0));
        input.text = MESSAGES[1].into();
        assert_eq!(input.preset(), Some(1));
        input.reply.push('!');
        assert_eq!(input.preset(), None);
    }

    #[test]
    fn rejects_empty_or_oversized_turns() {
        let mut input = Input {
            text: " ".into(),
            previous: String::new(),
            reply: String::new(),
        };
        assert!(!input.valid());
        input.text = "é".repeat(1200);
        assert!(input.valid());
        input.text.push('a');
        assert!(!input.valid());
        input.text = "Edit".into();
        input.reply = "a".repeat(801);
        assert!(!input.valid());
        input.reply.clear();
        input.previous = "a".repeat(601);
        assert!(!input.valid());
    }

    #[test]
    fn only_the_local_browser_origin_can_drive_the_playground() {
        let address = "127.0.0.1:8123";
        let allowed = |host: &str, origin: &str| {
            let req = Request::post("/classify")
                .header("Host", host)
                .header("Origin", origin)
                .body(())
                .unwrap();
            same_origin(&req, address)
        };
        assert!(allowed(address, "http://127.0.0.1:8123"));
        assert!(!allowed(address, "http://127.0.0.1:8124"));
        assert!(!allowed(address, "https://example.com"));
        assert!(!allowed("example.com", "http://example.com"));
        assert_eq!(
            asset("/static/../Cargo.toml").status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(asset("/static/playground.js").status(), StatusCode::OK);
    }
}
