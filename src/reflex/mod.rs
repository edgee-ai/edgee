//! Reflex, Edgee's turn classifier, run on this machine.
//!
//! A bundle (written by `reflex-export` in Edgee's Reflex project) holds a Qwen3 backbone with
//! its fine-tuning merged in, the tokenizer, a small decision head, and `reflex.json`: the
//! questions to ask and how to ask them. The experimental data sensitivity question from the
//! Space can join a message or exchange pass without changing the bundle's reference set.
//!
//! Bundles live under `<data dir>/models/reflex/<run>/`. Install one with `edgee reflex pull`
//! or let `edgee reflex playground` install Reflex Code when no compatible bundle is available.

#[cfg(unix)]
pub mod daemon;
mod encode;
mod head;
mod qwen3;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{bail, Context, Result};
use candle_core::{DType, Device, Tensor};
use candle_nn::VarBuilder;
use serde::Deserialize;
use tokenizers::Tokenizer;

pub use encode::Encoded;
pub(crate) use encode::PassTooLong;
use head::{Head, HeadConfig};
use qwen3::{Backbone, Config};
use reflex_proxy::session::Labeller;
#[cfg(unix)]
use reflex_proxy::session::Session;
use reflex_proxy::DATA_SENSITIVITY;
pub use reflex_proxy::{Answer, Ask, Label};

/// The `reflex.json` format this build reads.
pub const FORMAT: u32 = 1;

