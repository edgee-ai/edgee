//! A GPU runtime: `edgee-reflex-runtime` built for a GPU this edgee's own build leaves out (an
//! NVIDIA one), installed by `edgee reflex pull` in `<data dir>/reflex/runtimes/<backend>/`
//! with a `runtime.json` saying which edgee it was built for.
//!
//! Sessions start it in place of edgee's own daemon ([`super::daemon`]) when one is installed
//! for this edgee's version and `EDGEE_REFLEX_DEVICE` allows a GPU. When it cannot start, or its
//! model does not load on the GPU, the CLI notes why in the runtime's folder (`failed`) and runs
//! its own daemon instead, until the runtime is installed again or `edgee reflex check` sees it
//! work.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};
use reflex_runtime::{CheckReport, Probe};
use serde::{Deserialize, Serialize};

use super::SessionDevice;

/// A runtime binary to use in place of an installed one, for developing and testing runtimes.
pub const VARIABLE: &str = "EDGEE_REFLEX_RUNTIME";

/// The runtime's binary, in its folder.
pub const BINARY: &str = "edgee-reflex-runtime";

/// `runtime.json`: what was installed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Installed {
    /// The GPU backend it was built with: `cuda`.
    pub backend: String,
    /// The edgee version it was built with, and the only one that uses it.
    pub version: String,
    /// The Rust target it was built for.
    pub target: String,
}

/// A runtime sessions can start.
#[derive(Debug, Clone)]
pub struct Runtime {
    pub backend: String,
    pub binary: PathBuf,
    /// Its folder, for the `failed` note; None for one set by [`VARIABLE`].
    folder: Option<PathBuf>,
}

/// `<data dir>/reflex/runtimes`.
pub fn dir() -> Result<PathBuf> {
    Ok(super::daemon::dir()?.join("runtimes"))
}

/// The runtime sessions start, if any: [`VARIABLE`] when set, else one installed for this edgee
/// that has not failed.
pub fn find() -> Option<Runtime> {
    if let Some(binary) = std::env::var_os(VARIABLE) {
        return Some(Runtime {
            backend: "custom".into(),
            binary: binary.into(),
            folder: None,
        });
    }
    installed()
        .into_iter()
        .map(|(runtime, _)| runtime)
        .find(|runtime| runtime.failure().is_none())
}

/// Whether sessions set up as `setting` may use a GPU runtime.
pub fn allowed(setting: SessionDevice) -> bool {
    matches!(setting, SessionDevice::Auto | SessionDevice::Gpu)
}

/// The runtimes installed for this edgee.
pub fn installed() -> Vec<(Runtime, Installed)> {
    dir()
        .map(|dir| installed_in(&dir, env!("CARGO_PKG_VERSION")))
        .unwrap_or_default()
}

/// The runtimes in `dir` built for edgee `version`, with their record. A folder without a
/// readable `runtime.json` or its binary is a download that did not finish: it doesn't count.
pub fn installed_in(dir: &Path, version: &str) -> Vec<(Runtime, Installed)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let folder = entry.path();
        let record = std::fs::read_to_string(folder.join("runtime.json"))
            .ok()
            .and_then(|text| serde_json::from_str::<Installed>(&text).ok());
        let binary = folder.join(BINARY);
        if let Some(record) = record.filter(|r| r.version == version && binary.is_file()) {
            found.push((
                Runtime {
                    backend: record.backend.clone(),
                    binary,
                    folder: Some(folder),
                },
                record,
            ));
        }
    }
    found.sort_by(|a, b| a.1.backend.cmp(&b.1.backend));
    found
}

impl Runtime {
    /// Why it last failed, if it did and hasn't worked since.
    pub fn failure(&self) -> Option<String> {
        let folder = self.folder.as_ref()?;
        std::fs::read_to_string(folder.join("failed"))
            .ok()
            .map(|why| why.trim().to_string())
    }

    /// Notes that it failed, so sessions use edgee's own daemon until it works again.
    pub fn mark_failed(&self, why: &str) {
        if let Some(folder) = &self.folder {
            let _ = std::fs::write(folder.join("failed"), why);
        }
    }

    /// Forgets a failure: it worked.
    pub fn clear_failure(&self) {
        if let Some(folder) = &self.folder {
            let _ = std::fs::remove_file(folder.join("failed"));
        }
    }

