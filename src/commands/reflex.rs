//! `edgee reflex`: Reflex, Edgee's turn classifier, on this machine. Only in builds with the
//! `reflex` feature (`reflex-metal` for a Mac's GPU).
//!
//! - `pull` installs Reflex Code, the bundle Edgee names for the bundle format this edgee reads
//!   (`reflex_model_sources` in the organization's settings; a pinned Hugging Face revision when
//!   logged out or on an older API). `pull <bundle>` installs a bundle from a folder, an http(s)
//!   URL or a Hugging Face repo (`hf://owner/repo[@revision]`). Either way, the bundle's
//!   `reflex.json` is read first, so one this edgee cannot read is refused before its download,
//!   and every file is checked against the bundle's `files.json`. Nothing is ever downloaded
//!   unless asked.
//! - `status` lists the installed models, which one sessions use, where it runs, and whether
//!   Edgee names another. `rm <run>` removes one.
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
use console::style;
use indicatif::{DecimalBytes, ProgressBar, ProgressStyle};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::api::ApiClient;
use crate::reflex::reference::{self, Evaluation, Reference, Sample};
use crate::reflex::{self, Bundle, DType, Device};

#[derive(Debug, clap::Parser)]
pub struct Options {
    #[command(subcommand)]
    action: Action,
}

