//! A GPU runtime: `edgee-reflex-runtime` built for a GPU this edgee's own build leaves out (an
//! NVIDIA one), installed by `edgee reflex pull` in `<data dir>/reflex/runtimes/<backend>/`
//! with a `runtime.json` saying which edgee it was built for.
//!
//! Sessions start it in place of edgee's own daemon ([`super::daemon`]) when one is installed
//! for this edgee's version and `EDGEE_REFLEX_DEVICE` allows a GPU. When it cannot start, or its
//! model does not load on the GPU, the CLI notes why in the runtime's folder (`failed`) and runs
//! its own daemon instead. A failure that may pass (the GPU full or held by another program)
//! leaves the runtime aside for the rest of the session: the next session tries it again. Any
//! other keeps it aside until it is installed again or `edgee reflex check` sees it work.
//!
//! The runtime needs NVIDIA's driver, which only the developer can install, and the CUDA 12
//! libraries it calls (cuBLAS, cuRAND, the CUDA runtime), which a driver alone doesn't bring. A
//! machine without them gets Edgee's package of just those libraries (`cuda12-libs`), in the
//! same folder: the runtime is started with it on its library path. Nothing outside Edgee's
//! folder changes.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};
use reflex_runtime::{CheckReport, Probe};
use serde::{Deserialize, Serialize};
use sha2::Digest;

use super::SessionDevice;

/// A runtime binary to use in place of an installed one, for developing and testing runtimes.
pub const VARIABLE: &str = "EDGEE_REFLEX_RUNTIME";

/// The runtime's binary, in its folder.
pub const BINARY: &str = "edgee-reflex-runtime";

/// Where Edgee publishes runtimes: assets of its GitHub releases, `<base>/v<version>/<asset>`.
pub const RELEASES: &str = "https://github.com/edgee-ai/edgee/releases/download";

/// Another place to download runtimes from, laid out the same way: for trying one before it's
/// published.
pub const RELEASES_VARIABLE: &str = "EDGEE_REFLEX_RUNTIME_RELEASES";

/// A runtime Edgee publishes that this machine can use.
#[derive(Debug, Clone, PartialEq)]
pub struct Wanted {
    pub backend: &'static str,
    pub target: &'static str,
    /// The GPU, as the driver names it (with its version), when it says.
    pub gpu: String,
}

/// The runtime for this machine, if Edgee publishes one: CUDA on Linux x86_64 with NVIDIA's
/// driver loaded. A Mac's GPU needs none: edgee runs Metal itself.
pub fn wanted() -> Option<Wanted> {
    if !(cfg!(target_os = "linux") && cfg!(target_arch = "x86_64")) {
        return None;
    }
    let native = Path::new("/proc/driver/nvidia/version").exists();
    // WSL2 has no /proc/driver/nvidia: Windows' driver shows through /usr/lib/wsl/lib.
    let wsl = Path::new("/usr/lib/wsl/lib/libcuda.so.1").exists();
    if !native && !wsl {
        return None;
    }
    let gpu = Command::new("nvidia-smi")
        .args(["--query-gpu=name,driver_version", "--format=csv,noheader"])
        .output()
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| {
            let text = String::from_utf8_lossy(&out.stdout).into_owned();
            text.lines().next().map(|line| match line.split_once(", ") {
                Some((name, driver)) => format!("{name}, driver {driver}"),
                None => line.to_string(),
            })
        })
        .unwrap_or_else(|| "an NVIDIA GPU".to_string());
    Some(Wanted {
        backend: "cuda",
        target: "x86_64-unknown-linux-gnu",
        gpu,
    })
}

/// NVIDIA's CUDA 12 libraries the runtime loads, as Edgee packages them: the folder they go in,
/// under [`dir`], and the name of their release asset.
pub const LIBS: &str = "cuda12-libs";

/// The release asset of the CUDA libraries for `target`.
pub fn libs_asset(target: &str) -> String {
    format!("edgee-reflex-{LIBS}.{target}.tar.gz")
}

/// The CUDA libraries Edgee installed, if it did.
pub fn installed_libs() -> Option<PathBuf> {
    let folder = dir().ok()?.join(LIBS);
    folder.join("libs.json").is_file().then_some(folder)
}

/// `libs.json`: which package is installed, to download it only when the release's differs.
#[derive(Debug, Serialize, Deserialize)]
struct LibsRecord {
    sha256: String,
}