/// `reflex.json`: what the bundle's model was trained to answer, and how to ask it.
#[derive(Debug, Clone, Deserialize)]
pub struct Manifest {
    pub format: u32,
    /// The model's name and version (`reflex-lite`, `0.2.1`); bundles before them have none.
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    pub run: String,
    pub base_model: String,
    pub readout_token: String,
    pub prefix: String,
    pub question_template: String,
    pub answer_template: String,
    pub max_state_chars: usize,
    pub head: HeadConfig,
    pub questions: Vec<Question>,
    pub capability: Capability,
    /// How an exchange is laid out, for the questions that read one.
    #[serde(default)]
    pub exchange: Option<ExchangeFormat>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Question {
    pub name: String,
    pub instructions: String,
    pub values: Vec<String>,
    pub candidates: Vec<String>,
    #[serde(default)]
    pub reads: Reads,
}

// Keep the wording and candidate order aligned with the Reflex Code Space's reflex.py.
fn sensitivity_question(exchange: bool) -> Question {
    Question {
        name: DATA_SENSITIVITY.into(),
        instructions: "Does this task involve confidential information that may require restricted processing?".into(),
        values: vec!["standard".into(), "restricted".into()],
        candidates: vec![
            "Normal: routine software work, public information, synthetic examples, or ordinary internal code without confidential data.".into(),
            "Restricted: involves credentials, private customer or medical records, financial data, confidential business information, trade secrets, or other sensitive material.".into(),
        ],
        reads: if exchange { Reads::Exchange } else { Reads::Message },
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SensitivitySource {
    Native,
    Space,
}

impl Manifest {
    fn sensitivity_source(&self) -> Option<SensitivitySource> {
        if let Some(q) = self.questions.iter().find(|q| q.name == DATA_SENSITIVITY) {
            let compatible = self.capability.question != DATA_SENSITIVITY
                && (q.values == ["standard", "restricted"]
                    || q.values == ["restricted", "standard"]);
            return compatible.then_some(SensitivitySource::Native);
        }
        (self.name.as_deref() == Some("reflex-code") && self.exchange.is_some())
            .then_some(SensitivitySource::Space)
    }

    pub(crate) fn supports_sensitivity(&self) -> bool {
        self.sensitivity_source().is_some()
    }

    // The UI expects a sensitivity result even on the first turn. A native exchange
    // question uses the bundle's placeholders for missing history.
    pub(crate) fn question_names(&self, include_exchange: bool, sensitivity: bool) -> Vec<String> {
        self.questions
            .iter()
            .filter(|q| {
                q.name != DATA_SENSITIVITY && (include_exchange || q.reads == Reads::Message)
            })
            .map(|q| q.name.clone())
            .chain(
                (sensitivity && self.supports_sensitivity()).then(|| DATA_SENSITIVITY.to_owned()),
            )
            .collect()
    }

    fn extra_sensitivity(&self, ask: &Ask) -> Option<Question> {
        let requested = ask.questions?.iter().any(|name| name == DATA_SENSITIVITY);
        (requested && self.sensitivity_source() == Some(SensitivitySource::Space))
            .then(|| sensitivity_question(ask.has_exchange()))
    }

    /// The model as people read it: `reflex-code 0.2.1`, or the run's name for a bundle
    /// exported before names and versions.
    pub fn display_name(&self) -> String {
        match (&self.name, &self.version) {
            (Some(name), Some(version)) => format!("{name} {version}"),
            _ => self.run.clone(),
        }
    }

    /// The model as its labels name it, to the gateway and the console: `reflex-code-0.2.1`,
    /// in the characters a label's `run` may hold (no space), or the run's name without one.
    pub fn label_name(&self) -> String {
        match (&self.name, &self.version) {
            (Some(name), Some(version)) => format!("{name}-{version}"),
            _ => self.run.clone(),
        }
    }

    /// Reads `<dir>/reflex.json` and checks it is a manifest this build can serve.
    pub fn read(dir: &Path) -> Result<Self> {
        let path = dir.join("reflex.json");
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("Reading {}", path.display()))?;
        let manifest: Self = serde_json::from_str(&text)
            .context("Reflex: reflex.json is not a bundle manifest this build reads")?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// Everything the runtime relies on, checked before a bundle is installed or loaded: a
    /// bad bundle is refused with a reason instead of panicking mid-request.
    pub fn validate(&self) -> Result<()> {
        if self.format != FORMAT {
            bail!(
                "Reflex bundle format {} is not supported by this edgee (reads {FORMAT}): update edgee or the bundle.",
                self.format
            );
        }
        if !is_run_name(&self.run) {
            bail!(
                "Reflex: the bundle's run name {:?} is not a plain folder name",
                self.run
            );
        }
        let head = &self.head;
        if head.heads == 0 || head.width == 0 || !head.width.is_multiple_of(head.heads) {
            bail!("Reflex: the head's width must be a positive multiple of its heads");
        }
        if self.questions.is_empty() {
            bail!("Reflex: the bundle asks no question");
        }
        let mut names = std::collections::HashSet::new();
        for q in &self.questions {
            if !names.insert(&q.name) {
                bail!("Reflex: the bundle asks {} twice", q.name);
            }
            if q.candidates.len() < 2 || q.values.len() != q.candidates.len() {
                bail!(
                    "Reflex: {} needs at least two candidates, each with a value",
                    q.name
                );
            }
            if q.reads == Reads::Exchange && self.exchange.is_none() {
                bail!(
                    "Reflex: {} reads the exchange, but the bundle has no exchange layout",
                    q.name
                );
            }
        }
        let cap = &self.capability;
        if !self.questions.iter().any(|q| q.name == cap.question) {
            bail!(
                "Reflex: the capability question {} is not asked",
                cap.question
            );
        }
        if cap.tiers.len() != cap.thresholds.len() + 1
            || cap.thresholds.windows(2).any(|w| w[0] >= w[1])
        {
            bail!("Reflex: the capability needs one tier more than its rising thresholds");
        }
        Ok(())
    }
}

/// A run name is a folder under the models directory: letters, digits, `.`, `_` and `-`,
/// not starting with a dot (so never `..`, a hidden folder, or a path).
pub fn is_run_name(run: &str) -> bool {
    !run.is_empty()
        && run.len() <= 128
        && !run.starts_with('.')
        && run
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

/// What a question reads: the message alone, or the exchange that led to it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Reads {
    #[default]
    Message,
    Exchange,
}

/// The exchange's layout, as Reflex's `reaction_state` builds it: the developer's previous
/// message (its first `previous_chars` characters), the agent's last reply (its start and
/// end, past `reply_chars`) and the new message, each under its label.
#[derive(Debug, Clone, Deserialize)]
pub struct ExchangeFormat {
    pub previous_label: String,
    pub reply_label: String,
    pub new_label: String,
    pub none: String,
    pub separator: String,
    pub cut: String,
    pub previous_chars: usize,
    pub reply_chars: usize,
}

impl ExchangeFormat {
    /// The text the exchange questions read. Lengths count characters, as Python does.
    pub fn state(&self, previous: Option<&str>, reply: Option<&str>, new: &str) -> String {
        let reply = reply.map(|r| {
            if r.chars().count() <= self.reply_chars {
                return r.to_string();
            }
            let half = self.reply_chars / 2;
            let tail: Vec<char> = r.chars().rev().take(half).collect();
            let start: String = r.chars().take(half).collect();
            format!(
                "{start}{}{}",
                self.cut,
                tail.iter().rev().collect::<String>()
            )
        });
        let or_none = |text: Option<&str>| match text {
            Some(t) if !t.is_empty() => t.to_string(),
            _ => self.none.clone(),
        };
        let previous: String = or_none(previous)
            .chars()
            .take(self.previous_chars)
            .collect();
        [
            format!("{}{previous}", self.previous_label),
            format!("{}{}", self.reply_label, or_none(reply.as_deref())),
            format!("{}{new}", self.new_label),
        ]
        .join(&self.separator)
    }
}

/// How the capability question's level probabilities become a tier.
#[derive(Debug, Clone, Deserialize)]
pub struct Capability {
    pub question: String,
    pub tiers: Vec<String>,
    pub thresholds: Vec<f64>,
}

/// A loaded bundle, ready to label messages.
pub struct Bundle {
    pub manifest: Manifest,
    tokenizer: Tokenizer,
    prefix: Vec<u32>,
    branches: BTreeMap<String, encode::Question>,
    max_pass_tokens: Option<usize>,
    backbone: Backbone,
    head: Head,
}

/// Where bundles are installed: `<data dir>/models/reflex`.
pub fn models_dir() -> PathBuf {
    crate::config::global_data_dir()
        .join("models")
        .join("reflex")
}

/// The name to show for the bundle in `dir`: its manifest's, or the folder's when there is none.
pub fn name_of(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("reflex.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Manifest>(&text).ok())
        .map_or_else(
            || {
                dir.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            },
            |m| m.display_name(),
        )
}

/// The name to show for the installed model `run`, as the daemon reports it (its folder).
pub fn name_of_run(run: &str) -> String {
    name_of(&models_dir().join(run))
}

/// The installed bundle to use: `EDGEE_REFLEX_MODEL` if set, else the newest installed one
/// this build can serve.
pub fn default_bundle() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("EDGEE_REFLEX_MODEL") {
        return Ok(PathBuf::from(dir));
    }
    let installed = installed()?;
    if installed.is_empty() {
        bail!(
            "No Reflex model installed in {}. Install one with `edgee reflex pull`.",
            models_dir().display()
        );
    }
    installed
        .into_iter()
        .filter(|(dir, _)| Manifest::read(dir).is_ok())
        .max_by_key(|(_, modified)| *modified)
        .map(|(dir, _)| dir)
        .with_context(|| {
            format!(
                "No Reflex model in {} works with this edgee. Update edgee, or install a newer one with `edgee reflex pull`.",
                models_dir().display()
            )
        })
}

/// The installed bundles, with when each was installed. A bundle is a folder `pull` finished:
/// `files.json` is written last, so a download cut short, left in a hidden staging folder,
/// never counts.
pub fn installed() -> Result<Vec<(PathBuf, std::time::SystemTime)>> {
    installed_in(&models_dir())
}

/// The complete bundles in the models folder `dir`.
pub fn installed_in(dir: &Path) -> Result<Vec<(PathBuf, std::time::SystemTime)>> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        let hidden = path
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with('.'));
        let manifest = path.join("reflex.json");
        if !hidden && manifest.is_file() && path.join("files.json").is_file() {
            found.push((path, std::fs::metadata(manifest)?.modified()?));
        }
    }
    Ok(found)
}

