//! HTTP inference for API clients. A bounded queue feeds one warm model per process.

use std::convert::Infallible;
use std::future::Future;
use std::io::{self, ErrorKind};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use bytes::Bytes;
use candle_core::Device;
use http::{header, Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot, Semaphore};

use super::{dtype_name, local_model, DEFAULT_SOURCE};
use crate::reflex::{self, Ask, Bundle, SessionDevice};

const MAX_BODY: usize = 64 * 1024;
// At 4,096 tokens, the 16 CPU attention heads already need 1 GiB for fp32 scores alone.
const MAX_PASS_TOKENS: usize = 4096;
const QUEUE_SIZE: usize = 8;

#[derive(Debug, clap::Args)]
pub(super) struct Options {
    /// IP address to bind. Non-loopback addresses expose the API without authentication.
    #[arg(long, default_value_t = IpAddr::V4(Ipv4Addr::LOCALHOST))]
    host: IpAddr,
    /// HTTP port. Use 0 to choose a free port.
    #[arg(long, default_value_t = 8080)]
    port: u16,
    /// Use a local model directory and skip automatic installation.
    #[arg(long)]
    model: Option<PathBuf>,
    /// Override EDGEE_REFLEX_DEVICE (default: prefer a supported GPU, then CPU).
    #[arg(long, value_parser = ["auto", "gpu", "cpu"])]
    device: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    text: String,
    previous: Option<String>,
    reply: Option<String>,
    questions: Option<Vec<String>>,
}

impl Input {
    fn parse(body: &[u8]) -> Option<Self> {
        // Serde also accepts structs encoded as positional arrays.
        if !body.trim_ascii_start().starts_with(b"{") {
            return None;
        }
        serde_json::from_slice(body).ok()
    }

    fn valid_questions(&self, available: &[String]) -> bool {
        self.questions.as_ref().is_none_or(|names| {
            !names.is_empty()
                && names.len() <= available.len()
                && names
                    .iter()
                    .enumerate()
                    .all(|(i, q)| available.contains(q) && !names[..i].contains(q))
        })
    }

    fn ask(&self) -> Ask<'_> {
        Ask {
            text: &self.text,
            previous: self.previous.as_deref().filter(|s| !s.is_empty()),
            reply: self.reply.as_deref().filter(|s| !s.is_empty()),
            questions: self.questions.as_deref(),
        }
    }
}

type Reply = Response<Full<Bytes>>;

fn json_response(status: StatusCode, value: &Value) -> Reply {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(Full::new(value.to_string().into()))
        .expect("static response headers")
}

fn error(status: StatusCode, message: &str) -> Reply {
    json_response(status, &json!({"error":message}))
}

fn unavailable() -> Reply {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "Restart the Reflex server.",
    )
}

fn classification_error(err: anyhow::Error, check: &str) -> Reply {
    if let Some(limit) = err.downcast_ref::<reflex::PassTooLong>() {
        return error(
            StatusCode::PAYLOAD_TOO_LARGE,
            &format!("{limit} Shorten the input or request fewer questions."),
        );
    }
    eprintln!("  Classification failed ({err:#}). Run `{check}` to diagnose the model.");
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Classification failed. Check the Reflex server logs.",
    )
}

struct Classifier {
    bundle: Bundle,
    device: &'static str,
    message: Vec<String>,
    exchange: Vec<String>,
}

impl Classifier {
    fn load(dir: &Path, device: Device) -> Result<Self> {
        let dtype = reflex::session_dtype(&device);
        let name = if device.is_cpu() { "cpu" } else { "metal" };
        eprintln!("  Loading Reflex Code on {name} ({})…", dtype_name(dtype));
        let bundle = Bundle::load(dir, &device, dtype)?.with_max_pass_tokens(MAX_PASS_TOKENS);
        let sensitivity = reflex_proxy::sensitivity_enabled();
        let message = bundle.manifest.question_names(false, sensitivity);
        let exchange = bundle.manifest.question_names(true, sensitivity);
        ensure!(
            !message.is_empty(),
            "Use a model with at least one message question."
        );
        // Compile kernels and fault in the weights before reporting readiness.
        bundle.label(&Ask {
            text: "Warm-up.",
            questions: Some(&message),
            ..Ask::default()
        })?;
        Ok(Self {
            bundle,
            device: name,
            message,
            exchange,
        })
    }

    fn classify(&self, input: Input) -> Result<Reply> {
        let ask = input.ask();
        let available = if ask.has_exchange() {
            &self.exchange
        } else {
            &self.message
        };
        if !input.valid_questions(available) {
            return Ok(json_response(
                StatusCode::BAD_REQUEST,
                &json!({
                    "error": "Select one or more distinct questions available for this input.",
                    "available": available,
                }),
            ));
        }
        let label = self.bundle.label(&Ask {
            questions: Some(ask.questions.unwrap_or(available)),
            ..ask
        })?;
        Ok(json_response(
            StatusCode::OK,
            &json!({
                "model": label.run,
                "device": self.device,
                "signals": label.answers,
                "ms": label.ms,
                "tokens": label.tokens,
            }),
        ))
    }
}

