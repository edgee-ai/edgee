//! Local browser playground. Only the UI is fetched from the Space.
//! The installed model classifies messages when the browser requests them.

mod ui;

use std::convert::Infallible;
use std::fs;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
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
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;

use super::{installed_files, listed_files, look, stage, stage_files, Remote, DEFAULT_SOURCE};
use crate::reflex::{self, Answer, Ask, Bundle, Label, Manifest, Reads, SessionDevice};

#[derive(Debug, clap::Args)]
pub(super) struct Options {
    /// Use this bundle folder instead of selecting or downloading a model
    #[arg(long)]
    model: Option<PathBuf>,
    /// Listen on this local port (default: choose a free port)
    #[arg(long, default_value_t = 0, hide_default_value = true)]
    port: u16,
    /// Print the URL without opening a browser
    #[arg(long)]
    no_open: bool,
}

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

    fn ask(&self) -> Ask<'_> {
        Ask {
            text: &self.text,
            previous: (!self.previous.is_empty()).then_some(&self.previous),
            reply: (!self.reply.is_empty()).then_some(&self.reply),
            questions: None,
        }
    }
}

// Keep the Space API’s legacy route field. The browser evaluates the selected policy.
fn prediction(label: Label, hardware: &str) -> Value {
    let demanding = matches!(label.answers.get("capability"),
        Some(Answer::Capability { tier, .. }) if matches!(tier.as_str(), "high" | "max"));
    let correction = matches!(label.answers.get("reaction_context"),
        Some(Answer::Choice { choice, .. }) if choice == "correction");
    json!({
        "signals": label.answers,
        "hardware": hardware,
        "ms": label.ms,
        "preset": false,
        "route": if demanding || correction { "strong" } else { "standard" }
    })
}

struct Playground {
    authority: String,
    hardware: &'static str,
    sensitivity: bool,
    model: Bundle,
    ui: ui::Ui,
    page: Bytes,
    check_command: String,
    inference: Arc<Semaphore>,
}

fn compatible(manifest: &Manifest) -> bool {
    let question = |name: &str, reads| {
        manifest
            .questions
            .iter()
            .find(|q| q.name == name && q.reads == reads)
    };
    manifest.capability.question == "capability"
        && manifest.capability.tiers == ["low", "medium", "high", "max"]
        && question("capability", Reads::Message).is_some()
        && question("task_type", Reads::Message).is_some()
        && question("reaction_context", Reads::Exchange)
            .is_some_and(|q| q.values.iter().any(|value| value == "correction"))
}

// A run name alone doesn't identify the default model. A custom manifest may
// even have been edited in place without updating files.json.
fn check_destination(dir: &Path, remote: &Remote) -> Result<()> {
    let manifest = dir.join("reflex.json");
    ensure!(
        !dir.is_symlink()
            && listed_files(dir).as_ref() == Some(&remote.files)
            && (!manifest.try_exists()? || remote.files.get("reflex.json").is_some_and(|entry| {
                fs::read(&manifest).is_ok_and(|bytes| format!("{:x}", Sha256::digest(bytes)) == entry.sha256)
            })),
        "Move {} aside or use --model with a compatible bundle. The playground cannot safely replace this folder.",
        dir.display()
    );
    Ok(())
}

async fn repair(models: &Path, dir: &Path, remote: &Remote) -> Result<()> {
    check_destination(dir, remote)?;
    let mut missing = remote.files.clone();
    missing.retain(|name, entry| !entry.installed_at(&dir.join(name)));
    ensure!(
        !missing.is_empty(),
        "Cannot repair this model automatically. Use --model with a compatible Reflex Code bundle."
    );
    eprintln!("  Repairing the local Reflex Code installation…");
    let staging = stage_files(&remote.source, &missing, models).await.context(
        "Could not repair Reflex Code. Check your connection and free disk space, then retry `edgee reflex playground`.",
    )?;
    if missing.contains_key("reflex.json") {
        let manifest = Manifest::read(staging.path())?;
        ensure!(
            manifest.run == remote.manifest.run && compatible(&manifest),
            "The downloaded model is incompatible. Use --model with a compatible Reflex Code bundle."
        );
    }

    // Recheck the destination and skip files another process repaired while we downloaded.
    check_destination(dir, remote)?;
    for (name, entry) in missing {
        let target = dir.join(&name);
        if !entry.installed_at(&target) {
            fs::rename(staging.path().join(name), target)?;
        }
    }
    Ok(())
}