/// Start the session proxy and renew its daemon lease until the agent exits.
#[cfg(unix)]
pub async fn start(
    bundle: PathBuf,
    gateway: &str,
    org_reflex: bool,
    page: Option<reflex_proxy::page::Page>,
) -> Result<crate::local_proxy::LocalProxy> {
    let lease = uuid::Uuid::new_v4().to_string();
    let joined = daemon::ensure(&bundle, &lease, 0, None).await?;
    let status = joined.status;
    let remote = reflex_proxy::daemon::Remote::new(&daemon::socket()?, &status)?;
    let loading = !status.is_ready();
    let mut session = Session::ready(remote);
    if let Some(page) = page {
        if status.annotation_page {
            session = session.with_page(page);
        } else {
            let message = "The running daemon has no annotation page. After other sessions finish, run `edgee reflex stop` and relaunch.";
            if !org_reflex {
                anyhow::bail!(message);
            }
            eprintln!("  Annotation off: {message}");
        }
    }
    // `bundle` may live outside the models folder (`EDGEE_REFLEX_MODEL`).
    let name = if status.run == daemon::run_of(&bundle) {
        name_of(&bundle)
    } else {
        name_of_run(&status.run)
    };
    let info = crate::local_proxy::ReflexInfo {
        name,
        device: Some(status.device),
        loading,
        shared: joined.shared,
    };
    let mut proxy = crate::local_proxy::LocalProxy::serve(session, gateway, info)?;
    proxy.keep_alive(daemon::keep_alive(bundle, lease, proxy.page_socket()));
    Ok(proxy)
}

/// The same, with [`reflex_proxy::session::Simulated`] in place of a model: for trying a session
/// end to end without one (`EDGEE_REFLEX_SIMULATE=1`, debug builds only).
#[cfg(all(unix, debug_assertions))]
pub fn simulated(gateway: &str) -> Result<crate::local_proxy::LocalProxy> {
    let session = Session::ready(reflex_proxy::session::Simulated);
    let info = crate::local_proxy::ReflexInfo {
        name: "simulated".into(),
        ..Default::default()
    };
    crate::local_proxy::LocalProxy::serve(session, gateway, info)
}

