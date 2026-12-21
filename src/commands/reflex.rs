//! `edgee reflex`: Reflex, Edgee's turn classifier, on this machine. Only in builds with the
//! `reflex` feature (`reflex-metal` for a Mac's GPU).
//!
//! - `pull` installs the Reflex release Edgee publishes for this machine (its GPU, else its
//!   CPU): the Edgee API, with this profile's login, names it with a link per file and each
//!   file's SHA-256. `pull <bundle>` installs a bundle from a folder, an http(s) URL or a
//!   Hugging Face repo (`hf://owner/repo[@revision]`), checking every file against the
//!   bundle's `files.json`. Nothing is ever downloaded unless asked.
//! - `status` lists the installed models, which one sessions use, where it runs, and whether
//!   Edgee has a newer one for this machine. `rm <run>` removes one.
//! - `check` tests the installed model on this machine: the bundle's reference messages,
//!   answered here, against the answers it was exported with, and how fast it is.
//!
//! - `stop` stops Reflex's daemon.
//!
//! `edgee launch claude`, when it annotates (`EDGEE_ANNOTATE=1`, or `annotate = true` in the
//! profile), labels its Claude Code session's turns with Reflex's daemon, which loads the
//! installed model once for every session (started by the first, `edgee reflex daemon`,
//! hidden), and stops once no session has used it for a while.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{bail, Context, Result};
use candle_core::{DType, Device};
use console::style;
use indicatif::{DecimalBytes, ProgressBar, ProgressStyle};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::api::ApiClient;
use crate::reflex::{self, Bundle};

#[derive(Debug, clap::Parser)]
pub struct Options {
    #[command(subcommand)]
    action: Action,
}

#[derive(Debug, clap::Subcommand)]
enum Action {
    /// Install the Reflex model Edgee publishes for this machine, or a bundle from a folder,
    /// an http(s) URL or a Hugging Face repo
    Pull {
        /// A bundle folder, the URL of one, or hf://owner/repo[@revision]
        /// (default: Edgee's model for this machine, with your Edgee login)
        source: Option<String>,
        /// Download it even if this exact model is already installed
        #[arg(long)]
        force: bool,
    },
    /// Show the installed Reflex models, which one sessions use, where it runs, and whether
    /// Edgee has a newer one for this machine
    Status,
    /// Remove an installed Reflex model
    Rm {
        /// The model: reflex-lite (when one version of it is installed), reflex-lite@0.2.1, or
        /// the run name `edgee reflex status` shows for a model without a version
        model: String,
    },
    /// Test the model on this machine's GPU and CPU: whether it answers correctly on each, how
    /// fast, and which to use
    Check {
        /// Show the numbers for each reference message
        #[arg(long)]
        details: bool,
        /// A bundle folder (default: the model sessions use)
        #[arg(long)]
        model: Option<PathBuf>,
    },
    /// Stop Reflex's daemon, which serves the model to your Claude Code sessions (the next
    /// session starts it again)
    #[cfg(unix)]
    Stop,
    /// Run Reflex's daemon in the foreground (`edgee launch claude` starts it in the background)
    #[cfg(unix)]
    #[command(hide = true)]
    Daemon,
}

pub async fn run(opts: Options) -> Result<()> {
    match opts.action {
        Action::Pull { source, force } => {
            let pulled = match source {
                Some(source) => pull(&source, &reflex::models_dir(), force).await?,
                None => pull_from_edgee(&reflex::models_dir(), force).await?,
            };
            match pulled {
                Pulled::Installed(dest) => quick_test(&dest),
                Pulled::AlreadyThere(dir) => {
                    let name = manifest_of(&dir).map_or_else(|| dir.display().to_string(), |m| model_name(&m));
                    println!("  {} {name} is already installed and up to date", style("✓").green());
                    println!(
                        "    {}",
                        style("`edgee reflex pull --force` downloads it again · `edgee reflex check` tests it").dim()
                    );
                    Ok(())
                }
            }
        }
        Action::Status => status().await,
        Action::Rm { model } => remove(&reflex::models_dir(), &model),
        Action::Check { details, model } => check(model, details),
        #[cfg(unix)]
        Action::Stop => {
            if reflex::daemon::stop().await? {
                println!("  {} Reflex's daemon stopped", style("✓").green());
            } else {
                println!("  Reflex's daemon is not running");
            }
            Ok(())
        }
        #[cfg(unix)]
        Action::Daemon => reflex::daemon::run().await,
    }
}

#[derive(Deserialize)]
struct Reference {
    samples: Vec<Sample>,
    /// Made-up exchanges, for the questions that read one (bundles since reflex-lite 0.2.1).
    #[serde(default)]
    exchanges: Vec<Sample>,
}

#[derive(Deserialize)]
struct Sample {
    text: String,
    #[serde(default)]
    previous: Option<String>,
    #[serde(default)]
    reply: Option<String>,
    input_ids: Vec<u32>,
    position_ids: Vec<u32>,
    readouts: Vec<u32>,
    groups: Vec<usize>,
    float32_cpu: Vec<Vec<f32>>,
}

/// How a model ran on one device: whether it answers as the exported model does, and how fast.
struct Trial {
    device: Device,
    dtype: DType,
    /// The reference messages tried, and what came of them; Err when it could not run at all.
    outcome: Result<Evaluation>,
}

struct Evaluation {
    samples: usize,
    mismatched: usize,
    worst: f32,
    picks: usize,
    total_picks: usize,
    tolerance: f32,
    /// The messages' (tokens, ms), exchanges left out.
    timings: Vec<(usize, f64)>,
}

impl Evaluation {
    /// Laid out as trained, and within the precision's error of the exported answers (any pick
    /// that differs then is a near tie).
    fn correct(&self) -> bool {
        self.mismatched == 0 && self.worst <= self.tolerance
    }

    /// The median message under 1,000 tokens: (tokens, seconds).
    fn typical(&self) -> Option<(usize, f64)> {
        let mut short: Vec<(usize, f64)> = self.timings.iter().copied().filter(|(n, _)| *n < 1000).collect();
        short.sort_by(|a, b| a.1.total_cmp(&b.1));
        short.get(short.len() / 2).map(|&(n, ms)| (n, ms / 1000.0))
    }

    /// The longest message, if one is over 1,000 tokens: (tokens, seconds).
    fn long(&self) -> Option<(usize, f64)> {
        self.timings
            .iter()
            .filter(|(n, _)| *n >= 1000)
            .max_by_key(|(n, _)| *n)
            .map(|&(n, ms)| (n, ms / 1000.0))
    }
}

fn read_reference(dir: &Path) -> Result<Reference> {
    serde_json::from_str(&std::fs::read_to_string(dir.join("reference.json")).context("Reading reference.json")?)
        .context("Reading reference.json")
}

/// The reference messages, each with whether it is an exchange.
fn reference_samples(reference: &Reference) -> Vec<(bool, &Sample)> {
    let messages = reference.samples.iter().map(|s| (false, s));
    messages.chain(reference.exchanges.iter().map(|s| (true, s))).collect()
}

/// Loads the bundle on `device` in `dtype` and answers `samples`, under a spinner.
fn trial(place: &'static str, dir: &Path, device: Device, dtype: DType, samples: &[(bool, &Sample)], details: bool) -> Trial {
    let spinner = ProgressBar::new_spinner();
    spinner.set_style(ProgressStyle::with_template("  {spinner:.141} {msg}").expect("a valid template"));
    spinner.set_message(format!("Testing on the {place}…"));
    spinner.enable_steady_tick(std::time::Duration::from_millis(100));
    let outcome = Bundle::load(dir, &device, dtype)
        .and_then(|bundle| evaluate(&bundle, samples, dtype, details.then_some(&spinner)));
    spinner.finish_and_clear();
    Trial { device, dtype, outcome }
}