async fn model_dir(explicit: Option<PathBuf>, models: &Path, source: &str) -> Result<PathBuf> {
    if let Some(dir) = explicit {
        return Ok(dir);
    }
    let installed = reflex::installed_in(models)?
        .into_iter()
        .filter(|(dir, _)| {
            Manifest::read(dir).is_ok_and(|m| compatible(&m))
                && installed_files(dir).is_some_and(|files| {
                    [
                        "model.safetensors",
                        "head.safetensors",
                        "tokenizer.json",
                        "config.json",
                    ]
                    .iter()
                    .all(|name| files.contains_key(*name))
                })
        })
        .max_by_key(|(_, modified)| *modified);
    if let Some((dir, _)) = installed {
        return Ok(dir);
    }

    let remote = look(source).await.context(
        "Could not check the default model. Connect to Hugging Face or use --model with a local bundle.",
    )?;
    let dir = models.join(&remote.manifest.run);
    if dir.try_exists()? {
        repair(models, &dir, &remote).await?;
        return Ok(dir);
    }
    eprintln!("  No compatible model found. Downloading Reflex Code from Hugging Face (~1.21 GB)…");
    let (staging, manifest) = stage(&remote.source, &remote.files, models).await.context(
        "Could not install Reflex Code. Check your connection and free disk space, then retry `edgee reflex playground`.",
    )?;
    ensure!(
        manifest.run == remote.manifest.run && compatible(&manifest),
        "The downloaded model is incompatible. Use --model with a compatible Reflex Code bundle."
    );
    fs::rename(staging.path(), &dir)?;
    Ok(dir)
}

fn check_command(dir: &Path) -> String {
    let path = dir.to_string_lossy().replace('\'', r"'\''");
    format!("edgee reflex check --model '{path}'")
}

