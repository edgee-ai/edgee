//! Reflex, Edgee's turn classifier, run on this machine.
//!
//! A bundle (written by `reflex-export` in Edgee's Reflex project) holds a Qwen3 backbone with
//! its fine-tuning merged in, the tokenizer, a small decision head, and `reflex.json`: the
//! questions to ask and how to ask them. The CLI keeps no prompt of its own; everything
//! model-specific comes from the bundle. One forward pass answers every question about a
//! message: its difficulty (capability tier) and its kind of work.
//!
//! Bundles live under `<data dir>/models/reflex/<run>/` and are never downloaded unless asked:
//! `edgee reflex pull` installs the release Edgee publishes for this machine.

#[cfg(unix)]
pub mod daemon;
#[cfg(unix)]
pub mod runtime;

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
pub use reflex_model::{
    best_device, device_name, gpu, is_run_name, reference, session_dtype, Answer, Ask, Bundle,
    DType, Device, Encoded, Label, Manifest, Question, Reads, FORMAT,
};
#[cfg(unix)]
use reflex_proxy::session::Session;

/// Where bundles are installed: `<data dir>/models/reflex`.
pub fn models_dir() -> PathBuf {
    crate::config::global_data_dir()
        .join("models")
        .join("reflex")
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

/// Reflex for one Claude Code session (`edgee launch claude`): its local proxy
/// ([`crate::local_proxy`]) labelling each turn with Reflex's daemon serving `bundle`, started
/// if needed and shared by every session ([`daemon`]); a turn that starts before the model is
/// ready gets no label.
#[cfg(unix)]
pub async fn start(
    bundle: PathBuf,
    gateway: &str,
    used: crate::local_proxy::Use,
) -> Result<crate::local_proxy::LocalProxy> {
    let lease = uuid::Uuid::new_v4().to_string();
    let joined = daemon::ensure(&bundle, &lease, 0, true).await?;
    let status = joined.status;
    let remote = reflex_proxy::daemon::Remote::new(&daemon::socket()?, &status)?;
    let proxy =
        crate::local_proxy::LocalProxy::serve(used.session(Session::ready(remote)), gateway)?;
    let info = crate::local_proxy::ReflexInfo {
        run: status.run.clone(),
        device: Some(status.device.clone()),
        loading: !status.is_ready(),
        shared: joined.shared,
        fallback: joined.fallback,
    };
    let keep_alive = tokio::spawn(daemon::keep_alive(bundle, lease));
    Ok(proxy.with_reflex(info, Some(keep_alive)))
}

/// The same, with [`reflex_proxy::session::Simulated`] in place of a model: for trying a session
/// end to end without one (`EDGEE_REFLEX_SIMULATE=1`, debug builds only).
#[cfg(all(unix, debug_assertions))]
pub fn simulated(
    gateway: &str,
    used: crate::local_proxy::Use,
) -> Result<crate::local_proxy::LocalProxy> {
    let session = used.session(Session::ready(reflex_proxy::session::Simulated));
    let info = crate::local_proxy::ReflexInfo {
        run: "simulated".into(),
        ..Default::default()
    };
    Ok(crate::local_proxy::LocalProxy::serve(session, gateway)?.with_reflex(info, None))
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