/// Answers each sample and compares with the exported model: the layout exactly, the
/// probabilities to the precision's error. With `details`, a line per sample.
fn evaluate(bundle: &Bundle, samples: &[(bool, &Sample)], dtype: DType, details: Option<&ProgressBar>) -> Result<Evaluation> {
    let mut e = Evaluation {
        samples: samples.len(),
        mismatched: 0,
        worst: 0.0,
        picks: 0,
        total_picks: 0,
        // Float32 matches the exporter to rounding; 16 bits round every layer.
        tolerance: if dtype == DType::F32 { 1e-3 } else { 5e-2 },
        timings: Vec::new(),
    };
    let mut lines = Vec::new();
    for (is_exchange, sample) in samples {
        let encoded = if *is_exchange {
            bundle.encode_exchange(sample.previous.as_deref(), sample.reply.as_deref(), &sample.text)?
        } else {
            bundle.encode(&sample.text)?
        };
        let same_layout = encoded.input_ids == sample.input_ids
            && encoded.position_ids == sample.position_ids
            && encoded.readouts == sample.readouts
            && encoded.groups == sample.groups;
        if !same_layout {
            e.mismatched += 1;
        }
        let started = Instant::now();
        let p = bundle.probabilities(&encoded)?;
        let ms = started.elapsed().as_secs_f64() * 1000.0;
        if !is_exchange {
            e.timings.push((encoded.len(), ms));
        }
        let gap = max_diff(&p, &sample.float32_cpu);
        e.worst = e.worst.max(gap);
        let same = p
            .iter()
            .zip(&sample.float32_cpu)
            .filter(|(mine, theirs)| argmax(mine) == argmax(theirs))
            .count();
        e.picks += same;
        e.total_picks += p.len();
        lines.push(format!(
            "      {:>6}  {:>9}  {:>10.6}  {:>6}  {:>7.0}{}",
            encoded.len(),
            if same_layout { "same" } else { "DIFFERENT" },
            gap,
            format!("{same}/{}", p.len()),
            ms,
            if *is_exchange { "  exchange" } else { "" }
        ));
    }
    if let Some(spinner) = details {
        spinner.suspend(|| {
            println!("      {:>6}  {:>9}  {:>10}  {:>6}  {:>7}", "tokens", "layout", "gap", "picks", "ms");
            for line in &lines {
                println!("{line}");
            }
        });
    }
    Ok(e)
}

/// Tests the model on this machine's GPU (as sessions run it, in float16) and CPU (in float32,
/// on fewer messages: it is slower), and says which to use.
fn check(model: Option<PathBuf>, details: bool) -> Result<()> {
    let dir = match model {
        Some(dir) => dir,
        None => reflex::default_bundle()?,
    };
    let manifest = reflex::Manifest::read(&dir)?;
    let reference = read_reference(&dir)?;
    let all = reference_samples(&reference);
    // Three messages and an exchange: enough to see the CPU is right and how fast it is.
    let few: Vec<(bool, &Sample)> = all
        .iter()
        .filter(|(exchange, _)| !exchange)
        .take(3)
        .chain(all.iter().filter(|(exchange, _)| *exchange).take(1))
        .copied()
        .collect();
    println!("  Checking {} on this machine\n", style(model_name(&manifest)).bold());

    let session = reflex::SessionDevice::from_env()?;
    let mut trials = Vec::new();
    if let Some(gpu) = reflex::gpu() {
        if details {
            println!("  GPU (Metal), float16");
        }
        trials.push(trial("GPU", &dir, gpu, DType::F16, &all, details));
    }
    if details {
        println!("  CPU, float32");
    }
    trials.push(trial("CPU", &dir, Device::Cpu, DType::F32, &few, details));
    if details {
        println!("      gap: the largest difference from the exported model's float32 answers.\n");
    }

    let (ok, bad) = (style("✓").green(), style("✗").red());
    for trial in &trials {
        let name = if trial.device.is_cpu() { "CPU" } else { "GPU (Metal)" };
        println!("  {} · {}", style(name).bold(), style(dtype_name(trial.dtype)).dim());
        match &trial.outcome {
            Err(error) => println!("    {bad} Could not run: {error:#}"),
            Ok(e) => {
                if e.correct() {
                    println!(
                        "    {ok} Correct: answers as the exported model on {} messages ({}/{} picks)",
                        e.samples, e.picks, e.total_picks
                    );
                } else if e.mismatched > 0 {
                    println!(
                        "    {bad} Wrong: {} of {} messages are laid out unlike the training",
                        e.mismatched, e.samples
                    );
                } else {
                    println!(
                        "    {bad} Wrong: answers up to {:.3} apart from the exported model's ({}/{} picks)",
                        e.worst, e.picks, e.total_picks
                    );
                }
                if let Some((tokens, s)) = e.typical() {
                    let long = e
                        .long()
                        .map(|(n, s)| format!(", {s:.1} s for a long one ({n} tokens)"))
                        .unwrap_or_default();
                    println!("    {ok} About {s:.2} s per message ({tokens} tokens){long}");
                }
            }
        }
    }

    let gpu = trials.iter().find(|t| !t.device.is_cpu());
    let cpu = trials.iter().find(|t| t.device.is_cpu()).expect("the CPU is always tried");
    let (advice, works) = recommend(gpu, cpu, session);
    println!("\n  {} {advice}", style("Recommendation:").bold());
    if !details {
        println!("  {}", style("Numbers for each reference message: `edgee reflex check --details`").dim());
    }
    if !works {
        bail!("Reflex does not run correctly on this machine.");
    }
    Ok(())
}

/// Which device to use, from how each ran and what sessions are set to; and whether any works.
fn recommend(gpu: Option<&Trial>, cpu: &Trial, session: reflex::SessionDevice) -> (String, bool) {
    use reflex::SessionDevice;
    let good = |t: &Trial| t.outcome.as_ref().ok().filter(|e| e.correct()).and_then(|e| e.typical());
    let var = SessionDevice::VARIABLE;
    match (gpu.and_then(good), good(cpu)) {
        (Some((_, gpu_s)), cpu_speed) => {
            let why = match cpu_speed {
                Some((_, cpu_s)) => format!("{:.0}× faster than the CPU here", cpu_s / gpu_s),
                None => "the CPU does not answer correctly here".to_string(),
            };
            let sessions = match session {
                SessionDevice::Auto | SessionDevice::Gpu => "Sessions use it already.".to_string(),
                SessionDevice::Cpu => format!("Sessions use the CPU because {var}=cpu: unset it."),
                SessionDevice::Off => format!("Reflex is off in sessions ({var}=off): unset it to use it."),
            };
            (format!("use the GPU, {why}. {sessions}"), true)
        }
        (None, Some((_, cpu_s))) => {
            let gpu_note = if gpu.is_some() {
                format!("The GPU gives wrong answers on this machine: set {var}=cpu, and report it with `edgee reflex check --details`. ")
            } else {
                String::new()
            };
            let speed = if cpu_s <= 1.0 {
                "The CPU is fast enough for annotating.".to_string()
            } else if cpu_s <= 3.0 {
                "The CPU works, slowly: each suggestion arrives a few seconds after your message, the gateway's shows until then. Fine for annotating.".to_string()
            } else {
                format!("The CPU is too slow to help here: set {var}=off to keep the gateway's suggestions only.")
            };
            (format!("{gpu_note}{speed}"), true)
        }
        (None, None) => (
            "Reflex does not run correctly here. Reinstall it (`edgee reflex pull`) and check again; if it persists, report it with `edgee reflex check --details`.".to_string(),
            false,
        ),
    }
}