impl Playground {
    async fn load(model: Option<PathBuf>, authority: String) -> Result<Self> {
        let (device, dtype) = SessionDevice::from_env()?.resolve()?.context(
            "Reflex is disabled. Unset EDGEE_REFLEX_DEVICE or set it to cpu to run the playground.",
        )?;
        let hardware = if device.is_cpu() { "CPU" } else { "GPU" };
        let explicit = model.or_else(|| std::env::var_os("EDGEE_REFLEX_MODEL").map(PathBuf::from));
        let dir = model_dir(explicit, &reflex::models_dir(), DEFAULT_SOURCE).await?;
        let check_command = check_command(&dir);
        let manifest = Manifest::read(&dir).with_context(|| {
            format!(
                "Cannot open the model in {}. Run `{check_command}` to check the bundle.",
                dir.display()
            )
        })?;
        ensure!(
            compatible(&manifest),
            "This bundle lacks the signals the playground needs. Install Reflex Code with `edgee reflex pull hf://edgee/reflex-code`."
        );
        eprintln!("  Loading {} on {hardware}…", manifest.display_name());
        let load = tokio::task::spawn_blocking(move || Bundle::load(&dir, &device, dtype));
        let (ui, model) = tokio::try_join!(ui::load(), async {
            load.await?.with_context(|| {
                format!("Could not load Reflex. Run `{check_command}` to diagnose the model.")
            })
        })?;
        let sensitivity = reflex_proxy::sensitivity_enabled() && model.manifest.supports_sensitivity();
        let page = ui.page(&json!({
            "model": manifest.display_name(),
            "version": manifest.version,
            "hardware": hardware,
        }), sensitivity)?;
        Ok(Self {
            authority,
            hardware,
            sensitivity,
            model,
            ui,
            page,
            check_command,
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
            (&Method::GET, "/local.js") => response(
                StatusCode::OK,
                "text/javascript",
                Bytes::from_static(include_bytes!("local.js")),
            ),
            (&Method::GET, path) => match self.ui.asset(path) {
                Some((mime, bytes)) => response(StatusCode::OK, mime, bytes),
                None => error(StatusCode::NOT_FOUND, "Not found."),
            },
            (&Method::POST, "/classify") => self.classify(request).await,
            _ => error(StatusCode::NOT_FOUND, "Not found."),
        }
    }

    async fn classify(self: &Arc<Self>, request: Request<Incoming>) -> Reply {
        let sensitivity = self.sensitivity
            && request.headers().get("x-reflex-sensitivity").is_some_and(|v| v == "1");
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
        let Ok(permit) = self.inference.clone().try_acquire_owned() else {
            return error(
                StatusCode::TOO_MANY_REQUESTS,
                "Reflex is busy. Please retry in a moment.",
            );
        };
        // Keep the permit until inference finishes, even if the browser disconnects.
        let app = self.clone();
        let work = tokio::task::spawn_blocking(move || -> Result<Reply> {
            let _permit = permit;
            let tokens = app.model.input_tokens(&input.text)?
                + app.model.input_tokens(&input.previous)?
                + app.model.input_tokens(&input.reply)?;
            if tokens > 1000 {
                return Ok(error(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "Please shorten the conversation to 1,000 tokens or fewer.",
                ));
            }
            let ask = input.ask();
            let questions = app.model.manifest.question_names(ask.has_exchange(), sensitivity);
            let label = app.model.label(&Ask { questions: Some(&questions), ..ask })?;
            Ok(json_response(
                StatusCode::OK,
                &prediction(label, app.hardware),
            ))
        });
        match work.await {
            Ok(Ok(reply)) => reply,
            _ => error(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!(
                    "Classification failed. Run `{}` to check the model.",
                    self.check_command
                ),
            ),
        }
    }
}

fn same_origin<B>(request: &Request<B>, authority: &str) -> bool {
    let headers = request.headers();
    let matches =
        |value: &str| value == authority || (authority == "127.0.0.1:80" && value == "127.0.0.1");
    headers
        .get(header::HOST)
        .and_then(|host| host.to_str().ok())
        .is_some_and(matches)
        && headers.get(header::ORIGIN).is_none_or(|origin| {
            origin
                .to_str()
                .ok()
                .and_then(|s| s.strip_prefix("http://"))
                .is_some_and(matches)
        })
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
            "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self'; font-src 'self'; frame-ancestors 'none'; form-action 'none'; base-uri 'none'",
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

pub(super) async fn run(options: Options) -> Result<()> {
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
    let app = Arc::new(Playground::load(options.model, authority).await?);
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

    fn test_bundle(dir: &Path, run: &str, task: &str, reaction: &str) {
        let manifest = json!({
            "format": reflex::FORMAT, "run": run, "base_model": "b", "readout_token": "<e>",
            "prefix": "", "question_template": "", "answer_template": "", "max_state_chars": 10,
            "head": {"hidden": 1, "width": 1, "layers": 1, "heads": 1, "feedforward": 1},
            "questions": [
                {"name":"capability","instructions":"","values":["0","1"],"candidates":["a","b"]},
                {"name":task,"instructions":"","values":["x","y"],"candidates":["a","b"]},
                {"name":"reaction_context","reads":"exchange","instructions":"","values":["x",reaction],"candidates":["a","b"]}
            ],
            "exchange": {"previous_label": "", "reply_label": "", "new_label": "", "none": "",
                         "separator": "", "cut": "", "previous_chars": 1, "reply_chars": 1},
            "capability": {"question":"capability","tiers":["low","medium","high","max"],"thresholds":[0.2,0.5,0.8]}
        });
        crate::commands::reflex::tests::bundle(
            dir,
            &[
                ("reflex.json", &manifest.to_string()),
                ("config.json", "{}"),
                ("tokenizer.json", "{}"),
                ("model.safetensors", "weights"),
                ("head.safetensors", "head"),
            ],
        );
    }

    #[tokio::test]
    async fn first_launch_installs_once_and_reuses_the_model_offline() {
        let root = tempfile::tempdir().unwrap();
        let models = root.path().join("models");
        let source = tempfile::tempdir().unwrap();
        test_bundle(source.path(), "code", "task_type", "correction");
        let dir = model_dir(None, &models, source.path().to_str().unwrap())
            .await
            .unwrap();
        assert_eq!(dir, models.join("code"));
        source.close().unwrap();
        let other = models.join("other");
        std::fs::create_dir(&other).unwrap();
        test_bundle(&other, "other", "unrelated", "correction");
        assert_eq!(model_dir(None, &models, "missing").await.unwrap(), dir);
    }

    #[tokio::test]
    async fn skips_models_without_a_correction_label() {
        let models = tempfile::tempdir().unwrap();
        let other = models.path().join("other");
        fs::create_dir(&other).unwrap();
        test_bundle(&other, "other", "task_type", "y");
        let source = tempfile::tempdir().unwrap();
        test_bundle(source.path(), "code", "task_type", "correction");
        let selected = model_dir(None, models.path(), source.path().to_str().unwrap())
            .await
            .unwrap();
        assert_eq!(selected, models.path().join("code"));
    }

    #[tokio::test]
    async fn automatic_install_preserves_a_custom_bundle_with_the_same_run_name() {
        let models = tempfile::tempdir().unwrap();
        let source = tempfile::tempdir().unwrap();
        test_bundle(source.path(), "code", "task_type", "correction");
        let dir = models.path().join("code");
        fs::create_dir(&dir).unwrap();
        test_bundle(&dir, "code", "unrelated", "correction");
        fs::write(dir.join("notes"), "keep").unwrap();
        let manifest = fs::read(dir.join("reflex.json")).unwrap();
        let path = source.path().to_str().unwrap();
        for stale_listing in [false, true] {
            if stale_listing {
                fs::copy(source.path().join("files.json"), dir.join("files.json")).unwrap();
            }
            let err = model_dir(None, models.path(), path).await.unwrap_err();
            assert!(err.to_string().contains("--model"));
            assert_eq!(fs::read(dir.join("reflex.json")).unwrap(), manifest);
            assert_eq!(fs::read(dir.join("notes")).unwrap(), b"keep");
        }
    }

    #[tokio::test]
    async fn a_truncated_install_is_repaired_before_loading() {
        let models = tempfile::tempdir().unwrap();
        let source = tempfile::tempdir().unwrap();
        test_bundle(source.path(), "code", "task_type", "correction");
        let path = source.path().to_str().unwrap();
        let dir = model_dir(None, models.path(), path).await.unwrap();
        fs::write(dir.join("model.safetensors"), "w").unwrap();
        fs::write(dir.join("notes"), "keep").unwrap();
        fs::remove_file(dir.join("tokenizer.json")).unwrap();
        let repaired = model_dir(None, models.path(), path).await.unwrap();
        assert_eq!(repaired, dir);
        assert_eq!(fs::read(dir.join("notes")).unwrap(), b"keep");
        assert_eq!(fs::read(dir.join("tokenizer.json")).unwrap(), b"{}");
        assert_eq!(
            std::fs::read(repaired.join("model.safetensors")).unwrap(),
            b"weights"
        );
    }

    #[tokio::test]
    async fn repairing_the_tokenizer_does_not_fetch_installed_weights() {
        let models = tempfile::tempdir().unwrap();
        let source = tempfile::tempdir().unwrap();
        test_bundle(source.path(), "code", "task_type", "correction");
        let path = source.path().to_str().unwrap();
        let dir = model_dir(None, models.path(), path).await.unwrap();
        fs::remove_file(dir.join("tokenizer.json")).unwrap();
        fs::remove_file(source.path().join("model.safetensors")).unwrap();
        fs::remove_file(source.path().join("head.safetensors")).unwrap();

        assert_eq!(model_dir(None, models.path(), path).await.unwrap(), dir);
        assert_eq!(fs::read(dir.join("tokenizer.json")).unwrap(), b"{}");
        assert_eq!(fs::read(dir.join("model.safetensors")).unwrap(), b"weights");
        assert!(installed_files(&dir).is_some());
    }

    #[tokio::test]
    async fn a_failed_checksum_leaves_all_repair_targets_untouched() {
        let models = tempfile::tempdir().unwrap();
        let source = tempfile::tempdir().unwrap();
        test_bundle(source.path(), "code", "task_type", "correction");
        let path = source.path().to_str().unwrap();
        let dir = model_dir(None, models.path(), path).await.unwrap();
        fs::remove_file(dir.join("reflex.json")).unwrap();
        fs::write(dir.join("tokenizer.json"), "{").unwrap();
        fs::write(source.path().join("tokenizer.json"), "[]").unwrap();

        let err = model_dir(None, models.path(), path).await.unwrap_err();
        assert!(format!("{err:#}").contains("tokenizer.json does not match"));
        assert!(!dir.join("reflex.json").exists());
        assert_eq!(fs::read(dir.join("tokenizer.json")).unwrap(), b"{");

        fs::write(source.path().join("tokenizer.json"), "{}").unwrap();
        assert_eq!(model_dir(None, models.path(), path).await.unwrap(), dir);
        assert!(compatible(&Manifest::read(&dir).unwrap()));
    }

    #[tokio::test]
    async fn an_explicit_model_never_triggers_an_install() {
        let root = tempfile::tempdir().unwrap();
        let explicit = root.path().join("missing");
        let models = root.path().join("models");
        assert_eq!(
            model_dir(Some(explicit.clone()), &models, "missing")
                .await
                .unwrap(),
            explicit
        );
        assert!(!models.exists());
    }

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
    fn diagnostics_quote_the_selected_bundle_path() {
        assert_eq!(
            check_command(Path::new("/models/dev's bundle")),
            r"edgee reflex check --model '/models/dev'\''s bundle'"
        );
    }

    #[test]
    fn only_supplied_context_is_passed_to_the_model() {
        let mut input: Input = serde_json::from_value(json!({"text": "Add a test"})).unwrap();
        assert!(!input.ask().has_exchange());
        input.previous = "Fix it".into();
        assert!(input.ask().has_exchange());
        input.reply = "Done".into();
        assert_eq!(input.ask().reply, Some("Done"));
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
        let allowed = |address: &str, host: &str, origin: &str| {
            let req = Request::post("/classify")
                .header("Host", host)
                .header("Origin", origin)
                .body(())
                .unwrap();
            same_origin(&req, address)
        };
        let address = "127.0.0.1:8123";
        assert!(allowed(address, address, "http://127.0.0.1:8123"));
        assert!(!allowed(address, address, "http://127.0.0.1:8124"));
        assert!(!allowed(address, address, "https://example.com"));
        assert!(!allowed(address, "example.com", "http://example.com"));
        assert!(!allowed(address, "127.0.0.1", "http://127.0.0.1"));

        let default = "127.0.0.1:80";
        assert!(allowed(default, "127.0.0.1", "http://127.0.0.1"));
        assert!(allowed(default, default, "http://127.0.0.1"));
        assert!(allowed(default, default, "http://127.0.0.1:80"));
        assert!(!allowed(default, "127.0.0.1", "https://127.0.0.1"));
        assert!(!allowed(default, "127.0.0.1:8123", "http://127.0.0.1"));
        assert!(!allowed(default, "127.0.0.1", "http://127.0.0.1:8123"));
    }
}