/// The size of the CUDA libraries' download, when the release says.
pub async fn libs_size(target: &str) -> Option<u64> {
    let response = reqwest::Client::new()
        .head(url(&libs_asset(target)))
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?;
    // A HEAD response has no body, so `content_length()` says 0: the header has the size.
    response
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .parse()
        .ok()
        .filter(|&bytes: &u64| bytes > 0)
}

/// Downloads the CUDA libraries for `target` from this edgee's release into `dir`, checks them
/// against the release's SHA-256, and unpacks them in place of any installed before. When the
/// release's package is the one installed already, nothing is downloaded. `progress` hears the
/// download's size, then each chunk.
pub async fn install_libs(
    dir: &Path,
    target: &str,
    mut progress: impl FnMut(Option<u64>, u64),
) -> Result<PathBuf> {
    let asset = libs_asset(target);
    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(30))
        .build()?;
    let expected = client
        .get(url(&format!("{asset}.sha256")))
        .send()
        .await?
        .error_for_status()
        .context("Edgee publishes no CUDA libraries for this edgee")?
        .text()
        .await?;
    let expected = expected
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_lowercase();
    let folder = dir.join(LIBS);
    let installed = std::fs::read_to_string(folder.join("libs.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<LibsRecord>(&text).ok());
    if installed.is_some_and(|record| record.sha256 == expected) {
        return Ok(folder);
    }
    std::fs::create_dir_all(dir)?;
    let staging = tempfile::Builder::new()
        .prefix(&format!(".staging-{LIBS}-"))
        .tempdir_in(dir)?;
    let archive = staging.path().join("libs.tar.gz");
    let mut response = client.get(url(&asset)).send().await?.error_for_status()?;
    progress(response.content_length(), 0);
    let mut file = std::fs::File::create(&archive)?;
    let mut hasher = sha2::Sha256::new();
    while let Some(chunk) = response.chunk().await? {
        use std::io::Write;
        hasher.update(&chunk);
        file.write_all(&chunk)?;
        progress(None, chunk.len() as u64);
    }
    drop(file);
    if format!("{:x}", hasher.finalize()) != expected {
        bail!("The {asset} download doesn't match the release's SHA-256: not installed");
    }
    unpack_libs(&archive, staging.path())?;
    std::fs::remove_file(&archive)?;
    std::fs::write(
        staging.path().join("libs.json"),
        serde_json::to_string_pretty(&LibsRecord { sha256: expected })?,
    )?;
    if folder.exists() {
        std::fs::remove_dir_all(&folder)?;
    }
    std::fs::rename(staging.keep(), &folder)?;
    Ok(folder)
}

/// Unpacks the libraries' archive into `into`: regular files with a plain name only, so an
/// archive can't write anywhere else.
fn unpack_libs(archive: &Path, into: &Path) -> Result<()> {
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(std::fs::File::open(archive)?));
    for entry in tar.entries()? {
        let mut entry = entry?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry.path()?.into_owned();
        let plain = path.strip_prefix(".").unwrap_or(&path).to_path_buf();
        let name = match plain.file_name() {
            Some(name) if Path::new(name) == plain => name.to_owned(),
            _ => bail!(
                "The CUDA libraries' archive holds an unexpected path: {}",
                path.display()
            ),
        };
        entry.unpack(into.join(name))?;
    }
    Ok(())
}

/// The release asset of the runtime for `backend` on `target`.
pub fn asset(backend: &str, target: &str) -> String {
    format!("{BINARY}-{backend}.{target}")
}

/// Where this edgee's release keeps `asset`.
pub fn url(asset: &str) -> String {
    let base = std::env::var(RELEASES_VARIABLE).unwrap_or_else(|_| RELEASES.to_string());
    format!(
        "{}/v{}/{asset}",
        base.trim_end_matches('/'),
        env!("CARGO_PKG_VERSION")
    )
}