/// The Mac's GPU, when this build can use one (the `reflex-metal` feature).
pub fn gpu() -> Option<Device> {
    #[cfg(feature = "reflex-metal")]
    if let Ok(device) = Device::new_metal(0) {
        return Some(device);
    }
    None
}

/// The best device this build can use: the GPU when there is one, else the CPU.
pub fn best_device() -> Device {
    gpu().unwrap_or(Device::Cpu)
}

/// The precision sessions run in on `device`: float16 on a GPU (half the memory of float32,
/// within 0.02 of it), float32 on the CPU, where 16 bits are no faster.
pub fn session_dtype(device: &Device) -> DType {
    if device.is_cpu() {
        DType::F32
    } else {
        DType::F16
    }
}

/// Where sessions run Reflex, from `EDGEE_REFLEX_DEVICE`: `auto` (the default: the GPU when
/// there is one, else the CPU), `gpu`, `cpu`, or `off` (no Reflex on this machine). `edgee reflex check` says which suits the machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionDevice {
    Auto,
    Gpu,
    Cpu,
    Off,
}

impl SessionDevice {
    pub const VARIABLE: &'static str = "EDGEE_REFLEX_DEVICE";

    /// The setting as `EDGEE_REFLEX_DEVICE` spells it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Gpu => "gpu",
            Self::Cpu => "cpu",
            Self::Off => "off",
        }
    }

    pub fn from_env() -> Result<Self> {
        Self::parse(std::env::var(Self::VARIABLE).ok().as_deref())
    }

    pub fn parse(value: Option<&str>) -> Result<Self> {
        match value.map(str::trim).filter(|v| !v.is_empty()) {
            None | Some("auto") => Ok(Self::Auto),
            Some("gpu") | Some("metal") => Ok(Self::Gpu),
            Some("cpu") => Ok(Self::Cpu),
            Some("off") => Ok(Self::Off),
            Some(other) => bail!(
                "{}={other} is not one of auto, gpu, cpu or off",
                Self::VARIABLE
            ),
        }
    }

    /// The device and precision sessions run on; None when off.
    pub fn resolve(self) -> Result<Option<(Device, DType)>> {
        let device = match self {
            Self::Off => return Ok(None),
            Self::Cpu => Device::Cpu,
            Self::Auto => best_device(),
            Self::Gpu => gpu().with_context(|| {
                format!(
                    "{}=gpu, but this machine or this edgee has no GPU Reflex can use",
                    Self::VARIABLE
                )
            })?,
        };
        let dtype = session_dtype(&device);
        Ok(Some((device, dtype)))
    }
}

impl Labeller for Bundle {
    fn run(&self) -> &str {
        &self.manifest.run
    }

    fn questions(&self) -> Vec<String> {
        self.manifest.question_names(true, true)
    }

    fn label(&self, ask: &Ask) -> Result<Label> {
        Bundle::label(self, ask)
    }
}

fn token_ids(tokenizer: &Tokenizer, text: &str) -> Result<Vec<u32>> {
    Ok(tokenizer
        .encode(text, false)
        .map_err(|e| anyhow::anyhow!("Reflex: tokenizing: {e}"))?
        .get_ids()
        .to_vec())
}