#[derive(Debug, clap::Subcommand)]
enum Action {
    /// Install the Reflex model Edgee names, or a bundle from a folder, an http(s) URL or a
    /// Hugging Face repo
    Pull {
        /// A bundle folder, the URL of one, or hf://owner/repo[@revision]
        /// (default: the model Edgee names for this edgee)
        source: Option<String>,
        /// Download it even if this exact model is already installed (and the GPU runtime too)
        #[arg(long)]
        force: bool,
        /// Don't install the runtime for this machine's NVIDIA GPU
        #[arg(long)]
        no_runtime: bool,
    },
    /// Show the installed Reflex models, which one sessions use, where it runs, and whether
    /// Edgee names another
    Status,
    /// Remove an installed Reflex model, or the GPU runtime with its CUDA libraries
    Rm {
        /// The model: reflex-lite (when one version of it is installed), reflex-lite@0.2.1, or
        /// the run name `edgee reflex status` shows for a model without a version; `runtime`
        /// for the GPU runtime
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
        Action::Pull { source, force, no_runtime } => {
            let pulled = match source {
                Some(source) => pull(&source, &reflex::models_dir(), force).await?,
                None => pull(&edgee_source().await?, &reflex::models_dir(), force).await?,
            };
            #[cfg(unix)]
            if !no_runtime {
                pull_runtime(force).await;
            }
            #[cfg(not(unix))]
            let _ = no_runtime;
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
        #[cfg(unix)]
        Action::Rm { model } if model == "runtime" => remove_runtimes(),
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

/// How a model ran on one device: whether it answers as the exported model does, and how fast.
struct Trial {
    /// The device as messages call it: `CPU`, `GPU (Metal)`, `GPU (CUDA)`.
    name: String,
    cpu: bool,
    dtype: DType,
    /// What came of the reference messages; Err when it could not run at all.
    outcome: Result<Evaluation>,
}

/// Loads the bundle on `device` in `dtype` and answers `samples`, under a spinner.
fn trial(dir: &Path, device: Device, dtype: DType, samples: &[(bool, &Sample)], details: bool) -> Trial {
    let name = reflex::device_name(&device);
    let spinner = ProgressBar::new_spinner();
    spinner.set_style(ProgressStyle::with_template("  {spinner:.141} {msg}").expect("a valid template"));
    spinner.set_message(format!("Testing on the {name}…"));
    spinner.enable_steady_tick(std::time::Duration::from_millis(100));
    let outcome = Bundle::load(dir, &device, dtype).and_then(|bundle| reference::evaluate(&bundle, samples, dtype));
    spinner.finish_and_clear();
    if details {
        if let Ok(e) = &outcome {
            print_details(e);
        }
    }
    Trial { name: name.to_string(), cpu: device.is_cpu(), dtype, outcome }
}

/// Has the GPU runtime answer the reference messages on its GPU, under a spinner. A runtime that
/// answers right has its last failure forgotten: sessions start it again.
#[cfg(unix)]
fn runtime_trial(runtime: &reflex::runtime::Runtime, dir: &Path, details: bool) -> Trial {
    let spinner = ProgressBar::new_spinner();
    spinner.set_style(ProgressStyle::with_template("  {spinner:.141} {msg}").expect("a valid template"));
    spinner.set_message(format!("Testing the {} runtime on its GPU…", runtime.backend));
    spinner.enable_steady_tick(std::time::Duration::from_millis(100));
    let fallback = format!("GPU ({} runtime)", runtime.backend);
    let (name, outcome) = match runtime.check(dir) {
        Ok(report) => {
            let name = if report.device.is_empty() { fallback } else { report.device };
            let outcome = match (report.evaluation, report.error) {
                (Some(evaluation), _) => Ok(evaluation),
                (None, Some(error)) => Err(anyhow::anyhow!(error)),
                (None, None) => Err(anyhow::anyhow!("the runtime gave no result")),
            };
            (name, outcome)
        }
        Err(error) => (fallback, Err(error)),
    };
    spinner.finish_and_clear();
    if let Ok(e) = &outcome {
        if e.correct() {
            runtime.clear_failure();
        }
        if details {
            print_details(e);
        }
    }
    Trial { name, cpu: false, dtype: DType::F16, outcome }
}

/// A line per reference message: its size, whether it is laid out as trained, how far its
/// answers are from the exported model's, its top answers, and its time.
fn print_details(e: &Evaluation) {
    println!("      {:>6}  {:>9}  {:>10}  {:>6}  {:>7}", "tokens", "layout", "gap", "picks", "ms");
    for r in &e.results {
        println!(
            "      {:>6}  {:>9}  {:>10.6}  {:>6}  {:>7.0}{}",
            r.tokens,
            if r.same_layout { "same" } else { "DIFFERENT" },
            r.gap,
            format!("{}/{}", r.same_picks, r.picks),
            r.ms,
            if r.exchange { "  exchange" } else { "" }
        );
    }
}

/// Tests the model on this machine's GPU (as sessions run it, in float16) and CPU (in float32,
/// on fewer messages: it is slower), and says which to use.
fn check(model: Option<PathBuf>, details: bool) -> Result<()> {
    let dir = match model {
        Some(dir) => dir,
        None => reflex::default_bundle()?,
    };
    let manifest = reflex::Manifest::read(&dir)?;
    let reference = Reference::read(&dir)?;
    let (all, few) = (reference.all(), reference.few());
    println!("  Checking {} on this machine\n", style(model_name(&manifest)).bold());

    let session = reflex::SessionDevice::from_env()?;
    let mut trials = Vec::new();
    if let Some(gpu) = reflex::gpu() {
        if details {
            println!("  {}, float16", reflex::device_name(&gpu));
        }
        trials.push(trial(&dir, gpu, DType::F16, &all, details));
    }
    #[cfg(unix)]
    if let Some(runtime) = reflex::runtime::find() {
        if details {
            println!("  The {} runtime, float16", runtime.backend);
        }
        trials.push(runtime_trial(&runtime, &dir, details));
    }
    if details {
        println!("  CPU, float32");
    }
    trials.push(trial(&dir, Device::Cpu, DType::F32, &few, details));
    if details {
        println!("      gap: the largest difference from the exported model's float32 answers.\n");
    }

    let (ok, bad) = (style("✓").green(), style("✗").red());
    for trial in &trials {
        println!("  {} · {}", style(&trial.name).bold(), style(dtype_name(trial.dtype)).dim());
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

    // The GPU that answers right, when one does: the Mac's own, or a GPU runtime's.
    let right = |t: &&Trial| matches!(&t.outcome, Ok(e) if e.correct());
    let gpu = trials.iter().filter(|t| !t.cpu).find(right).or_else(|| trials.iter().find(|t| !t.cpu));
    let cpu = trials.iter().find(|t| t.cpu).expect("the CPU is always tried");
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
                "The CPU works, slowly: each suggestion takes a few seconds. Fine for annotating.".to_string()
            } else {
                format!("The CPU is too slow to help here: set {var}=off to annotate without suggestions.")
            };
            (format!("{gpu_note}{speed}"), true)
        }
        (None, None) => (
            "Reflex does not run correctly here. Reinstall it (`edgee reflex pull`) and check again; if it persists, report it with `edgee reflex check --details`.".to_string(),
            false,
        ),
    }
}

/// The runtime for this machine's NVIDIA GPU, if it has one: downloaded from this edgee's
/// release (unless already installed and `force` is off), checked against its SHA-256, then
/// asked whether it can use the GPU. A runtime that can't (CUDA's libraries missing, most
/// often) stays installed, noted as failed with what to do, and sessions use the CPU: the model
/// itself is installed either way.
#[cfg(unix)]
async fn pull_runtime(force: bool) {
    use reflex::runtime;
    let Some(wanted) = runtime::wanted() else { return };
    let (ok, bad) = (style("✓").green(), style("✗").red());
    let existing = runtime::installed_for(wanted.backend);
    let had_one = existing.is_some();
    let runtime = match existing.filter(|_| !force) {
        Some(runtime) => runtime,
        None => {
            let bar = ProgressBar::new(0);
            bar.set_style(
                ProgressStyle::with_template("  {spinner:.141} Downloading the CUDA runtime  {bytes}/{total_bytes}")
                    .expect("a valid template"),
            );
            bar.enable_steady_tick(std::time::Duration::from_millis(100));
            let dir = match runtime::dir() {
                Ok(dir) => dir,
                Err(e) => {
                    println!("  {bad} The GPU runtime wasn't installed: {e:#}");
                    return;
                }
            };
            let installed = runtime::install(&dir, &wanted, |total, chunk| {
                if let Some(total) = total {
                    bar.set_length(total);
                }
                bar.inc(chunk);
            })
            .await;
            let size = bar.position();
            bar.finish_and_clear();
            match installed {
                Ok(runtime) => {
                    println!(
                        "  {ok} Downloaded the runtime for {} ({}), checked against its SHA-256",
                        wanted.gpu,
                        DecimalBytes(size)
                    );
                    runtime
                }
                Err(e) => {
                    let then = if had_one { "The one installed before stays" } else { "Sessions use the CPU" };
                    println!("  {bad} The GPU runtime wasn't installed: {e:#}. {then}.");
                    return;
                }
            }
        }
    };
    let mut probed = runtime.probe();
    if let Some(missing) = probed.as_ref().err().and_then(|e| e.downcast_ref::<runtime::MissingLibrary>()) {
        let library = missing.0.clone();
        if pull_cuda_libraries(&wanted, &library).await {
            probed = runtime.probe();
        }
    }
    match probed {
        Ok(probe) if probe.ok => {
            runtime.clear_failure();
            println!("  {ok} The CUDA runtime runs on this machine's GPU");
        }
        Ok(probe) => {
            let why = probe.error.unwrap_or_else(|| "it found no GPU to use".into());
            runtime.mark_failed(&why);
            println!("  {bad} The CUDA runtime can't use the GPU yet: {why}. Sessions use the CPU until `edgee reflex check` sees it work.");
        }
        Err(e) => {
            let why = format!("{e:#}");
            runtime.mark_failed(&why);
            println!("  {bad} The CUDA runtime can't run here yet: {why}. Sessions use the CPU until `edgee reflex check` sees it work.");
        }
    }
}

/// NVIDIA's CUDA libraries for the runtime, on a machine whose driver came without them
/// (`library` is the one it missed): offered with their size when there's someone to ask,
/// downloaded into Edgee's folder, checked against the release's SHA-256. True once installed.
#[cfg(unix)]
async fn pull_cuda_libraries(wanted: &reflex::runtime::Wanted, library: &str) -> bool {
    use std::io::IsTerminal;

    use reflex::runtime;
    let (ok, bad) = (style("✓").green(), style("✗").red());
    let size = runtime::libs_size(wanted.target)
        .await
        .map(|bytes| format!(", {}", DecimalBytes(bytes)))
        .unwrap_or_default();
    println!("  The CUDA runtime needs NVIDIA's CUDA libraries, which aren't installed ({library} is missing).");
    if std::io::stdin().is_terminal() {
        let question = format!("Download them into Edgee's folder{size}? No admin rights needed, nothing else changes");
        let yes = dialoguer::Confirm::new().with_prompt(format!("  {question}")).default(true).interact().unwrap_or(false);
        if !yes {
            println!("    {}", style("Install the CUDA 12 toolkit instead, then run `edgee reflex check`").dim());
            return false;
        }
    }
    let dir = match runtime::dir() {
        Ok(dir) => dir,
        Err(e) => {
            println!("  {bad} The CUDA libraries weren't installed: {e:#}");
            return false;
        }
    };
    let bar = ProgressBar::new(0);
    bar.set_style(
        ProgressStyle::with_template("  {spinner:.141} Downloading NVIDIA's CUDA libraries  {bytes}/{total_bytes}")
            .expect("a valid template"),
    );
    bar.enable_steady_tick(std::time::Duration::from_millis(100));
    let installed = runtime::install_libs(&dir, wanted.target, |total, chunk| {
        if let Some(total) = total {
            bar.set_length(total);
        }
        bar.inc(chunk);
    })
    .await;
    let downloaded = bar.position();
    bar.finish_and_clear();
    match installed {
        Ok(folder) => {
            let how = if downloaded > 0 {
                format!("downloaded ({}), checked against their SHA-256", DecimalBytes(downloaded))
            } else {
                "already up to date".to_string()
            };
            println!("  {ok} NVIDIA's CUDA libraries {how}, in {}", style(folder.display()).dim());
            true
        }
        Err(e) => {
            println!("  {bad} The CUDA libraries weren't installed: {e:#}");
            false
        }
    }
}

/// After an install: the model on the device sessions use, on three reference messages, in a
/// few seconds, so a broken download or an unsuited machine shows at once.
fn quick_test(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    if let Some(runtime) = gpu_runtime() {
        if let Ok(report) = runtime.check(dir) {
            if let Some(e) = report.evaluation.filter(|e| e.correct()) {
                let speed = e
                    .typical()
                    .map(|(_, s)| format!(": about {s:.2} s per message on its {}", report.device))
                    .unwrap_or_default();
                println!("  {} Works on this machine{speed}", style("✓").green());
                print_session_setup();
                return Ok(());
            }
        }
    }
    let (device, dtype) = reflex::SessionDevice::from_env()?
        .resolve()
        .ok()
        .flatten()
        .unwrap_or_else(|| {
            let device = reflex::best_device();
            let dtype = reflex::session_dtype(&device);
            (device, dtype)
        });
    let reference = Reference::read(dir)?;
    let place = if device.is_cpu() { "CPU" } else { "GPU" };
    let trial = trial(dir, device, dtype, &reference.first(3), false);
    match &trial.outcome {
        Ok(e) if e.correct() => {
            let speed = e
                .typical()
                .map(|(_, s)| format!(": about {s:.2} s per message on its {place}"))
                .unwrap_or_default();
            println!("  {} Works on this machine{speed}", style("✓").green());
            print_session_setup();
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

#[derive(Deserialize, Serialize, PartialEq)]
struct FileEntry {
    size: u64,
    sha256: String,
}

/// Where a bundle's files are: a folder, or a base URL with the token, if any, its host takes.
#[derive(Debug, PartialEq)]
enum Source {
    Folder(PathBuf),
    Remote { base: String, token: Option<String> },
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
            Source::Remote { .. } => {
                Ok(self.get(name).await?.bytes().await?.to_vec())
            }
        }
    }

    /// Writes `name` to `target`, advancing `bar` by each byte; its SHA-256.
    async fn fetch(&self, name: &str, target: &Path, bar: &ProgressBar) -> Result<String> {
        match self {
            Source::Folder(dir) => copy(&dir.join(name), target, bar),
            Source::Remote { .. } => {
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
            Source::Folder(_) => unreachable!("only remote sources are fetched over HTTP"),
        };
        Ok(request.send().await?.error_for_status()?)
    }
}

/// Where `pull` downloads before a bundle is complete: hidden, so never taken for one.
const STAGING_PREFIX: &str = ".staging-";

/// A bundle's listing and manifest, read before any of its files: a bundle this edgee cannot
/// read is refused before its download, and `files.json` says what to fetch.
struct Remote {
    source: Source,
    files: std::collections::BTreeMap<String, FileEntry>,
    manifest: reflex::Manifest,
}

/// Reads `from`'s `reflex.json` (a few KB) and `files.json`, and checks the bundle is one this
/// edgee reads.
async fn look(from: &str) -> Result<Remote> {
    let source = Source::parse(from, std::env::var("HF_TOKEN").ok())?;
    let raw = source.read("reflex.json").await?;
    // The format first: a later one may not parse as this edgee's manifest at all.
    #[derive(Deserialize)]
    struct Format {
        format: u32,
    }
    let format = serde_json::from_slice::<Format>(&raw)
        .context("The bundle's reflex.json is not a bundle manifest")?
        .format;
    if format != reflex::FORMAT {
        bail!(
            "{from} is a Reflex bundle of format {format}; this edgee reads format {}: update edgee (`edgee update`) or pick another bundle.",
            reflex::FORMAT
        );
    }
    let manifest: reflex::Manifest =
        serde_json::from_slice(&raw).context("The bundle's reflex.json is not a manifest this edgee reads")?;
    manifest.validate()?;
    let listing = source.read("files.json").await?;
    let files = serde_json::from_slice(&listing).context("The bundle's files.json is not a file list")?;
    Ok(Remote { source, files, manifest })
}

/// Installs a bundle into `models`: its manifest checked first, then every file in its
/// `files.json` fetched into a hidden staging folder, its size and SHA-256 checked, and the
/// folder renamed into place under the bundle's run name.
async fn pull(from: &str, models: &Path, force: bool) -> Result<Pulled> {
    let remote = look(from).await?;
    if let Some(dir) = installed_copy(&remote.files, models).filter(|_| !force) {
        return Ok(Pulled::AlreadyThere(dir));
    }
    banner(&format!("{} from {from}", model_name(&remote.manifest)));
    install(&remote.source, &remote.files, models).await.map(Pulled::Installed)
}

/// What a pull did: installed the bundle, or found this exact one already installed.
#[derive(Debug, PartialEq)]
enum Pulled {
    Installed(PathBuf),
    AlreadyThere(PathBuf),
}

/// Reflex Code when Edgee names no source (logged out, or an older API): a fixed revision, since
/// `files.json` comes from the same repo as the files and so cannot catch a substituted one.
const DEFAULT_SOURCE: &str = "hf://edgee/reflex-code@4ec2c299ce62909de3180d160c06183d50336bab";

/// How long a launch waits to learn whether its model is current before it runs the installed one.
const LAUNCH_LOOK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// The source of the bundle format this edgee reads among `sources` (the organization's settings),
/// an hf:// or https:// one only, never a folder or plain http; [`DEFAULT_SOURCE`] when Edgee
/// names none.
fn source_for_this_edgee(sources: Option<&crate::api::ReflexSources>) -> Result<String> {
    let Some(sources) = sources else {
        return Ok(DEFAULT_SOURCE.to_string());
    };
    match sources.get(&reflex::FORMAT.to_string()) {
        Some(s) if s.starts_with("hf://") || s.starts_with("https://") => Ok(s.clone()),
        Some(s) => bail!("Edgee names an unsupported Reflex source: {s} (expected hf:// or https://)"),
        None => bail!(
            "Edgee has no Reflex model this edgee can read (bundle format {}): update edgee (`edgee update`).",
            reflex::FORMAT
        ),
    }
}

/// The source Edgee names for this edgee: the organization's settings with this profile's login,
/// else [`DEFAULT_SOURCE`] (logged out, or no organization).
async fn edgee_source() -> Result<String> {
    let creds = crate::config::read()?;
    let (Some(token), Some(org_id)) = (
        creds.user_token.as_deref().filter(|t| !t.is_empty()),
        creds.org_id.as_deref().filter(|o| !o.is_empty()),
    ) else {
        return source_for_this_edgee(None);
    };
    let org = ApiClient::new(token)?.get_org_reflex(org_id).await?;
    source_for_this_edgee(org.model_sources.as_ref())
}

/// The model `edgee launch claude` runs when the organization runs Reflex on every session: the
/// bundle Edgee names among `sources`, checked at each launch (its `reflex.json` and `files.json`)
/// and installed when it is not yet, the launch waiting, so a new source reaches machines that
/// already have a model. When Edgee or the source cannot be reached in time, the installed model.
pub async fn install_for_launch(sources: Option<&crate::api::ReflexSources>) -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("EDGEE_REFLEX_MODEL") {
        return Ok(PathBuf::from(dir));
    }
    let models = reflex::models_dir();
    let looked = match source_for_this_edgee(sources) {
        Ok(from) => match tokio::time::timeout(LAUNCH_LOOK_TIMEOUT, look(&from)).await {
            Ok(looked) => looked.map(|remote| (from, remote)),
            Err(_) => Err(anyhow::anyhow!("its source did not answer in time")),
        },
        Err(e) => Err(e),
    };
    let (from, remote) = match looked {
        Ok(found) => found,
        Err(e) => {
            return match reflex::default_bundle() {
                Ok(bundle) => {
                    eprintln!(
                        "  {} could not check your organization's model ({e:#}): using the installed one.",
                        style("Reflex:").dim()
                    );
                    Ok(bundle)
                }
                Err(_) => Err(e),
            };
        }
    };
    if let Some(dir) = installed_copy(&remote.files, &models) {
        return Ok(dir);
    }
    let what = if reflex::default_bundle().is_ok() { "updating" } else { "installing" };
    println!(
        "  {} your organization runs Reflex Code: {what} its model on this machine.",
        style("Reflex:").dim()
    );
    banner(&format!("{} from {from}", model_name(&remote.manifest)));
    install(&remote.source, &remote.files, &models).await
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

/// The GPU runtime sessions start, when one works and the setting allows a GPU.
#[cfg(unix)]
fn gpu_runtime() -> Option<reflex::runtime::Runtime> {
    let setting = reflex::SessionDevice::from_env().ok()?;
    reflex::runtime::find().filter(|runtime| reflex::runtime::allowed(setting) && runtime.usable(true))
}

/// Where sessions run the model, how to change it, and what to run next: the end of an install.
fn print_session_setup() {
    println!("  {} {}", style("✓").green(), session_setup());
    println!(
        "    {}",
        style("Change it with EDGEE_REFLEX_DEVICE=gpu, cpu or off · `edgee reflex check` compares the GPU and the CPU").dim()
    );
    println!("\n  Next: `EDGEE_ANNOTATE=1 edgee launch claude` uses it.");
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
        SessionDevice::Off => return format!("Sessions don't run it: {var}=off, no annotation suggestions"),
    };
    #[cfg(unix)]
    if let Some(runtime) = gpu_runtime() {
        return format!(
            "Sessions run it on the GPU, through the {} runtime, in float16 ({why})",
            runtime.backend
        );
    }
    match setting.resolve() {
        Ok(Some((device, dtype))) => format!(
            "Sessions run it on the {}, in {} ({why})",
            reflex::device_name(&device),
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
            reflex::device_name(&device),
            dtype_name(dtype)
        ),
        Ok(None) => format!("off, set by {var}=off"),
        Err(_) => format!("not run: no GPU for {var}=gpu"),
    }
}

/// What is installed, which model sessions use and how they run it, and whether Edgee has a
/// newer one for this machine (asked briefly: logged out, offline or slow, that line is left out).
async fn status() -> Result<()> {
    let models = reflex::models_dir();
    let mut installed = reflex::installed()?;
    if installed.is_empty() {
        println!(
            "  {} no model installed yet: `edgee reflex pull` installs Edgee's model.",
            style("Reflex ·").bold()
        );
        if let Some(line) = latest_line(&models).await {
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
        if let Err(e) = checked {
            println!("      {}", style(format!("{name}: {e:#}")).yellow());
        }
    }
    if let Some(line) = latest_line(&models).await {
        println!("\n  {line}");
    }
    #[cfg(unix)]
    {
        println!("\n  {}", daemon_line().await);
        for line in runtime_lines() {
            println!("  {line}");
        }
    }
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

/// The GPU runtimes sessions can start, and why one isn't used if it failed.
#[cfg(unix)]
fn runtime_lines() -> Vec<String> {
    use reflex::runtime;
    let label = style("Runtime ·").bold();
    if let Some(binary) = std::env::var_os(runtime::VARIABLE) {
        return vec![format!(
            "{label} {} (from {}): sessions start it in place of this edgee's own daemon",
            PathBuf::from(binary).display(),
            runtime::VARIABLE
        )];
    }
    runtime::installed()
        .into_iter()
        .map(|(runtime, record)| match runtime.failure() {
            None => {
                let libs = if runtime::installed_libs().is_some() { ", with Edgee's copy of the CUDA libraries" } else { "" };
                format!("{label} {} for this edgee ({}{libs}) · sessions use it for the GPU", record.backend, record.target)
            }
            Some(why) if runtime::passing(&why) => format!(
                "{label} {} · {} · the next Claude Code session tries it again",
                record.backend,
                style(format!("not used for now: {why}")).yellow()
            ),
            Some(why) => format!(
                "{label} {} · {} · `edgee reflex check` tries it again",
                record.backend,
                style(format!("not used: {why}")).yellow()
            ),
        })
        .collect()
}

/// The model Edgee names for this edgee, against what is installed in `models`; None when
/// offline or slow (five seconds at most, so `status` stays quick). One this edgee cannot read,
/// or a failure to say, shows why.
async fn latest_line(models: &Path) -> Option<String> {
    let ask = async {
        let from = edgee_source().await?;
        look(&from).await
    };
    let remote = match tokio::time::timeout(LAUNCH_LOOK_TIMEOUT, ask).await.ok()? {
        Ok(remote) => remote,
        Err(e) => return Some(style(format!("{e:#}")).dim().to_string()),
    };
    let name = model_name(&remote.manifest);
    Some(if installed_copy(&remote.files, models).is_some() {
        format!("{} Up to date: Edgee's model is {name}.", style("✓").green())
    } else {
        format!("{} Edgee names {name}: `edgee reflex pull` installs it.", style("↑").cyan())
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

/// Removes the GPU runtimes `edgee reflex pull` installed, with Edgee's copy of the CUDA
/// libraries: sessions then use the CPU.
#[cfg(unix)]
fn remove_runtimes() -> Result<()> {
    let dir = reflex::runtime::dir()?;
    if !dir.exists() {
        println!("  No GPU runtime is installed");
        return Ok(());
    }
    let size = folder_size(&dir);
    std::fs::remove_dir_all(&dir)?;
    println!(
        "  {} Removed the GPU runtime and Edgee's CUDA libraries ({} freed). Sessions use the CPU; `edgee reflex pull` installs them again",
        style("✓").green(),
        DecimalBytes(size)
    );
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
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .filter_map(|e| e.ok())
        .filter_map(|e| Some((e.path(), e.metadata().ok()?)))
        .map(|(path, meta)| if meta.is_dir() { folder_size(&path) } else { meta.len() })
        .sum()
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
    fn launch_installs_the_source_edgee_names_for_this_format() {
        assert_eq!(source_for_this_edgee(None).unwrap(), DEFAULT_SOURCE);
        assert!(DEFAULT_SOURCE.contains('@'), "the default is pinned to a revision");
        let this = reflex::FORMAT.to_string();
        let named = |source: &str| crate::api::ReflexSources::from([(this.clone(), source.to_string())]);
        for accepted in ["hf://edgee/reflex-code@v2", "https://models.example.com/reflex"] {
            assert_eq!(source_for_this_edgee(Some(&named(accepted))).unwrap(), accepted);
        }
        for refused in ["/tmp/bundle", "http://models.example.com/reflex", "file:///tmp"] {
            assert!(source_for_this_edgee(Some(&named(refused))).is_err(), "{refused}");
        }
        let other = crate::api::ReflexSources::from([((reflex::FORMAT + 1).to_string(), "hf://edgee/next".to_string())]);
        let e = source_for_this_edgee(Some(&other)).unwrap_err();
        assert!(e.to_string().contains("update edgee"), "{e}");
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
        // Refused from its manifest, before anything is fetched: nothing installed or staged.
        assert!(!models.exists() || std::fs::read_dir(&models).unwrap().count() == 0);
    }

    #[tokio::test]
    async fn pull_refuses_a_bundle_this_edgee_cannot_serve() {
        let (source, models) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let newer = MANIFEST.replace(r#""format": 1"#, r#""format": 2"#);
        bundle(source.path(), &[("reflex.json", &newer)]);
        let err = pull(source.path().to_str().unwrap(), models.path(), false).await.unwrap_err();
        assert!(format!("{err:#}").contains("this edgee reads format 1: update edgee"), "{err:#}");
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

    /// `files` and the files.json listing them, as a bundle at a URL serves them.
    fn with_listing(files: &[(&'static str, &'static str)]) -> Vec<(&'static str, &'static str)> {
        let listing: std::collections::BTreeMap<String, FileEntry> =
            files.iter().map(|(name, content)| (name.to_string(), entry(content))).collect();
        let listing: &'static str = Box::leak(serde_json::to_string(&listing).unwrap().into_boxed_str());
        let mut served = files.to_vec();
        served.push(("files.json", listing));
        served
    }

    #[tokio::test]
    async fn pulls_a_served_bundle_checked_against_its_files_json_once() {
        let base = serve_files(with_listing(&[("reflex.json", MANIFEST), ("model.safetensors", "weights")])).await;
        let models = tempfile::tempdir().unwrap();
        let Pulled::Installed(dest) = pull(&base, models.path(), false).await.unwrap() else {
            panic!("installed")
        };
        assert_eq!(dest, models.path().join("run-1"));
        assert_eq!(std::fs::read_to_string(dest.join("model.safetensors")).unwrap(), "weights");
        assert_eq!(pull(&base, models.path(), false).await.unwrap(), Pulled::AlreadyThere(dest));
    }

    #[tokio::test]
    async fn a_bundle_of_another_format_is_refused_before_its_download() {
        // Only reflex.json is served: reading anything else would fail with another error.
        let next = MANIFEST.replacen(
            &format!("\"format\": {}", reflex::FORMAT),
            &format!("\"format\": {}", reflex::FORMAT + 1),
            1,
        );
        assert_ne!(next, MANIFEST, "the test manifest names its format");
        let base = serve_files(vec![("reflex.json", Box::leak(next.into_boxed_str()))]).await;
        let models = tempfile::tempdir().unwrap();
        let err = pull(&base, models.path(), false).await.unwrap_err();
        assert!(err.to_string().contains("update edgee"), "{err}");
        assert!(!models.path().exists() || std::fs::read_dir(models.path()).unwrap().count() == 0);
    }

    #[tokio::test]
    async fn a_file_other_than_files_json_lists_installs_nothing() {
        let base = serve_files(vec![("reflex.json", MANIFEST), ("model.safetensors", "swapped")]).await;
        let models = tempfile::tempdir().unwrap();
        let files = [("reflex.json", MANIFEST), ("model.safetensors", "weights")]
            .map(|(name, content)| (name.to_string(), entry(content)))
            .into();
        let source = Source::Remote { base, token: None };
        let err = install(&source, &files, models.path()).await.unwrap_err();
        assert!(err.to_string().contains("model.safetensors does not match"), "{err}");
        assert_eq!(std::fs::read_dir(models.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_folders_size_counts_its_subfolders() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("runtime.json"), [0u8; 10]).unwrap();
        std::fs::create_dir_all(dir.path().join("cuda12-libs")).unwrap();
        std::fs::write(dir.path().join("cuda12-libs/libcublas.so.12"), [0u8; 1000]).unwrap();
        assert_eq!(folder_size(dir.path()), 1010);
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
        let results = timings
            .iter()
            .map(|&(tokens, ms)| reference::SampleResult {
                tokens,
                same_layout: true,
                gap: 0.0,
                same_picks: 1,
                picks: 1,
                ms,
                exchange: false,
            })
            .collect();
        Evaluation {
            samples: timings.len(),
            mismatched: 0,
            worst: if correct { 0.0 } else { 0.5 },
            picks: 3,
            total_picks: 3,
            tolerance: 1e-3,
            results,
        }
    }

    fn ran(correct: bool, ms: f64) -> Trial {
        Trial {
            name: "CPU".into(),
            cpu: true,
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
        std::fs::write(source.path().join("reflex.json"), MANIFEST).unwrap();
        std::fs::write(
            source.path().join("files.json"),
            r#"{"../escape": {"size": 1, "sha256": "00"}}"#,
        )
        .unwrap();
        let err = pull(source.path().to_str().unwrap(), models.path(), false).await.unwrap_err();
        assert!(err.to_string().contains("unsafe file name"), "{err}");
    }
}