/// After an install: the model on the device sessions use, on three reference messages, in a
/// few seconds, so a broken download or an unsuited machine shows at once.
fn quick_test(dir: &Path) -> Result<()> {
    let (device, dtype) = reflex::SessionDevice::from_env()?
        .resolve()
        .ok()
        .flatten()
        .unwrap_or_else(|| {
            let device = reflex::best_device();
            let dtype = reflex::session_dtype(&device);
            (device, dtype)
        });
    let reference = read_reference(dir)?;
    let samples: Vec<(bool, &Sample)> = reference.samples.iter().take(3).map(|s| (false, s)).collect();
    let place = if device.is_cpu() { "CPU" } else { "GPU" };
    let trial = trial(place, dir, device, dtype, &samples, false);
    match &trial.outcome {
        Ok(e) if e.correct() => {
            let speed = e
                .typical()
                .map(|(_, s)| format!(": about {s:.2} s per message on its {place}"))
                .unwrap_or_default();
            println!("  {} Works on this machine{speed}", style("✓").green());
            println!("  {} {}", style("✓").green(), session_setup());
            println!(
                "    {}",
                style("Change it with EDGEE_REFLEX_DEVICE=gpu, cpu or off · `edgee reflex check` compares the GPU and the CPU").dim()
            );
            println!("\n  Next: `EDGEE_ANNOTATE=1 edgee launch claude` uses it.");
            Ok(())
        }
        _ => {
            println!(
                "  {} It does not answer correctly on this machine's {place}",
                style("✗").red()
            );
            bail!("Run `edgee reflex check` to see which device works, if any.")
        }
    }
}

fn dtype_name(dtype: DType) -> &'static str {
    match dtype {
        DType::F16 => "float16",
        DType::BF16 => "bfloat16",
        _ => "float32",
    }
}

fn max_diff(a: &[Vec<f32>], b: &[Vec<f32>]) -> f32 {
    a.iter()
        .zip(b)
        .flat_map(|(x, y)| x.iter().zip(y).map(|(p, q)| (p - q).abs()))
        .fold(0.0, f32::max)
}

fn argmax(p: &[f32]) -> usize {
    (0..p.len()).max_by(|&a, &b| p[a].total_cmp(&p[b])).unwrap_or(0)
}

#[derive(Deserialize, Serialize, PartialEq)]
struct FileEntry {
    size: u64,
    sha256: String,
}

/// Where a bundle's files are: a folder, a base URL with the token, if any, its host takes, or
/// a link per file (Edgee's, signed: they need no token).
#[derive(Debug, PartialEq)]
enum Source {
    Folder(PathBuf),
    Remote { base: String, token: Option<String> },
    Links(std::collections::BTreeMap<String, String>),
}

impl Source {
    /// A folder, an http(s) URL, or `hf://owner/repo[@revision]` (a Hugging Face model repo,
    /// `main` by default). `hf_token` (`HF_TOKEN`) goes to Hugging Face only, for a private repo.
    fn parse(spec: &str, hf_token: Option<String>) -> Result<Self> {
        if let Some(repo) = spec.strip_prefix("hf://") {
            let (repo, revision) = repo.split_once('@').unwrap_or((repo, "main"));
            let valid = |part: &str| {
                !part.is_empty()
                    && part
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
            };
            match repo.split_once('/') {
                Some((owner, name)) if valid(owner) && valid(name) && valid(revision) => {
                    Ok(Source::Remote {
                        base: format!("https://huggingface.co/{owner}/{name}/resolve/{revision}"),
                        token: hf_token,
                    })
                }
                _ => bail!("Not a Hugging Face repo: {spec} (expected hf://owner/repo or hf://owner/repo@revision)"),
            }
        } else if spec.starts_with("https://") || spec.starts_with("http://") {
            Ok(Source::Remote { base: spec.trim_end_matches('/').to_string(), token: None })
        } else {
            Ok(Source::Folder(PathBuf::from(spec)))
        }
    }

    async fn read(&self, name: &str) -> Result<Vec<u8>> {
        match self {
            Source::Folder(dir) => {
                std::fs::read(dir.join(name)).with_context(|| format!("Reading {name} from {}", dir.display()))
            }
            Source::Remote { .. } | Source::Links(_) => {
                Ok(self.get(name).await?.bytes().await?.to_vec())
            }
        }
    }

    /// Writes `name` to `target`, advancing `bar` by each byte; its SHA-256.
    async fn fetch(&self, name: &str, target: &Path, bar: &ProgressBar) -> Result<String> {
        match self {
            Source::Folder(dir) => copy(&dir.join(name), target, bar),
            Source::Remote { .. } | Source::Links(_) => {
                let mut response = self.get(name).await?;
                let mut file = std::fs::File::create(target)?;
                let mut hasher = Sha256::new();
                while let Some(chunk) = response.chunk().await? {
                    hasher.update(&chunk);
                    file.write_all(&chunk)?;
                    bar.inc(chunk.len() as u64);
                }
                Ok(format!("{:x}", hasher.finalize()))
            }
        }
    }

    fn is_local(&self) -> bool {
        matches!(self, Source::Folder(_))
    }

    async fn get(&self, name: &str) -> Result<reqwest::Response> {
        // A stalled connection fails instead of hanging; a slow 1.2 GB download does not.
        let client = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(30))
            .build()?;
        let request = match self {
            Source::Remote { base, token } => {
                let request = client.get(format!("{base}/{name}"));
                match token {
                    Some(token) => request.bearer_auth(token),
                    None => request,
                }
            }
            Source::Links(links) => client.get(
                links
                    .get(name)
                    .with_context(|| format!("Edgee gave no link for {name}"))?,
            ),
            Source::Folder(_) => unreachable!("only remote sources are fetched over HTTP"),
        };
        Ok(request.send().await?.error_for_status()?)
    }
}

/// Where `pull` downloads before a bundle is complete: hidden, so never taken for one.
const STAGING_PREFIX: &str = ".staging-";

/// Installs a bundle into `models`: every file in its `files.json` is fetched into a hidden
/// staging folder, its size and SHA-256 checked, the manifest checked, then the folder
/// renamed into place under the bundle's run name.
async fn pull(from: &str, models: &Path, force: bool) -> Result<Pulled> {
    let source = Source::parse(from, std::env::var("HF_TOKEN").ok())?;
    let listing = source.read("files.json").await?;
    let files: std::collections::BTreeMap<String, FileEntry> =
        serde_json::from_slice(&listing).context("The bundle's files.json is not a file list")?;
    if let Some(dir) = installed_copy(&files, models).filter(|_| !force) {
        return Ok(Pulled::AlreadyThere(dir));
    }
    banner(&format!("from {from}"));
    install(&source, &files, models).await.map(Pulled::Installed)
}

/// What a pull did: installed the bundle, or found this exact one already installed.
#[derive(Debug, PartialEq)]
enum Pulled {
    Installed(PathBuf),
    AlreadyThere(PathBuf),
}

/// Where `edgee launch claude` installs Reflex Code from when the organization runs Reflex on
/// every session and Edgee names no source (an older API): downloaded directly.
const LAUNCH_SOURCE: &str = "hf://edgee/reflex-code";