impl Bundle {
    /// Load the bundle in `dir` on `device`, running the backbone in `dtype` (the head always
    /// runs in float32 on the CPU: it is tiny).
    pub fn load(dir: &Path, device: &Device, dtype: DType) -> Result<Self> {
        let manifest = Manifest::read(dir)?;
        let mut tokenizer = Tokenizer::from_file(dir.join("tokenizer.json"))
            .map_err(|e| anyhow::anyhow!("Reflex: loading tokenizer.json: {e}"))?;
        // Special tokens typed in a message are plain text: a message cannot fake a readout.
        tokenizer.set_encode_special_tokens(true);
        let readout_id = tokenizer
            .token_to_id(&manifest.readout_token)
            .with_context(|| format!("Reflex: the tokenizer has no {}", manifest.readout_token))?;

        // Only the input state changes between requests. The fallback sensitivity
        // prompt has identical tokens whether it reads a message or an exchange.
        let prefix = token_ids(&tokenizer, &manifest.prefix)?;
        let extra = (manifest.sensitivity_source() == Some(SensitivitySource::Space))
            .then(|| sensitivity_question(false));
        let mut branches = BTreeMap::new();
        for q in manifest.questions.iter().chain(extra.iter()) {
            let prompt = manifest
                .question_template
                .replace("{instructions}", &q.instructions);
            let mut asked = token_ids(&tokenizer, &prompt)?;
            asked.push(readout_id);
            let mut candidates = Vec::with_capacity(q.candidates.len());
            for (i, candidate) in q.candidates.iter().enumerate() {
                let text = manifest
                    .answer_template
                    .replace("{i}", &i.to_string())
                    .replace("{text}", candidate);
                let mut ids = token_ids(&tokenizer, &text)?;
                ids.push(readout_id);
                candidates.push(ids);
            }
            branches.insert(q.name.clone(), (asked, candidates));
        }

        let config_path = dir.join("config.json");
        let config: Config = serde_json::from_str(
            &std::fs::read_to_string(&config_path)
                .with_context(|| format!("Reading {}", config_path.display()))?,
        )
        .context("Reflex: reading config.json")?;
        config.validate()?;
        // SAFETY: the bundle's files are memory-mapped read-only; edgee never writes them
        // while loaded.
        let backbone = unsafe {
            VarBuilder::from_mmaped_safetensors(&[dir.join("model.safetensors")], dtype, device)?
        };
        let backbone = Backbone::new(&config, backbone)?;
        let head = unsafe {
            VarBuilder::from_mmaped_safetensors(
                &[dir.join("head.safetensors")],
                DType::F32,
                &Device::Cpu,
            )?
        };
        let head = Head::new(&manifest.head, head)?;
        Ok(Self {
            manifest,
            tokenizer,
            prefix,
            branches,
            max_pass_tokens: None,
            backbone,
            head,
        })
    }

    pub(crate) fn with_max_pass_tokens(mut self, limit: usize) -> Self {
        self.max_pass_tokens = Some(limit);
        self
    }

    /// Count raw user input before expanding it into questions and attention masks.
    pub(crate) fn input_tokens(&self, text: &str) -> Result<usize> {
        Ok(token_ids(&self.tokenizer, text)?.len())
    }

    /// The questions that read `reads`, in the manifest's order.
    pub fn questions_reading(&self, reads: Reads) -> Vec<&Question> {
        self.manifest
            .questions
            .iter()
            .filter(|q| q.reads == reads)
            .collect()
    }

    /// The layout of `text` (cut to the bundle's limit) with the questions on the message.
    pub fn encode(&self, text: &str) -> Result<Encoded> {
        self.encode_for(&self.cut(text), &self.questions_reading(Reads::Message))
    }

    /// The layout of the exchange with the questions on it.
    pub fn encode_exchange(
        &self,
        previous: Option<&str>,
        reply: Option<&str>,
        text: &str,
    ) -> Result<Encoded> {
        let state = self.exchange_state(previous, reply, text)?;
        self.encode_for(&state, &self.questions_reading(Reads::Exchange))
    }

    fn cut(&self, text: &str) -> String {
        text.chars().take(self.manifest.max_state_chars).collect()
    }

    fn exchange_state(
        &self,
        previous: Option<&str>,
        reply: Option<&str>,
        text: &str,
    ) -> Result<String> {
        let format = self
            .manifest
            .exchange
            .as_ref()
            .context("Reflex: this bundle has no exchange layout")?;
        Ok(format.state(previous, reply, &self.cut(text)))
    }

    /// `state` after the prefix, then each of `questions` with its candidates.
    fn encode_for(&self, state: &str, questions: &[&Question]) -> Result<Encoded> {
        let mut shared = self.prefix.clone();
        shared.extend(token_ids(&self.tokenizer, state)?);
        let mut asked_questions = Vec::with_capacity(questions.len());
        for q in questions {
            let branch = self
                .branches
                .get(&q.name)
                .context("Reflex: unknown question")?;
            asked_questions.push(branch.clone());
        }
        Ok(encode::tree(shared, asked_questions, self.max_pass_tokens)?)
    }

    /// Each question's answer probabilities for an encoded message, in the manifest's order.
    pub fn probabilities(&self, encoded: &Encoded) -> Result<Vec<Vec<f32>>> {
        let hidden =
            self.backbone
                .forward(&encoded.input_ids, &encoded.position_ids, &encoded.allowed)?;
        let picks = Tensor::new(encoded.readouts.as_slice(), self.backbone.device())?;
        let readouts = hidden
            .index_select(&picks, 0)?
            .to_dtype(DType::F32)?
            .to_device(&Device::Cpu)?;
        let mut out = Vec::with_capacity(encoded.groups.len());
        let mut start = 0;
        for &size in &encoded.groups {
            let logits = self.head.forward(&readouts.narrow(0, start, size)?)?;
            out.push(candle_nn::ops::softmax_last_dim(&logits)?.to_vec1::<f32>()?);
            start += size;
        }
        Ok(out)
    }