/// Downloads the runtime for `wanted` from this edgee's release into `dir`, checks it against
/// the release's SHA-256, and puts it in place with its `runtime.json`. `progress` hears the
/// download's size, then each chunk. Replaces a runtime installed before, failed or not.
pub async fn install(
    dir: &Path,
    wanted: &Wanted,
    mut progress: impl FnMut(Option<u64>, u64),
) -> Result<Runtime> {
    let asset = asset(wanted.backend, wanted.target);
    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(30))
        .build()?;
    let expected = client
        .get(url(&format!("{asset}.sha256")))
        .send()
        .await?
        .error_for_status()
        .with_context(|| {
            format!(
                "Edgee publishes no {} runtime for this edgee",
                wanted.backend
            )
        })?
        .text()
        .await?;
    let expected = expected
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_lowercase();
    std::fs::create_dir_all(dir)?;
    let staging = tempfile::Builder::new()
        .prefix(&format!(".staging-{}-", wanted.backend))
        .tempdir_in(dir)?;
    let binary = staging.path().join(BINARY);
    let mut response = client.get(url(&asset)).send().await?.error_for_status()?;
    progress(response.content_length(), 0);
    let mut file = std::fs::File::create(&binary)?;
    let mut hasher = sha2::Sha256::new();
    while let Some(chunk) = response.chunk().await? {
        use std::io::Write;
        hasher.update(&chunk);
        file.write_all(&chunk)?;
        progress(None, chunk.len() as u64);
    }
    drop(file);
    let actual = format!("{:x}", hasher.finalize());
    if actual != expected {
        bail!("The {asset} download doesn't match the release's SHA-256: not installed");
    }
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755))?;
    }
    let record = Installed {
        backend: wanted.backend.to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        target: wanted.target.to_string(),
    };
    std::fs::write(
        staging.path().join("runtime.json"),
        serde_json::to_string_pretty(&record)?,
    )?;
    let folder = dir.join(wanted.backend);
    if folder.exists() {
        std::fs::remove_dir_all(&folder)?;
    }
    std::fs::rename(staging.keep(), &folder)?;
    Ok(Runtime {
        backend: record.backend,
        binary: folder.join(BINARY),
        folder: Some(folder),
    })
}

/// The runtime installed for this edgee's version for `backend`, failed or not.
pub fn installed_for(backend: &str) -> Option<Runtime> {
    installed()
        .into_iter()
        .map(|(runtime, _)| runtime)
        .find(|runtime| runtime.backend == backend)
}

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

/// The GPU runtime, if any: [`VARIABLE`] when set, else the one installed for this edgee, failed
/// or not ([`Runtime::usable`] says whether a session may start it).
pub fn find() -> Option<Runtime> {
    if let Some(binary) = std::env::var_os(VARIABLE) {
        return Some(Runtime {
            backend: "custom".into(),
            binary: binary.into(),
            folder: None,
        });
    }
    installed().into_iter().map(|(runtime, _)| runtime).next()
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

    /// Whether a session may start it: it hasn't failed, or it failed for a reason that may
    /// pass and this is a new session.
    pub fn usable(&self, new_session: bool) -> bool {
        self.failure()
            .is_none_or(|why| new_session && passing(&why))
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

    /// A command running it, with the CUDA libraries Edgee installed, if any, on its library path.
    fn command(&self) -> Command {
        let mut command = Command::new(&self.binary);
        if let Some(libs) = installed_libs() {
            let mut paths = vec![libs];
            if let Some(existing) = std::env::var_os("LD_LIBRARY_PATH") {
                paths.extend(std::env::split_paths(&existing));
            }
            if let Ok(joined) = std::env::join_paths(paths) {
                command.env("LD_LIBRARY_PATH", joined);
            }
        }
        command
    }

    /// Its daemon command for `bundle`, with the socket folder and this edgee's setting.
    pub fn daemon(&self, dir: &Path, bundle: &Path, setting: SessionDevice) -> Command {
        let mut command = self.command();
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
        let output = self
            .command()
            .args(args)
            .output()
            .with_context(|| format!("Running {}", self.binary.display()))?;
        if !output.status.success() {
            let said = String::from_utf8_lossy(&output.stderr);
            if let Some(library) = missing_library(&said) {
                return Err(MissingLibrary(library.to_string()).into());
            }
            bail!("{}", explain(&said));
        }
        serde_json::from_slice(&output.stdout)
            .with_context(|| format!("Reading what {} printed", self.binary.display()))
    }
}

/// A CUDA library the runtime needs isn't installed: `edgee reflex pull` can bring it.
#[derive(Debug)]
pub struct MissingLibrary(pub String);

impl std::fmt::Display for MissingLibrary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "CUDA's {} isn't installed: `edgee reflex pull` downloads the CUDA libraries Reflex needs, or set {}=cpu",
            self.0,
            SessionDevice::VARIABLE
        )
    }
}

impl std::error::Error for MissingLibrary {}

/// Why a runtime failed when its GPU had no memory left: other programs filled it.
const OUT_OF_MEMORY: &str = "the GPU is out of memory: other programs are using it";

/// Why a runtime failed when another program held its GPU (in exclusive mode).
const BUSY: &str = "the GPU is busy: another program holds it";

/// Why a runtime failed when it didn't answer in time: a loaded machine.
pub fn too_slow(waited: std::time::Duration) -> String {
    format!("it didn't answer in {} s", waited.as_secs())
}