/// The model `edgee launch claude` runs when the organization runs Reflex on every session:
/// the installed one, else Reflex Code from `source` (Edgee's, so the model moves without a CLI
/// release; [`LAUNCH_SOURCE`] when it names none), installed now (the launch waits for it, once).
pub async fn install_for_launch(source: Option<&str>) -> Result<PathBuf> {
    if let Ok(bundle) = reflex::default_bundle() {
        return Ok(bundle);
    }
    println!(
        "  {} your organization runs Reflex Code: installing its model on this machine, once.",
        style("Reflex:").dim()
    );
    let source = launch_source(source)?;
    match pull(source, &reflex::models_dir(), false).await? {
        Pulled::Installed(dir) | Pulled::AlreadyThere(dir) => Ok(dir),
    }
}

/// The source a launch installs from: Edgee's when it names one, a Hugging Face repo or an https
/// URL only (never a folder on this machine or plain http), else [`LAUNCH_SOURCE`].
fn launch_source(source: Option<&str>) -> Result<&str> {
    match source {
        None => Ok(LAUNCH_SOURCE),
        Some(s) if s.starts_with("hf://") || s.starts_with("https://") => Ok(s),
        Some(s) => bail!("Edgee names an unsupported Reflex source: {s} (expected hf:// or https://)"),
    }
}

/// The installed bundle with exactly these files (the same names, sizes and SHA-256 in its
/// files.json) and each of them there at its size: a pull of it would download it for nothing.
fn installed_copy(files: &std::collections::BTreeMap<String, FileEntry>, models: &Path) -> Option<PathBuf> {
    reflex::installed_in(models).ok()?.into_iter().map(|(dir, _)| dir).find(|dir| {
        let listed: Option<std::collections::BTreeMap<String, FileEntry>> =
            std::fs::read_to_string(dir.join("files.json")).ok().and_then(|text| serde_json::from_str(&text).ok());
        listed.as_ref() == Some(files)
            && files
                .iter()
                .all(|(name, entry)| std::fs::metadata(dir.join(name)).is_ok_and(|m| m.len() == entry.size))
    })
}

/// Installs the Reflex release Edgee publishes for this machine: its GPU when this build can use
/// one, else its CPU. The Edgee API, with this profile's login, names the release and gives each
/// file's size and SHA-256 with a link to it; every download is checked against the API's list,
/// so the storage behind the links cannot substitute a file.
async fn pull_from_edgee(models: &Path, force: bool) -> Result<Pulled> {
    let creds = crate::config::read()?;
    let token = creds
        .user_token
        .as_deref()
        .filter(|t| !t.is_empty())
        .context("Not logged in to Edgee. Run `edgee auth login` first.")?;
    // The device sessions use; off, the best one, so the model is there when switched on.
    let session = reflex::SessionDevice::from_env()?.resolve().ok().flatten();
    let on_gpu = session.map_or(!reflex::best_device().is_cpu(), |(device, _)| !device.is_cpu());
    let device = if on_gpu { "metal" } else { "cpu" };
    let release = ApiClient::new(token)?
        .get_reflex_release(device, reflex::FORMAT, true)
        .await?
        .with_context(|| {
            format!("Edgee has no Reflex model for this machine ({device}) yet.")
        })?;
    let tagline = format!(
        "{} {} for this machine ({})",
        release.name,
        release.version,
        if device == "metal" { "its GPU" } else { "its CPU" }
    );
    let files = release
        .files
        .iter()
        .map(|f| {
            let entry = FileEntry { size: f.size, sha256: f.sha256.clone() };
            (f.name.clone(), entry)
        })
        .collect();
    if let Some(dir) = installed_copy(&files, models).filter(|_| !force) {
        println!("  {} {tagline}", style("Reflex").bold());
        return Ok(Pulled::AlreadyThere(dir));
    }
    banner(&tagline);
    let links = release.files.into_iter().map(|f| (f.name, f.url)).collect();
    install(&Source::Links(links), &files, models).await.map(Pulled::Installed)
}

/// Fetches every file in `files` from `source` into a hidden staging folder, checks its size
/// and SHA-256, checks the manifest, then renames the folder into place under its run name.
async fn install(
    source: &Source,
    files: &std::collections::BTreeMap<String, FileEntry>,
    models: &Path,
) -> Result<PathBuf> {
    let listing = serde_json::to_vec_pretty(files)?;
    std::fs::create_dir_all(models)?;
    remove_stale_staging(models);
    let staging = tempfile::Builder::new()
        .prefix(STAGING_PREFIX)
        .tempdir_in(models)?;
    let total: u64 = files.values().map(|f| f.size).sum();
    let started = Instant::now();
    let bar = transfer_bar(total);
    for (name, entry) in files {
        if name.contains('/') || name.contains('\\') || name.starts_with('.') {
            bail!("The bundle lists an unsafe file name: {name}");
        }
        bar.set_message(name.clone());
        let target = staging.path().join(name);
        let digest = source.fetch(name, &target, &bar).await?;
        if digest != entry.sha256 || std::fs::metadata(&target)?.len() != entry.size {
            bar.abandon();
            bail!("{name} does not match the bundle's files.json: not installed");
        }
    }
    bar.finish_and_clear();
    println!(
        "  {} {} {} files ({}) in {:.0}s, each checked against its SHA-256",
        style("✓").green(),
        if source.is_local() { "Copied" } else { "Downloaded" },
        files.len(),
        DecimalBytes(total),
        started.elapsed().as_secs_f64()
    );
    // Checked before anything is replaced: the run name becomes a folder name.
    let manifest = reflex::Manifest::read(staging.path()).context("Not installed")?;
    let dest = models.join(&manifest.run);
    if dest.parent() != Some(models) {
        bail!("The bundle's run name {:?} is not a folder name: not installed", manifest.run);
    }
    if dest.exists() {
        if !dest.join("reflex.json").is_file() {
            bail!(
                "{} exists and is not a Reflex bundle: not replaced. Move it away and pull again.",
                dest.display()
            );
        }
        std::fs::remove_dir_all(&dest)?;
    }
    // Written last: a folder with files.json is a complete bundle.
    std::fs::write(staging.path().join("files.json"), &listing)?;
    std::fs::rename(staging.keep(), &dest)?;
    println!(
        "  {} {} installed in {}",
        style("✓").green(),
        model_name(&manifest),
        style(dest.display()).dim()
    );
    Ok(dest)
}

/// One line for the whole bundle, redrawn in place on a terminal (at most 20 times a second)
/// and hidden when the output is not one: the file being fetched, the bytes so far, the speed
/// and the time left.
fn transfer_bar(total: u64) -> ProgressBar {
    let bar = ProgressBar::new(total);
    bar.set_style(
        ProgressStyle::with_template(
            "  {msg:18} {bar:32.141/238} {decimal_bytes:>8}/{decimal_total_bytes} · {decimal_bytes_per_sec} · {eta} left",
        )
        .expect("a valid template")
        .progress_chars("━╸─"),
    );
    bar
}