    /// Its daemon command for `bundle`, with the socket folder and this edgee's setting.
    pub fn daemon(&self, dir: &Path, bundle: &Path, setting: SessionDevice) -> Command {
        let mut command = Command::new(&self.binary);
        command
            .arg("daemon")
            .arg("--dir")
            .arg(dir)
            .arg("--bundle")
            .arg(bundle)
            .arg("--setting")
            .arg(setting.name())
            .arg("--edgee")
            .arg(env!("CARGO_PKG_VERSION"));
        command
    }

    /// Whether it has a GPU it can use.
    pub fn probe(&self) -> Result<Probe> {
        self.ask(&["probe"])
    }

    /// The bundle's reference messages on its GPU.
    pub fn check(&self, bundle: &Path) -> Result<CheckReport> {
        let bundle = bundle.to_string_lossy();
        self.ask(&["check", "--bundle", &bundle])
    }

    fn ask<T: serde::de::DeserializeOwned>(&self, args: &[&str]) -> Result<T> {
        let output = Command::new(&self.binary)
            .args(args)
            .output()
            .with_context(|| format!("Running {}", self.binary.display()))?;
        if !output.status.success() {
            bail!("{}", explain(&String::from_utf8_lossy(&output.stderr)));
        }
        serde_json::from_slice(&output.stdout)
            .with_context(|| format!("Reading what {} printed", self.binary.display()))
    }
}

/// What a runtime's failure to start means, for the developer: a CUDA library that isn't
/// installed, or the last thing it said.
pub fn explain(output: &str) -> String {
    if let Some(library) = missing_library(output) {
        return format!(
            "CUDA's {library} isn't installed: install the CUDA 12 toolkit (https://developer.nvidia.com/cuda-downloads), or set {}=cpu",
            SessionDevice::VARIABLE
        );
    }
    output
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())
        .unwrap_or("it stopped without saying why")
        .to_string()
}

/// The shared library the dynamic loader could not find, from its message (`error while loading
/// shared libraries: libcublas.so.12: cannot open shared object file`).
fn missing_library(output: &str) -> Option<&str> {
    let (_, rest) = output.split_once("error while loading shared libraries: ")?;
    rest.split(':')
        .next()
        .map(str::trim)
        .filter(|l| !l.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_cuda_library_is_named_with_what_to_do() {
        let loader = "/home/me/.local/share/edgee/reflex/runtimes/cuda/edgee-reflex-runtime: error while loading shared libraries: libcublas.so.12: cannot open shared object file: No such file or directory\n";
        let why = explain(loader);
        assert!(
            why.starts_with("CUDA's libcublas.so.12 isn't installed"),
            "{why}"
        );
        assert!(why.contains("EDGEE_REFLEX_DEVICE=cpu"), "{why}");
        assert_eq!(
            explain("Reflex daemon: starting\nError: No NVIDIA GPU this runtime can use\n\n"),
            "Error: No NVIDIA GPU this runtime can use"
        );
        assert_eq!(explain(""), "it stopped without saying why");
    }

    #[test]
    fn only_runtimes_built_for_this_edgee_and_complete_count() {
        let dir = tempfile::tempdir().unwrap();
        let make = |name: &str, version: &str, binary: bool| {
            let folder = dir.path().join(name);
            std::fs::create_dir_all(&folder).unwrap();
            let record = Installed {
                backend: name.into(),
                version: version.into(),
                target: "x86_64-unknown-linux-gnu".into(),
            };
            std::fs::write(
                folder.join("runtime.json"),
                serde_json::to_string(&record).unwrap(),
            )
            .unwrap();
            if binary {
                std::fs::write(folder.join(BINARY), "").unwrap();
            }
        };
        make("cuda", "0.22.0", true);
        make("old", "0.21.0", true);
        make("half", "0.22.0", false);
        let found = installed_in(dir.path(), "0.22.0");
        assert_eq!(found.len(), 1);
        let (runtime, record) = &found[0];
        assert_eq!(record.backend, "cuda");
        assert!(runtime.failure().is_none());
        runtime.mark_failed("no GPU");
        assert_eq!(runtime.failure().as_deref(), Some("no GPU"));
        runtime.clear_failure();
        assert!(runtime.failure().is_none());
    }

    #[test]
    fn a_gpu_runtime_is_for_the_automatic_and_gpu_settings() {
        assert!(allowed(SessionDevice::Auto) && allowed(SessionDevice::Gpu));
        assert!(!allowed(SessionDevice::Cpu) && !allowed(SessionDevice::Off));
    }
}