/// Whether a runtime's failure may pass: its GPU full or held by another program, or a start
/// slower than a launch waits.
pub fn passing(why: &str) -> bool {
    why.starts_with(OUT_OF_MEMORY)
        || why.starts_with(BUSY)
        || why.starts_with("it didn't answer in")
}

/// What a runtime's failure means, for the developer: a CUDA library that isn't installed, a GPU
/// other programs fill or hold, or the last thing it said.
pub fn explain(output: &str) -> String {
    if let Some(library) = missing_library(output) {
        return MissingLibrary(library.to_string()).to_string();
    }
    let said = output.to_lowercase();
    if ["out of memory", "out_of_memory", "alloc_failed"]
        .iter()
        .any(|cause| said.contains(cause))
    {
        return OUT_OF_MEMORY.to_string();
    }
    if ["busy or unavailable", "devices_unavailable"]
        .iter()
        .any(|cause| said.contains(cause))
    {
        return BUSY.to_string();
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
        assert!(why.contains("`edgee reflex pull`"), "{why}");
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
    fn a_full_or_busy_gpu_is_tried_again_by_the_next_session_only() {
        let oom = "Reflex daemon: starting\nError: No NVIDIA GPU this runtime can use\n\nCaused by:\n    DriverError(CUDA_ERROR_OUT_OF_MEMORY, \"out of memory\")\n";
        assert_eq!(explain(oom), OUT_OF_MEMORY);
        let busy = "DriverError(CUDA_ERROR_DEVICES_UNAVAILABLE, \"CUDA-capable device(s) is/are busy or unavailable\")";
        assert_eq!(explain(busy), BUSY);
        assert!(passing(&explain(oom)) && passing(&explain(busy)));
        assert!(passing(&too_slow(std::time::Duration::from_secs(10))));
        let missing =
            "error while loading shared libraries: libcublas.so.12: cannot open shared object file";
        assert!(!passing(&explain(missing)));
        assert!(!passing("Error: No NVIDIA GPU this runtime can use"));

        let dir = tempfile::tempdir().unwrap();
        let runtime = Runtime {
            backend: "cuda".into(),
            binary: dir.path().join(BINARY),
            folder: Some(dir.path().to_path_buf()),
        };
        assert!(runtime.usable(false));
        runtime.mark_failed(&explain(oom));
        assert!(runtime.usable(true) && !runtime.usable(false));
        runtime.mark_failed(&explain(missing));
        assert!(!runtime.usable(true) && !runtime.usable(false));
        runtime.clear_failure();
        assert!(runtime.usable(false));
    }

    #[test]
    fn runtimes_are_release_assets_named_like_the_cli() {
        assert_eq!(
            asset("cuda", "x86_64-unknown-linux-gnu"),
            "edgee-reflex-runtime-cuda.x86_64-unknown-linux-gnu"
        );
        let at = url("edgee-reflex-runtime-cuda.x86_64-unknown-linux-gnu");
        assert!(
            at.ends_with(&format!(
                "/v{}/edgee-reflex-runtime-cuda.x86_64-unknown-linux-gnu",
                env!("CARGO_PKG_VERSION")
            )),
            "{at}"
        );
    }

    #[test]
    fn the_libraries_archive_only_unpacks_plain_files() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("libs.tar.gz");
        let build = |entries: &[(&str, &[u8])]| {
            let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
                std::fs::File::create(&archive).unwrap(),
                flate2::Compression::fast(),
            ));
            for (name, data) in entries {
                let mut header = tar::Header::new_gnu();
                header.set_size(data.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                tar.append_data(&mut header, name, *data).unwrap();
            }
            tar.into_inner().unwrap().finish().unwrap();
        };
        build(&[("libcublas.so.12", b"lib"), ("./NOTICE", b"nvidia")]);
        let into = dir.path().join("ok");
        std::fs::create_dir_all(&into).unwrap();
        unpack_libs(&archive, &into).unwrap();
        assert!(into.join("libcublas.so.12").is_file() && into.join("NOTICE").is_file());
        build(&[("lib/escape.so", b"x")]);
        let into = dir.path().join("refused");
        std::fs::create_dir_all(&into).unwrap();
        assert!(unpack_libs(&archive, &into).is_err());
        assert!(!into.join("escape.so").exists());
    }

    #[test]
    fn a_gpu_runtime_is_for_the_automatic_and_gpu_settings() {
        assert!(allowed(SessionDevice::Auto) && allowed(SessionDevice::Gpu));
        assert!(!allowed(SessionDevice::Cpu) && !allowed(SessionDevice::Off));
    }
}