struct Job {
    input: Input,
    reply: oneshot::Sender<Reply>,
}

struct Api {
    address: SocketAddr,
    health: Value,
    max_chars: usize,
    jobs: mpsc::Sender<Job>,
}

impl Api {
    fn start(address: SocketAddr, model: Classifier, check: String) -> Self {
        let manifest = &model.bundle.manifest;
        let health = json!({
            "status": "ok",
            "model": manifest.label_name(),
            "device": model.device,
            "questions": model.exchange,
        });
        let max_chars = manifest.max_state_chars;
        let (jobs, mut pending) = mpsc::channel::<Job>(QUEUE_SIZE);
        tokio::task::spawn_blocking(move || {
            while let Some(job) = pending.blocking_recv() {
                if !job.reply.is_closed() {
                    let result = model
                        .classify(job.input)
                        .unwrap_or_else(|err| classification_error(err, &check));
                    let _ = job.reply.send(result);
                }
            }
        });
        Self {
            address,
            health,
            max_chars,
            jobs,
        }
    }

    async fn handle(&self, request: Request<Incoming>) -> Reply {
        if request.headers().contains_key(header::ORIGIN) || !valid_host(&request, self.address) {
            return error(
                StatusCode::FORBIDDEN,
                "Use a direct HTTP client and the server address.",
            );
        }
        if self.jobs.is_closed() {
            return unavailable();
        }
        match (request.method(), request.uri().path()) {
            (&Method::GET, "/health") => return json_response(StatusCode::OK, &self.health),
            (&Method::POST, "/classify") => {}
            (_, "/health" | "/classify") => {
                return error(
                    StatusCode::METHOD_NOT_ALLOWED,
                    "Use GET /health or POST /classify.",
                )
            }
            _ => return error(StatusCode::NOT_FOUND, "Use GET /health or POST /classify."),
        }
        if !request
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"))
        {
            return error(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Use Content-Type application/json.",
            );
        }
        let body = Limited::new(request.into_body(), MAX_BODY).collect();
        let body = match tokio::time::timeout(Duration::from_secs(10), body).await {
            Err(_) => {
                return error(
                    StatusCode::REQUEST_TIMEOUT,
                    "Send the request body within 10 seconds.",
                )
            }
            Ok(Err(_)) => {
                return error(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "Reduce the JSON body to 64 KiB or less.",
                )
            }
            Ok(Ok(body)) => body.to_bytes(),
        };
        let Some(input) = Input::parse(&body) else {
            return error(
                StatusCode::BAD_REQUEST,
                "Send a JSON object with text and optional previous, reply and questions.",
            );
        };
        if input.text.trim().is_empty() {
            return error(StatusCode::BAD_REQUEST, "Provide nonempty text.");
        }
        if input.text.chars().count() > self.max_chars {
            return error(
                StatusCode::PAYLOAD_TOO_LARGE,
                &format!("Shorten text to {} characters or fewer.", self.max_chars),
            );
        }
        let (reply, result) = oneshot::channel();
        match self.jobs.try_send(Job { input, reply }) {
            Ok(()) => result.await.unwrap_or_else(|_| unavailable()),
            Err(mpsc::error::TrySendError::Full(_)) => error(
                StatusCode::TOO_MANY_REQUESTS,
                "Reflex is busy. Retry shortly.",
            ),
            Err(mpsc::error::TrySendError::Closed(_)) => unavailable(),
        }
    }
}

fn valid_host<B>(request: &Request<B>, address: SocketAddr) -> bool {
    if !address.ip().is_loopback() {
        return true;
    }
    let Some(host) = request
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
    else {
        return false;
    };
    let local = address.to_string();
    host == local
        || host.eq_ignore_ascii_case(&format!("localhost:{}", address.port()))
        || (address.port() == 80
            && (host.eq_ignore_ascii_case("localhost") || local.strip_suffix(":80") == Some(host)))
}