    /// Label a message: the asked questions' answers, timed. The questions on the message
    /// share one pass, those on the exchange another.
    pub fn label(&self, ask: &Ask) -> Result<Label> {
        let started = Instant::now();
        let extra = self.manifest.extra_sensitivity(ask);
        let asked: Vec<&Question> = match ask.questions {
            Some(names) => names
                .iter()
                .map(|name| {
                    self.manifest
                        .questions
                        .iter()
                        .chain(extra.iter())
                        .find(|q| &q.name == name)
                        .with_context(|| {
                            format!("Reflex: {} was not trained on {name}", self.manifest.run)
                        })
                })
                .collect::<Result<_>>()?,
            None => self
                .manifest
                .questions
                .iter()
                .filter(|q| q.reads == Reads::Message || ask.has_exchange())
                .collect(),
        };
        let mut answers = BTreeMap::new();
        let mut tokens = 0;
        for reads in [Reads::Message, Reads::Exchange] {
            let questions: Vec<&Question> =
                asked.iter().copied().filter(|q| q.reads == reads).collect();
            if questions.is_empty() {
                continue;
            }
            let state = match reads {
                Reads::Message => self.cut(ask.text),
                Reads::Exchange => self.exchange_state(ask.previous, ask.reply, ask.text)?,
            };
            let encoded = self.encode_for(&state, &questions)?;
            tokens += encoded.len();
            for (q, p) in questions.iter().zip(self.probabilities(&encoded)?) {
                answers.insert(q.name.clone(), self.answer(q, &p));
            }
        }
        let ms = started.elapsed().as_secs_f64() * 1000.0;
        Ok(Label {
            run: self.manifest.label_name(),
            answers,
            ms: (ms * 10.0).round() / 10.0,
            tokens,
        })
    }

    fn answer(&self, question: &Question, p: &[f32]) -> Answer {
        let p: Vec<f64> = p.iter().map(|&x| x as f64).collect();
        let cap = &self.manifest.capability;
        if question.name == cap.question {
            let (score, tier, confidence) = capability(&p, cap);
            return Answer::Capability {
                score: round4(score),
                tier,
                confidence: round4(confidence),
                probabilities: p.iter().copied().map(round4).collect(),
            };
        }
        let best = (0..p.len())
            .max_by(|&a, &b| p[a].total_cmp(&p[b]))
            .unwrap_or(0);
        Answer::Choice {
            choice: question.values[best].clone(),
            confidence: round4(p[best]),
            probabilities: question
                .values
                .iter()
                .cloned()
                .zip(p.iter().copied().map(round4))
                .collect(),
        }
    }
}

/// The capability's score (the probability-weighted level over the top level), its tier,
/// and how likely the message needs at least that tier (for the lowest tier: that tier).
fn capability(p: &[f64], cap: &Capability) -> (f64, String, f64) {
    let total: f64 = p.iter().sum();
    let top = (p.len() - 1) as f64;
    let raw: f64 = p
        .iter()
        .enumerate()
        .map(|(level, x)| level as f64 * x)
        .sum::<f64>()
        / total;
    let score = if raw.is_nan() {
        1.0
    } else {
        (raw / top).clamp(0.0, 1.0)
    };
    let level = cap
        .thresholds
        .iter()
        .position(|&t| score <= t)
        .unwrap_or(cap.tiers.len() - 1);
    let confidence = if level == 0 {
        p[0] / total
    } else {
        p[level..].iter().sum::<f64>() / total
    };
    (score, cap.tiers[level].clone(), confidence)
}