/// The REFLEX wordmark, a letter per shade from Edgee's violet to cyan, over `tagline`, when a
/// download starts on a terminal. Piped output gets the plain line alone, and console drops
/// the colours under NO_COLOR.
fn banner(tagline: &str) {
    if !console::Term::stdout().is_term() {
        println!("  {} {tagline}", style("Reflex").bold());
        return;
    }
    const R: [&str; 6] = ["██████╗ ", "██╔══██╗", "██████╔╝", "██╔══██╗", "██║  ██║", "╚═╝  ╚═╝"];
    const E: [&str; 6] = ["███████╗", "██╔════╝", "█████╗  ", "██╔══╝  ", "███████╗", "╚══════╝"];
    const F: [&str; 6] = ["███████╗", "██╔════╝", "█████╗  ", "██╔══╝  ", "██║     ", "╚═╝     "];
    const L: [&str; 6] = ["██╗     ", "██║     ", "██║     ", "██║     ", "███████╗", "╚══════╝"];
    const X: [&str; 6] = ["██╗  ██╗", "╚██╗██╔╝", " ╚███╔╝ ", " ██╔██╗ ", "██╔╝ ██╗", "╚═╝  ╚═╝"];
    const SHADES: [u8; 6] = [135, 141, 147, 111, 75, 81];
    println!();
    for row in 0..6 {
        let line: String = [R, E, F, L, E, X]
            .iter()
            .zip(SHADES)
            .map(|(letter, shade)| style(letter[row]).color256(shade).to_string())
            .collect();
        println!("  {line}");
    }
    println!("  {}\n", style(format!("on-device turn classifier · {tagline}")).dim());
}

/// `reflex-lite 0.2.1`, or the run's name for a bundle exported before names and versions.
fn model_name(m: &reflex::Manifest) -> String {
    match (&m.name, &m.version) {
        (Some(name), Some(version)) => format!("{name} {version}"),
        _ => m.run.clone(),
    }
}