async fn accept_with_retry<T, F>(mut accept: impl FnMut() -> F) -> io::Result<T>
where
    F: Future<Output = io::Result<T>>,
{
    loop {
        match accept().await {
            Ok(connection) => return Ok(connection),
            Err(err) => match err.kind() {
                ErrorKind::Interrupted | ErrorKind::ConnectionAborted | ErrorKind::ConnectionReset => continue,
                ErrorKind::InvalidInput | ErrorKind::Unsupported | ErrorKind::NotConnected => return Err(err),
                _ => {
                    // Resource exhaustion (e.g. too many open files) can persist across retries.
                    eprintln!("  Cannot accept a connection ({err}). Retrying in one second.");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            },
        }
    }
}

async fn serve(listener: TcpListener, api: Api) -> Result<()> {
    let api = Arc::new(api);
    let connections = Arc::new(Semaphore::new(64));
    let stop = tokio::signal::ctrl_c();
    tokio::pin!(stop);
    loop {
        tokio::select! {
            result = &mut stop => return Ok(result?),
            accepted = accept_with_retry(|| listener.accept()) => {
                let (stream, _) = accepted.context("Cannot accept connections. Restart the Reflex server.")?;
                let Ok(permit) = connections.clone().try_acquire_owned() else { continue };
                let api = api.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let service = service_fn(move |request| {
                        let api = api.clone();
                        async move { Ok::<_, Infallible>(api.handle(request).await) }
                    });
                    let _ = http1::Builder::new()
                        .timer(TokioTimer::new())
                        .header_read_timeout(Duration::from_secs(30))
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        }
    }
}

pub(super) async fn run(options: Options) -> Result<()> {
    let setting = match options.device.as_deref() {
        Some(device) => SessionDevice::parse(Some(device))?,
        None => SessionDevice::from_env()?,
    };
    let (device, _) = setting
        .resolve()
        .context("Cannot use the requested GPU. Try --device auto or --device cpu.")?
        .context("Reflex is disabled. Choose --device auto or --device cpu.")?;
    let listener = TcpListener::bind((options.host, options.port))
        .await
        .with_context(|| {
            format!(
                "Cannot listen on {}. Choose another --host or --port.",
                SocketAddr::new(options.host, options.port)
            )
        })?;
    let address = listener.local_addr()?;
    let explicit = options
        .model
        .or_else(|| std::env::var_os("EDGEE_REFLEX_MODEL").map(PathBuf::from));
    let dir = local_model::model_dir(
        explicit,
        &reflex::models_dir(),
        DEFAULT_SOURCE,
        |manifest| manifest.name.as_deref() == Some("reflex-code"),
    )
    .await?;
    let check = local_model::check_command(&dir);
    let model = tokio::task::spawn_blocking(move || {
        let retry = setting == SessionDevice::Auto && !device.is_cpu();
        match Classifier::load(&dir, device) {
            Err(err) if retry => {
                eprintln!("  GPU initialization failed ({err:#}). Trying the CPU…");
                Classifier::load(&dir, Device::Cpu)
            }
            result => result,
        }
    })
    .await?
    .with_context(|| format!("Cannot start Reflex. Run `{check}` to diagnose the model."))?;
    if !address.ip().is_loopback() {
        eprintln!("  Warning: anyone who can reach this address can use the API. HTTP has no authentication or encryption.");
    }
    println!(
        "  {} on {} at http://{address}",
        model.bundle.manifest.display_name(),
        model.device
    );
    println!("  GET /health · POST /classify · Press Ctrl+C to stop.");
    serve(listener, Api::start(address, model, check)).await
}

#[cfg(test)]
mod tests {
    use std::future::ready;

    use clap::Parser;

    use super::*;
    use crate::commands::reflex::{Action, Options as ReflexOptions};

    #[tokio::test]
    async fn accept_recovers_from_client_disconnects_and_resource_errors() {
        let mut attempts = [
            Err(ErrorKind::ConnectionAborted.into()),
            Err(ErrorKind::Interrupted.into()),
            Err(io::Error::other("too many open files")),
            Ok(42),
        ]
        .into_iter();
        let start = tokio::time::Instant::now();
        let connection = accept_with_retry(|| ready(attempts.next().unwrap())).await.unwrap();
        assert_eq!(connection, 42);
        assert!(start.elapsed() >= Duration::from_secs(1));
    }

    #[tokio::test]
    async fn accept_propagates_invalid_listener_errors() {
        let err = accept_with_retry(|| ready(Err::<(), _>(ErrorKind::InvalidInput.into())))
            .await
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
    }

    #[tokio::test]
    async fn oversized_pass_is_a_request_error() {
        let err = reflex::PassTooLong { tokens: MAX_PASS_TOKENS + 1, limit: MAX_PASS_TOKENS };
        let response = classification_error(err.into(), "private check command");
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let body = serde_json::from_slice::<Value>(&body).unwrap();
        let message = body["error"].as_str().unwrap();
        assert!(message.contains("4096") && !message.contains("private"));
    }

    #[tokio::test]
    async fn classification_errors_keep_model_diagnostics_local() {
        let check = local_model::check_command(Path::new("/private/custom bundle"));
        let response = classification_error(anyhow::anyhow!("internal failure"), &check);
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({"error": "Classification failed. Check the Reflex server logs."})
        );
    }

    #[test]
    fn serve_defaults_to_loopback_and_accepts_explicit_overrides() {
        let parse = |args: &[&str]| {
            let Action::Serve(opts) = ReflexOptions::try_parse_from(args).unwrap().action else {
                panic!("expected serve");
            };
            opts
        };
        let default = parse(&["reflex", "serve"]);
        assert_eq!(default.host, Ipv4Addr::LOCALHOST);
        assert_eq!(default.port, 8080);
        assert!(default.device.is_none() && default.model.is_none());
        let opts = parse(&[
            "reflex", "serve", "--host", "::1", "--port", "0", "--model", "bundle", "--device",
            "cpu",
        ]);
        assert!(opts.host.is_loopback());
        assert_eq!(opts.port, 0);
        assert_eq!(opts.model.unwrap(), Path::new("bundle"));
        assert_eq!(opts.device.as_deref(), Some("cpu"));
        assert!(ReflexOptions::try_parse_from(["reflex", "serve", "--device", "other"]).is_err());
    }

    #[test]
    fn requested_questions_must_be_available_and_unique() {
        let available = ["capability".to_owned(), "task_type".to_owned()];
        for (questions, valid) in [
            (json!(null), true),
            (json!(["capability"]), true),
            (json!([]), false),
            (json!(["capability", "capability"]), false),
            (json!(["reaction_context"]), false),
            (json!(["data_sensitivity"]), false),
        ] {
            let input: Input =
                serde_json::from_value(json!({"text":"test","questions":questions,"reply":""}))
                    .unwrap();
            assert!(!input.ask().has_exchange());
            assert_eq!(input.valid_questions(&available), valid);
        }
    }

    async fn test_server() -> (String, mpsc::Receiver<Job>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let (jobs, pending) = mpsc::channel(1);
        let api = Api {
            address,
            health: json!({"status":"ok"}),
            max_chars: 20,
            jobs,
        };
        tokio::spawn(serve(listener, api));
        (format!("http://{address}"), pending)
    }

    #[tokio::test]
    async fn invalid_requests_never_reach_the_model() {
        let (url, mut pending) = test_server().await;
        let client = reqwest::Client::new();
        let post = || client.post(format!("{url}/classify"));
        for (request, expected) in [
            (post().body("hello"), 415),
            (
                post()
                    .header(header::ORIGIN, "https://other.invalid")
                    .json(&json!({"text":"hello"})),
                403,
            ),
            (
                post()
                    .header(header::HOST, "other.invalid")
                    .json(&json!({"text":"hello"})),
                403,
            ),
            (post().json(&json!({"text":" "})), 400),
            (post().json(&json!(["Fix it", null, null, null])), 400),
            (post().json(&json!({"text":"test","typo":1})), 400),
            (post().json(&json!({"text":"x".repeat(21)})), 413),
            (
                post().json(&json!({"text":"test","reply":"x".repeat(MAX_BODY)})),
                413,
            ),
            (client.get(format!("{url}/classify")), 405),
            (client.get(format!("{url}/missing")), 404),
        ] {
            let response = request
                .timeout(Duration::from_secs(3))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status().as_u16(), expected);
            assert!(response.json::<Value>().await.unwrap()["error"].is_string());
        }
        assert!(pending.try_recv().is_err());
    }

    #[tokio::test]
    async fn health_stays_responsive_under_load_and_reports_worker_failure() {
        let (url, mut pending) = test_server().await;
        let client = reqwest::Client::new();
        let classify = || {
            client.post(format!("{url}/classify")).json(&json!({
            "text":"Fix it","previous":"Fix the bug","reply":"Done.","questions":["task_type"]
        })).timeout(Duration::from_secs(5))
        };
        let health = || {
            client
                .get(format!("{url}/health"))
                .timeout(Duration::from_secs(2))
        };
        let first = tokio::spawn(classify().send());
        let job = tokio::time::timeout(Duration::from_secs(3), pending.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(job.input.ask().reply, Some("Done."));
        assert_eq!(job.input.ask().previous, Some("Fix the bug"));
        assert_eq!(job.input.questions.unwrap(), ["task_type"]);
        let queued = tokio::spawn(classify().send());
        tokio::time::timeout(Duration::from_secs(3), async {
            while pending.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            classify().send().await.unwrap().status(),
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(health().send().await.unwrap().status(), StatusCode::OK);
        job.reply
            .send(json_response(StatusCode::OK, &json!({"signals":{}})))
            .unwrap();
        let response = first.await.unwrap().unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        drop(pending);
        assert_eq!(
            queued.await.unwrap().unwrap().status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            health().send().await.unwrap().status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
}