fn round4(x: f64) -> f64 {
    (x * 10_000.0).round() / 10_000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cap() -> Capability {
        Capability {
            question: "capability".into(),
            tiers: ["low", "medium", "high", "max"].map(String::from).to_vec(),
            thresholds: vec![0.2, 0.5, 0.8],
        }
    }

    fn exchange() -> ExchangeFormat {
        ExchangeFormat {
            previous_label: "Developer's previous message:\n".into(),
            reply_label: "Agent's last reply:\n".into(),
            new_label: "Developer's new message:\n".into(),
            none: "(none)".into(),
            separator: "\n\n".into(),
            cut: "\n[...]\n".into(),
            previous_chars: 1000,
            reply_chars: 1500,
        }
    }

    #[test]
    fn the_exchange_is_laid_out_like_reaction_state() {
        // The cases of reflex's test_reaction_state_cuts_like_the_gateway.
        let reply = "a".repeat(700) + &"b".repeat(900);
        let state = exchange().state(Some(&"p".repeat(1200)), Some(&reply), "fix it");
        let parts: Vec<&str> = state.split("\n\n").collect();
        assert_eq!(
            parts[0],
            format!("Developer's previous message:\n{}", "p".repeat(1000))
        );
        assert_eq!(
            parts[1],
            format!(
                "Agent's last reply:\n{}{}\n[...]\n{}",
                "a".repeat(700),
                "b".repeat(50),
                "b".repeat(750)
            )
        );
        assert_eq!(parts[2], "Developer's new message:\nfix it");
        // No turn before, or an empty reply: "(none)".
        let state = exchange().state(None, Some(""), "hello");
        assert_eq!(
            state,
            "Developer's previous message:\n(none)\n\nAgent's last reply:\n(none)\n\nDeveloper's new message:\nhello"
        );
        // Characters, not bytes.
        let state = exchange().state(Some(&"é".repeat(1001)), None, "ok");
        assert!(state.starts_with(&format!(
            "Developer's previous message:\n{}\n\n",
            "é".repeat(1000)
        )));
    }

    fn manifest() -> Manifest {
        serde_json::from_value(serde_json::json!({
            "format": 1, "run": "run-1", "base_model": "b", "readout_token": "<e>",
            "prefix": "", "question_template": "", "answer_template": "", "max_state_chars": 10,
            "head": {"hidden": 8, "width": 4, "layers": 1, "heads": 2, "feedforward": 8},
            "questions": [
                {"name": "capability", "instructions": "", "values": ["0", "1", "2", "3"],
                 "candidates": ["a", "b", "c", "d"]},
                {"name": "reaction_context", "instructions": "", "values": ["x", "y"],
                 "candidates": ["a", "b"], "reads": "exchange"},
            ],
            "capability": {"question": "capability", "tiers": ["low", "medium", "high", "max"],
                           "thresholds": [0.2, 0.5, 0.8]},
            "exchange": {"previous_label": "", "reply_label": "", "new_label": "", "none": "",
                         "separator": "", "cut": "", "previous_chars": 1, "reply_chars": 1},
        }))
        .unwrap()
    }

    #[test]
    fn sensitivity_joins_the_relevant_pass_only_when_requested() {
        let mut m = manifest();
        let names = ["capability".to_owned(), DATA_SENSITIVITY.to_owned()];
        let mut ask = Ask {
            questions: Some(&names),
            ..Ask::default()
        };
        assert!(m.extra_sensitivity(&ask).is_none());
        m.name = Some("reflex-code".into());
        assert_eq!(
            m.question_names(false, true),
            ["capability", DATA_SENSITIVITY]
        );
        assert_eq!(m.question_names(false, false), ["capability"]);
        let message = m.extra_sensitivity(&ask).unwrap();
        assert_eq!(message.reads, Reads::Message);
        assert_eq!(message.values, ["standard", "restricted"]);
        assert_eq!(message.candidates.len(), 2);

        ask.previous = Some("Check the staff payroll CSV.");
        assert_eq!(m.extra_sensitivity(&ask).unwrap().reads, Reads::Exchange);
        ask.previous = None;
        ask.reply = Some("I checked the totals.");
        assert_eq!(m.extra_sensitivity(&ask).unwrap().reads, Reads::Exchange);
        ask.questions = Some(&names[..1]);
        assert!(m.extra_sensitivity(&ask).is_none());
        assert!(m.extra_sensitivity(&Ask::default()).is_none());
    }

    #[test]
    fn native_sensitivity_is_requested_once_and_opt_out_keeps_the_manifest_intact() {
        for exchange in [false, true] {
            let mut m = manifest();
            let mut native = sensitivity_question(exchange);
            if exchange {
                native.values.reverse();
                native.candidates.reverse();
            }
            m.questions.push(native);
            m.validate().unwrap();
            assert!(m.supports_sensitivity());
            m.name = Some("reflex-code".into());
            for context in [false, true] {
                let names = m.question_names(context, true);
                assert_eq!(names.iter().filter(|n| *n == DATA_SENSITIVITY).count(), 1);
                let ask = Ask {
                    questions: Some(&names),
                    previous: context.then_some("Payroll"),
                    ..Ask::default()
                };
                assert!(m.extra_sensitivity(&ask).is_none());
                let disabled = m.question_names(context, false);
                assert!(!disabled.iter().any(|n| n == DATA_SENSITIVITY));
                assert_eq!(disabled.iter().any(|n| n == "reaction_context"), context);
            }
        }
    }

    #[test]
    fn incompatible_native_sensitivity_is_never_replaced_or_advertised() {
        let mut m = manifest();
        m.name = Some("reflex-code".into());
        let mut native = sensitivity_question(false);
        native.values = vec!["public".into(), "private".into()];
        m.questions.push(native);
        assert!(!m.supports_sensitivity());
        assert_eq!(
            m.question_names(true, true),
            ["capability", "reaction_context"]
        );
    }

    #[test]
    fn a_model_goes_by_its_name_and_version_not_its_training_run() {
        let mut m = manifest();
        assert_eq!(
            (m.display_name(), m.label_name()),
            ("run-1".into(), "run-1".into())
        );
        m.name = Some("reflex-code".into());
        m.version = Some("0.2.1".into());
        assert_eq!(m.display_name(), "reflex-code 0.2.1");
        assert_eq!(m.label_name(), "reflex-code-0.2.1");
        // What a label's `run` may hold, here and at the API.
        assert!(is_run_name(&m.label_name()));
    }

    #[test]
    fn a_folder_without_a_manifest_goes_by_its_own_name() {
        let models = tempfile::tempdir().unwrap();
        assert_eq!(name_of(&models.path().join("run-1")), "run-1");
    }

    #[test]
    fn a_manifest_the_runtime_would_crash_on_is_refused() {
        manifest().validate().unwrap();
        let refused = |change: fn(&mut Manifest), why: &str| {
            let mut m = manifest();
            change(&mut m);
            let err = m.validate().unwrap_err().to_string();
            assert!(err.contains(why), "{why}: {err}");
        };
        refused(|m| m.format = 2, "format 2");
        refused(|m| m.run = "../elsewhere".into(), "run name");
        refused(|m| m.head.heads = 0, "head");
        refused(|m| m.head.heads = 3, "head");
        refused(|m| m.questions.clear(), "asks no question");
        refused(
            |m| m.questions[0].values.pop().map(drop).unwrap_or(()),
            "value",
        );
        refused(|m| m.questions[1].candidates.truncate(1), "two candidates");
        refused(|m| m.questions[1].name = "capability".into(), "twice");
        refused(|m| m.exchange = None, "no exchange layout");
        refused(|m| m.capability.question = "missing".into(), "not asked");
        refused(
            |m| m.capability.thresholds.pop().map(drop).unwrap_or(()),
            "one tier more",
        );
        refused(|m| m.capability.thresholds = vec![0.5, 0.2, 0.8], "rising");
    }

    #[test]
    fn only_complete_bundles_count_as_installed() {
        let models = tempfile::tempdir().unwrap();
        let make = |name: &str, files: &[&str]| {
            let dir = models.path().join(name);
            std::fs::create_dir_all(&dir).unwrap();
            for file in files {
                std::fs::write(dir.join(file), "{}").unwrap();
            }
        };
        make("done", &["reflex.json", "files.json"]);
        make("cut-short", &["reflex.json"]); // files.json is written last
        make(".staging-abc", &["reflex.json", "files.json"]);
        let found: Vec<String> = installed_in(models.path())
            .unwrap()
            .into_iter()
            .map(|(dir, _)| dir.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(found, ["done"]);
    }

    #[test]
    fn the_session_device_setting_reads_its_four_values() {
        assert_eq!(SessionDevice::parse(None).unwrap(), SessionDevice::Auto);
        assert_eq!(
            SessionDevice::parse(Some(" cpu ")).unwrap(),
            SessionDevice::Cpu
        );
        assert_eq!(
            SessionDevice::parse(Some("metal")).unwrap(),
            SessionDevice::Gpu
        );
        assert_eq!(
            SessionDevice::parse(Some("off")).unwrap(),
            SessionDevice::Off
        );
        assert!(SessionDevice::parse(Some("tpu")).is_err());
        assert!(SessionDevice::Off.resolve().unwrap().is_none());
        let (device, dtype) = SessionDevice::Cpu.resolve().unwrap().unwrap();
        assert!(device.is_cpu() && dtype == DType::F32);
    }

    #[test]
    fn the_capability_reads_like_the_python_labels() {
        // All on level 0: low, sure of it.
        let (score, tier, confidence) = capability(&[1.0, 0.0, 0.0, 0.0], &cap());
        assert_eq!((score, tier.as_str(), confidence), (0.0, "low", 1.0));
        // Weighted level 1.5 of 3: score 0.5, still medium (thresholds are inclusive).
        let (score, tier, confidence) = capability(&[0.25, 0.25, 0.25, 0.25], &cap());
        assert_eq!((score, tier.as_str()), (0.5, "medium"));
        assert!((confidence - 0.75).abs() < 1e-12); // P(level >= medium)
                                                    // Mostly max.
        let (_, tier, confidence) = capability(&[0.0, 0.0, 0.1, 0.9], &cap());
        assert_eq!(tier, "max");
        assert!((confidence - 0.9).abs() < 1e-12);
    }
}