/// Removes staging folders a pull left behind when it was stopped (Ctrl-C, a crash) more than
/// an hour ago; a pull running now in another terminal keeps its own.
fn remove_stale_staging(models: &Path) {
    let Ok(entries) = std::fs::read_dir(models) else {
        return;
    };
    let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        // `.tmp…` is where pulls staged before STAGING_PREFIX.
        let staged = name.starts_with(STAGING_PREFIX) || name.starts_with(".tmp");
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|modified| modified < hour_ago);
        if staged && old && entry.path().is_dir() {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

fn copy(from: &Path, to: &Path, bar: &ProgressBar) -> Result<String> {
    let mut input = std::fs::File::open(from).with_context(|| format!("Reading {}", from.display()))?;
    let mut output = std::fs::File::create(to)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1 << 20];
    loop {
        let n = input.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
        output.write_all(&buffer[..n])?;
        bar.inc(n as u64);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// How sessions run Reflex on this machine, and why, as a sentence.
fn session_setup() -> String {
    use reflex::SessionDevice;
    let var = SessionDevice::VARIABLE;
    let setting = match SessionDevice::from_env() {
        Ok(setting) => setting,
        Err(e) => return format!("{e:#}"),
    };
    let why = match setting {
        SessionDevice::Auto => "chosen automatically".to_string(),
        SessionDevice::Gpu => format!("{var}=gpu"),
        SessionDevice::Cpu => format!("{var}=cpu"),
        SessionDevice::Off => return format!("Sessions don't run it: {var}=off, the gateway's suggestions only"),
    };
    match setting.resolve() {
        Ok(Some((device, dtype))) => format!(
            "Sessions run it on {}, in {} ({why})",
            if device.is_cpu() { "the CPU" } else { "the GPU (Metal)" },
            dtype_name(dtype)
        ),
        Ok(None) => format!("Sessions don't run it: {var}=off"),
        Err(e) => format!("{e:#}"),
    }
}

/// The manifest in `dir`, read without checking it fits this edgee (to name or remove it).
fn manifest_of(dir: &Path) -> Option<reflex::Manifest> {
    serde_json::from_str(&std::fs::read_to_string(dir.join("reflex.json")).ok()?).ok()
}

/// How `rm` names a model: `reflex-lite@0.2.1`, or its run for one without a version.
fn model_id(m: &reflex::Manifest) -> String {
    match (&m.name, &m.version) {
        (Some(name), Some(version)) => format!("{name}@{version}"),
        _ => m.run.clone(),
    }
}

/// How sessions run the model, for its row in `status`: `GPU (Metal) · float16`, and the setting
/// when one forces the device.
fn session_cell() -> String {
    use reflex::SessionDevice;
    let var = SessionDevice::VARIABLE;
    let setting = match SessionDevice::from_env() {
        Ok(setting) => setting,
        Err(_) => return format!("not run: {var} is not auto, gpu, cpu or off"),
    };
    let why = match setting {
        SessionDevice::Auto => String::new(),
        SessionDevice::Gpu => format!(" · set by {var}=gpu"),
        SessionDevice::Cpu => format!(" · set by {var}=cpu"),
        SessionDevice::Off => return format!("off, set by {var}=off"),
    };
    match setting.resolve() {
        Ok(Some((device, dtype))) => format!(
            "{} · {}{why}",
            if device.is_cpu() { "CPU" } else { "GPU (Metal)" },
            dtype_name(dtype)
        ),
        Ok(None) => format!("off, set by {var}=off"),
        Err(_) => format!("not run: no GPU for {var}=gpu"),
    }
}

/// What is installed, which model sessions use and how they run it, and whether Edgee has a
/// newer one for this machine (asked briefly: logged out, offline or slow, that line is left out).
async fn status() -> Result<()> {
    let session = reflex::SessionDevice::from_env().ok().and_then(|s| s.resolve().ok().flatten());
    let on_gpu = session.map_or(!reflex::best_device().is_cpu(), |(device, _)| !device.is_cpu());
    let device = if on_gpu { "metal" } else { "cpu" };
    let mut installed = reflex::installed()?;
    if installed.is_empty() {
        println!(
            "  {} no model installed yet: `edgee reflex pull` installs Edgee's model for this machine.",
            style("Reflex ·").bold()
        );
        if let Some(line) = latest_line(device, &[]).await {
            println!("  {line}");
        }
        return Ok(());
    }
    installed.sort_by_key(|(_, installed_at)| std::cmp::Reverse(*installed_at));
    let total: u64 = installed.iter().map(|(dir, _)| folder_size(dir)).sum();
    println!(
        "  {} {} in {} · {}",
        style("Reflex ·").bold(),
        if installed.len() == 1 { "1 model".to_string() } else { format!("{} models", installed.len()) },
        style(reflex::models_dir().display()).dim(),
        DecimalBytes(total)
    );
    if let Some(dir) = std::env::var_os("EDGEE_REFLEX_MODEL") {
        println!("  EDGEE_REFLEX_MODEL makes sessions use {}", PathBuf::from(dir).display());
    }
    println!(
        "\n    {}",
        style(format!("{:<20}  {:>8}  {:<11}  {}", "MODEL", "SIZE", "INSTALLED", "SESSIONS")).dim()
    );
    let in_use = reflex::default_bundle().ok();
    let mut runs = Vec::new();
    let mut ids = Vec::new();
    for (dir, installed_at) in &installed {
        let run = dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let checked = reflex::Manifest::read(dir);
        let used = in_use.as_ref() == Some(dir);
        let name = match manifest_of(dir) {
            Some(m) => {
                // The example `rm` names: one sessions do not use, when there is one.
                ids.push((model_id(&m), used));
                match (&m.name, &m.version) {
                    (Some(name), Some(version)) => format!("{name} {version}"),
                    _ => run.clone(),
                }
            }
            None => run.clone(),
        };
        let sessions = if checked.is_err() {
            style("not usable here (below)".to_string()).yellow()
        } else if used {
            style(session_cell()).green()
        } else {
            style(String::new())
        };
        println!(
            "    {:<20}  {:>8}  {:<11}  {sessions}",
            style(&name).bold(),
            DecimalBytes(folder_size(dir)).to_string(),
            installed_ago(*installed_at),
        );
        match checked {
            Ok(m) => runs.push(m.run),
            Err(e) => println!("      {}", style(format!("{name}: {e:#}")).yellow()),
        }
    }
    if let Some(line) = latest_line(device, &runs).await {
        println!("\n  {line}");
    }
    #[cfg(unix)]
    println!("\n  {}", daemon_line().await);
    let rm = match ids.as_slice() {
        [(only, _)] => (format!("edgee reflex rm {only}"), "remove it"),
        [] => ("edgee reflex rm <run>".to_string(), "remove one"),
        several => {
            let example = several.iter().find(|(_, used)| !used).unwrap_or(&several[0]);
            (format!("edgee reflex rm {}", example.0), "remove one")
        }
    };
    let hints = [
        ("edgee reflex check".to_string(), "test it on the GPU and the CPU, and which suits this machine"),
        rm,
        (
            "EDGEE_REFLEX_DEVICE=gpu|cpu|off".to_string(),
            "where sessions run it; unset, the GPU when there is one",
        ),
    ];
    let width = hints.iter().map(|(command, _)| command.chars().count()).max().unwrap_or(0);
    println!();
    for (command, what) in hints {
        println!("    {command:<width$}   {}", style(what).dim());
    }
    Ok(())
}

/// Whether Reflex's daemon runs, what it serves and where.
#[cfg(unix)]
async fn daemon_line() -> String {
    let status = match reflex::daemon::socket() {
        Ok(socket) => reflex_proxy::daemon::status(&socket).await.ok(),
        Err(_) => None,
    };
    match status {
        None => format!(
            "{} not running: the next annotated Claude Code session (`EDGEE_ANNOTATE=1`) starts it",
            style("Daemon ·").bold()
        ),
        Some(s) => {
            let state = match (s.state.as_str(), &s.error) {
                ("failed", Some(e)) => style(format!("failed: {e}")).yellow(),
                (state, _) => style(state.to_string()).green(),
            };
            let sessions = match s.sessions {
                1 => "1 session".to_string(),
                n => format!("{n} sessions"),
            };
            format!(
                "{} {} on the {} · {state} · {sessions} · pid {} · `edgee reflex stop` stops it",
                style("Daemon ·").bold(),
                s.run,
                s.device,
                s.pid
            )
        }
    }
}

/// What Edgee publishes for this machine, against what is installed; None when logged out,
/// offline or slow (two seconds at most, so `status` stays quick). A server that does not offer
/// Reflex downloads says so, with its address: it is not "no model".
async fn latest_line(device: &str, installed_runs: &[String]) -> Option<String> {
    let token = crate::config::read().ok()?.user_token.filter(|t| !t.is_empty())?;
    let client = ApiClient::new(&token).ok()?;
    let ask = client.get_reflex_release(device, reflex::FORMAT, false);
    let latest = match tokio::time::timeout(std::time::Duration::from_secs(2), ask).await.ok()? {
        Ok(latest) => latest,
        Err(e) if e.to_string().contains("does not offer Reflex downloads") => {
            return Some(style(format!("{e}")).dim().to_string());
        }
        Err(_) => return None,
    };
    Some(match latest {
        None => "Edgee publishes no model for this machine yet.".to_string(),
        Some(r) if installed_runs.contains(&r.run) => {
            format!("{} Up to date: Edgee's latest for this machine is {} {}.", style("✓").green(), r.name, r.version)
        }
        Some(r) => format!(
            "{} Edgee has {} {} for this machine: `edgee reflex pull` installs it.",
            style("↑").cyan(),
            r.name,
            r.version
        ),
    })
}

/// Removes the installed model `wanted`, and only a model: `reflex-lite` when one version of it
/// is installed, `reflex-lite@0.2.1`, or a run's folder name.
fn remove(models: &Path, wanted: &str) -> Result<()> {
    let (dir, label) = find_installed(models, wanted)?;
    let size = folder_size(&dir);
    std::fs::remove_dir_all(&dir)?;
    println!("  {} Removed {label} ({} freed)", style("✓").green(), DecimalBytes(size));
    Ok(())
}

/// The folder of the installed model `wanted` names, and how to call it.
fn find_installed(models: &Path, wanted: &str) -> Result<(PathBuf, String)> {
    // A run's folder name: models from before names and versions, or one not usable here.
    let folder = models.join(wanted);
    if reflex::is_run_name(wanted) && folder.join("reflex.json").is_file() {
        let label = manifest_of(&folder).map_or_else(|| wanted.to_string(), |m| model_name(&m));
        return Ok((folder, label));
    }
    let (name, version) = match wanted.split_once('@') {
        Some((name, version)) => (name, Some(version)),
        None => (wanted, None),
    };
    let matches: Vec<(PathBuf, reflex::Manifest)> = reflex::installed_in(models)?
        .into_iter()
        .filter_map(|(dir, _)| manifest_of(&dir).map(|m| (dir, m)))
        .filter(|(_, m)| {
            m.name.as_deref() == Some(name) && version.is_none_or(|v| m.version.as_deref() == Some(v))
        })
        .collect();
    match matches.as_slice() {
        [] => bail!("No Reflex model {wanted} is installed: `edgee reflex status` lists them."),
        [(dir, m)] => Ok((dir.clone(), model_name(m))),
        several => bail!(
            "Several versions of {name} are installed: name one, e.g. `edgee reflex rm {}`.",
            several.iter().map(|(_, m)| model_id(m)).collect::<Vec<_>>().join("` or `edgee reflex rm ")
        ),
    }
}

fn folder_size(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .map(|entries| entries.filter_map(|e| e.ok()?.metadata().ok()).map(|m| m.len()).sum())
        .unwrap_or(0)
}

/// `today`, `yesterday`, `5 days ago`.
fn installed_ago(when: std::time::SystemTime) -> String {
    let days = std::time::SystemTime::now()
        .duration_since(when)
        .map(|d| d.as_secs() / 86_400)
        .unwrap_or(0);
    match days {
        0 => "today".to_string(),
        1 => "yesterday".to_string(),
        n => format!("{n} days ago"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tiny fake bundle: files.json lists every file with its size and SHA-256.
    fn bundle(dir: &Path, files: &[(&str, &str)]) {
        let mut listing = serde_json::Map::new();
        for (name, content) in files {
            std::fs::write(dir.join(name), content).unwrap();
            listing.insert(
                (*name).to_string(),
                serde_json::json!({
                    "size": content.len(),
                    "sha256": format!("{:x}", Sha256::digest(content.as_bytes())),
                }),
            );
        }
        std::fs::write(dir.join("files.json"), serde_json::to_string(&listing).unwrap()).unwrap();
    }

    const MANIFEST: &str = r#"{"format": 1, "run": "run-1", "base_model": "b", "readout_token": "<e>",
        "prefix": "", "question_template": "", "answer_template": "", "max_state_chars": 10,
        "head": {"hidden": 1, "width": 1, "layers": 1, "heads": 1, "feedforward": 1},
        "questions": [{"name": "c", "instructions": "", "values": ["0", "1"], "candidates": ["a", "b"]}],
        "capability": {"question": "c", "tiers": ["low", "high"], "thresholds": [0.5]}}"#;

    #[tokio::test]
    async fn pull_installs_a_bundle_whose_files_match_their_checksums() {
        let (source, models) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        bundle(source.path(), &[("reflex.json", MANIFEST), ("model.safetensors", "weights")]);
        let Pulled::Installed(dest) = pull(source.path().to_str().unwrap(), models.path(), false).await.unwrap() else {
            panic!("nothing installed yet: it installs");
        };
        assert_eq!(dest, models.path().join("run-1"));
        assert_eq!(std::fs::read_to_string(dest.join("model.safetensors")).unwrap(), "weights");
        assert!(dest.join("files.json").is_file());
    }

    #[tokio::test]
    async fn pull_refuses_a_file_that_does_not_match_and_installs_nothing() {
        let (source, models) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        bundle(source.path(), &[("reflex.json", MANIFEST), ("model.safetensors", "weights")]);
        std::fs::write(source.path().join("model.safetensors"), "tampered").unwrap();
        let err = pull(source.path().to_str().unwrap(), models.path(), false).await.unwrap_err();
        assert!(err.to_string().contains("model.safetensors does not match"), "{err}");
        assert!(!models.path().join("run-1").exists());
        // The staging folder is gone too.
        assert_eq!(std::fs::read_dir(models.path()).unwrap().count(), 0);
    }

    #[test]
    fn launch_installs_from_edgee_source_or_hugging_face() {
        assert_eq!(launch_source(None).unwrap(), LAUNCH_SOURCE);
        assert_eq!(launch_source(Some("hf://edgee/reflex-code@v2")).unwrap(), "hf://edgee/reflex-code@v2");
        assert_eq!(launch_source(Some("https://models.example.com/reflex")).unwrap(), "https://models.example.com/reflex");
        for refused in ["/tmp/bundle", "http://models.example.com/reflex", "file:///tmp"] {
            assert!(launch_source(Some(refused)).is_err(), "{refused}");
        }
    }

    #[test]
    fn a_hugging_face_repo_resolves_to_its_files_with_the_token_for_it_only() {
        let token = Some("hf_secret".to_string());
        assert_eq!(
            Source::parse("hf://edgee-ai/reflex-0.6b", token.clone()).unwrap(),
            Source::Remote {
                base: "https://huggingface.co/edgee-ai/reflex-0.6b/resolve/main".into(),
                token: token.clone(),
            }
        );
        assert_eq!(
            Source::parse("hf://edgee-ai/reflex-0.6b@v1.2", None).unwrap(),
            Source::Remote {
                base: "https://huggingface.co/edgee-ai/reflex-0.6b/resolve/v1.2".into(),
                token: None,
            }
        );
        // Any other host never sees the Hugging Face token.
        assert_eq!(
            Source::parse("https://models.example.com/reflex/", token).unwrap(),
            Source::Remote { base: "https://models.example.com/reflex".into(), token: None }
        );
        for bad in ["hf://edgee-ai", "hf://../etc/x", "hf://a/b@../../c", "hf:///b"] {
            assert!(Source::parse(bad, None).is_err(), "{bad}");
        }
        assert_eq!(
            Source::parse("data/bundles/run", None).unwrap(),
            Source::Folder(PathBuf::from("data/bundles/run"))
        );
    }

    #[tokio::test]
    async fn pull_refuses_a_run_name_outside_the_models_folder_and_deletes_nothing() {
        let (source, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let models = root.path().join("models");
        let victim = root.path().join("victim");
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::write(victim.join("keep.txt"), "mine").unwrap();
        for run in ["../victim", "/tmp/x", ".hidden", ""] {
            let manifest = MANIFEST.replace(r#""run": "run-1""#, &format!(r#""run": {run:?}"#));
            bundle(source.path(), &[("reflex.json", &manifest)]);
            let err = pull(source.path().to_str().unwrap(), &models, false).await.unwrap_err();
            assert!(format!("{err:#}").contains("run name"), "{run}: {err:#}");
        }
        assert!(victim.join("keep.txt").is_file());
        // Nothing installed, no staging left behind.
        assert_eq!(std::fs::read_dir(&models).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn pull_refuses_a_bundle_this_edgee_cannot_serve() {
        let (source, models) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let newer = MANIFEST.replace(r#""format": 1"#, r#""format": 2"#);
        bundle(source.path(), &[("reflex.json", &newer)]);
        let err = pull(source.path().to_str().unwrap(), models.path(), false).await.unwrap_err();
        assert!(format!("{err:#}").contains("format 2 is not supported"), "{err:#}");
        assert_eq!(std::fs::read_dir(models.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn pull_replaces_an_installed_bundle_but_not_another_folder() {
        let (source, models) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        bundle(source.path(), &[("reflex.json", MANIFEST)]);
        std::fs::create_dir_all(models.path().join("run-1")).unwrap();
        std::fs::write(models.path().join("run-1/notes.txt"), "mine").unwrap();
        let err = pull(source.path().to_str().unwrap(), models.path(), false).await.unwrap_err();
        assert!(err.to_string().contains("is not a Reflex bundle"), "{err}");
        assert!(models.path().join("run-1/notes.txt").is_file());

        std::fs::remove_dir_all(models.path().join("run-1")).unwrap();
        pull(source.path().to_str().unwrap(), models.path(), false).await.unwrap();
        // Pulled again over itself with --force: replaced.
        let again = pull(source.path().to_str().unwrap(), models.path(), true).await.unwrap();
        assert_eq!(again, Pulled::Installed(models.path().join("run-1")));
        assert!(models.path().join("run-1/files.json").is_file());
    }

    #[tokio::test]
    async fn pull_does_not_download_a_model_already_installed() {
        let (source, models) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        bundle(source.path(), &[("reflex.json", MANIFEST), ("model.safetensors", "weights")]);
        let from = source.path().to_str().unwrap();
        pull(from, models.path(), false).await.unwrap();
        // The source's weights gone: a pull that fetched anything would fail.
        std::fs::remove_file(source.path().join("model.safetensors")).unwrap();
        let again = pull(from, models.path(), false).await.unwrap();
        assert_eq!(again, Pulled::AlreadyThere(models.path().join("run-1")));
        assert!(pull(from, models.path(), true).await.is_err(), "--force downloads again");

        // An installed copy missing a file, or at another size, is not the release: fetched again.
        std::fs::write(source.path().join("model.safetensors"), "weights").unwrap();
        std::fs::write(models.path().join("run-1/model.safetensors"), "cut").unwrap();
        let repaired = pull(from, models.path(), false).await.unwrap();
        assert_eq!(repaired, Pulled::Installed(models.path().join("run-1")));
        assert_eq!(std::fs::read_to_string(models.path().join("run-1/model.safetensors")).unwrap(), "weights");
    }

    #[test]
    fn stale_staging_is_removed_and_a_recent_one_kept() {
        let models = tempfile::tempdir().unwrap();
        let (old, recent) = (
            models.path().join(".staging-old"),
            models.path().join(".staging-now"),
        );
        for dir in [&old, &recent] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let two_hours_ago =
            std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 3600);
        std::fs::File::open(&old)
            .unwrap()
            .set_modified(two_hours_ago)
            .unwrap();
        remove_stale_staging(models.path());
        assert!(!old.exists());
        assert!(recent.exists());
    }

    /// Serves `files` over HTTP (any path ending in a file's name), as signed links would.
    async fn serve_files(files: Vec<(&'static str, &'static str)>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = Vec::new();
                let mut buf = [0; 1024];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = stream.read(&mut buf).await.unwrap();
                    request.extend_from_slice(&buf[..n]);
                }
                let line = String::from_utf8_lossy(&request).lines().next().unwrap().to_string();
                let path = line.split(' ').nth(1).unwrap().split('?').next().unwrap().to_string();
                let body = files
                    .iter()
                    .find(|(name, _)| path.ends_with(name))
                    .map(|(_, body)| *body);
                let response = match body {
                    Some(body) => format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    ),
                    None => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_string(),
                };
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        base
    }

    fn entry(content: &str) -> FileEntry {
        FileEntry {
            size: content.len() as u64,
            sha256: format!("{:x}", Sha256::digest(content.as_bytes())),
        }
    }

    #[tokio::test]
    async fn installs_from_signed_links_against_the_list_edgee_gave() {
        let base = serve_files(vec![("reflex.json", MANIFEST), ("model.safetensors", "weights")]).await;
        let models = tempfile::tempdir().unwrap();
        let files = [("reflex.json", MANIFEST), ("model.safetensors", "weights")]
            .map(|(name, content)| (name.to_string(), entry(content)))
            .into();
        let links = ["reflex.json", "model.safetensors"]
            .map(|name| (name.to_string(), format!("{base}/bucket/run/{name}?X-Amz-Signature=s")))
            .into();
        let dest = install(&Source::Links(links), &files, models.path()).await.unwrap();
        assert_eq!(dest, models.path().join("run-1"));
        assert_eq!(std::fs::read_to_string(dest.join("model.safetensors")).unwrap(), "weights");
        // files.json is written from Edgee's list: the installed bundle checks like any other.
        let listed: std::collections::BTreeMap<String, FileEntry> =
            serde_json::from_str(&std::fs::read_to_string(dest.join("files.json")).unwrap()).unwrap();
        assert_eq!(listed["model.safetensors"].sha256, entry("weights").sha256);
    }

    #[tokio::test]
    async fn a_link_serving_another_file_than_edgee_listed_installs_nothing() {
        let base = serve_files(vec![("reflex.json", MANIFEST), ("model.safetensors", "swapped")]).await;
        let models = tempfile::tempdir().unwrap();
        let files = [("reflex.json", MANIFEST), ("model.safetensors", "weights")]
            .map(|(name, content)| (name.to_string(), entry(content)))
            .into();
        let links = ["reflex.json", "model.safetensors"]
            .map(|name| (name.to_string(), format!("{base}/{name}")))
            .into();
        let err = install(&Source::Links(links), &files, models.path()).await.unwrap_err();
        assert!(err.to_string().contains("model.safetensors does not match"), "{err}");
        assert_eq!(std::fs::read_dir(models.path()).unwrap().count(), 0);
    }

    #[test]
    fn rm_removes_an_installed_model_and_nothing_else() {
        let models = tempfile::tempdir().unwrap();
        let model = models.path().join("run-1");
        std::fs::create_dir_all(&model).unwrap();
        std::fs::write(model.join("reflex.json"), "{}").unwrap();
        std::fs::create_dir_all(models.path().join("notes")).unwrap();
        for not_a_model in ["notes", "../run-1", "missing", ""] {
            let err = remove(models.path(), not_a_model).unwrap_err();
            assert!(err.to_string().contains("`edgee reflex status` lists them"), "{not_a_model}");
        }
        assert!(models.path().join("notes").exists());
        remove(models.path(), "run-1").unwrap();
        assert!(!model.exists());
    }

    /// An installed model named `name` `version`, in its run's folder.
    fn installed_model(models: &Path, run: &str, name: &str, version: &str) {
        let dir = models.join(run);
        std::fs::create_dir_all(&dir).unwrap();
        let manifest = MANIFEST
            .replace(r#""run": "run-1""#, &format!(r#""run": "{run}", "name": "{name}", "version": "{version}""#));
        std::fs::write(dir.join("reflex.json"), manifest).unwrap();
        std::fs::write(dir.join("files.json"), "{}").unwrap();
    }

    #[test]
    fn rm_takes_the_models_name_with_a_version_when_several_are_installed() {
        let models = tempfile::tempdir().unwrap();
        installed_model(models.path(), "lora-a", "reflex-lite", "0.2.0");
        installed_model(models.path(), "lora-b", "reflex-lite", "0.2.1");
        let err = remove(models.path(), "reflex-lite").unwrap_err().to_string();
        assert!(err.contains("Several versions") && err.contains("reflex-lite@0.2.0"), "{err}");
        assert!(remove(models.path(), "reflex-lite@0.9.9").is_err());
        remove(models.path(), "reflex-lite@0.2.0").unwrap();
        assert!(!models.path().join("lora-a").exists());
        // One version left: the name alone is enough.
        assert_eq!(find_installed(models.path(), "reflex-lite").unwrap().1, "reflex-lite 0.2.1");
        remove(models.path(), "reflex-lite").unwrap();
        assert!(!models.path().join("lora-b").exists());
    }

    #[test]
    fn says_how_long_ago_a_model_was_installed() {
        let now = std::time::SystemTime::now();
        let days = |n: u64| now - std::time::Duration::from_secs(n * 86_400 + 60);
        assert_eq!(installed_ago(now), "today");
        assert_eq!(installed_ago(days(1)), "yesterday");
        assert_eq!(installed_ago(days(5)), "5 days ago");
    }

    fn evaluation(correct: bool, timings: Vec<(usize, f64)>) -> Evaluation {
        Evaluation {
            samples: timings.len(),
            mismatched: 0,
            worst: if correct { 0.0 } else { 0.5 },
            picks: 3,
            total_picks: 3,
            tolerance: 1e-3,
            timings,
        }
    }

    fn ran(correct: bool, ms: f64) -> Trial {
        Trial {
            device: Device::Cpu,
            dtype: DType::F32,
            outcome: Ok(evaluation(correct, vec![(470, ms), (480, ms), (490, ms)])),
        }
    }

    #[test]
    fn speed_is_the_median_short_message_and_the_longest() {
        let e = evaluation(true, vec![(470, 300.0), (480, 900.0), (490, 350.0), (1981, 1600.0)]);
        assert_eq!(e.typical(), Some((490, 0.35)));
        assert_eq!(e.long(), Some((1981, 1.6)));
        assert_eq!(evaluation(true, vec![]).typical(), None);
    }

    #[test]
    fn recommends_the_device_that_answers_right_and_fast() {
        use reflex::SessionDevice::{Auto, Cpu, Off};
        let (gpu, cpu) = (ran(true, 300.0), ran(true, 1600.0));
        let (advice, works) = recommend(Some(&gpu), &cpu, Auto);
        assert!(works);
        assert!(advice.starts_with("use the GPU, 5× faster than the CPU here."), "{advice}");
        assert!(advice.ends_with("Sessions use it already."), "{advice}");
        let (advice, _) = recommend(Some(&gpu), &cpu, Cpu);
        assert!(advice.contains("EDGEE_REFLEX_DEVICE=cpu: unset it"), "{advice}");
        let (advice, _) = recommend(Some(&gpu), &cpu, Off);
        assert!(advice.contains("off in sessions"), "{advice}");

        // A GPU that answers wrong: the CPU, said plainly.
        let (advice, works) = recommend(Some(&ran(false, 300.0)), &cpu, Auto);
        assert!(works);
        assert!(advice.contains("The GPU gives wrong answers") && advice.contains("works, slowly"), "{advice}");

        // No GPU: how usable the CPU is.
        assert!(recommend(None, &ran(true, 600.0), Auto).0.contains("fast enough"));
        assert!(recommend(None, &ran(true, 4000.0), Auto).0.contains("EDGEE_REFLEX_DEVICE=off"));

        // Nothing right: not working, and what to do.
        let (advice, works) = recommend(Some(&ran(false, 300.0)), &ran(false, 1600.0), Auto);
        assert!(!works && advice.contains("Reinstall it"), "{advice}");
    }

    #[tokio::test]
    async fn pull_refuses_a_file_name_outside_the_bundle() {
        let (source, models) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::write(
            source.path().join("files.json"),
            r#"{"../escape": {"size": 1, "sha256": "00"}}"#,
        )
        .unwrap();
        let err = pull(source.path().to_str().unwrap(), models.path(), false).await.unwrap_err();
        assert!(err.to_string().contains("unsafe file name"), "{err}");
    }
}
