//! Serving the model to every Claude Code session on this machine: one process, its model
//! loaded once, on a socket in a folder only this user can open ([`reflex_proxy::daemon`]).
//!
//! A lock file in the same folder keeps it to one per user. The caller says which model, on
//! which device, and what to report: the CLI from its own settings, `edgee-reflex-runtime` from
//! the arguments the CLI started it with.

use std::fs::{File, OpenOptions};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use reflex_model::{Bundle, DType, Device};
use reflex_proxy::daemon::{self, About};
use reflex_proxy::model::Model;

/// How long a new daemon waits for the one it replaces to let go of the lock.
const LOCK_WAIT: Duration = Duration::from_secs(5);

/// What a daemon serves, and how it reports itself.
pub struct Options {
    /// The folder of its socket (`daemon.sock`) and lock (`daemon.lock`).
    pub dir: PathBuf,
    /// The bundle to serve.
    pub bundle: PathBuf,
    pub device: Device,
    pub dtype: DType,
    /// `EDGEE_REFLEX_DEVICE` as the CLI that wanted it read it (`auto`, `gpu`, `cpu`).
    pub setting: String,
    /// The edgee version it serves for: a CLI of another version replaces it.
    pub edgee: String,
    /// How long it stays up once no session holds a lease and none has asked it anything.
    pub idle: Duration,
}

/// The model's run name, as the daemon reports it: its folder's name.
pub fn run_of(bundle: &std::path::Path) -> String {
    bundle
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Serves `options.bundle` until stopped or idle. Returns at once when another daemon holds the
/// lock.
pub async fn run(options: Options) -> Result<()> {
    let dir = options.dir;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("daemon.lock"))?;
    if !take(&lock).await {
        eprintln!("Reflex daemon: another one is running");
        return Ok(());
    }
    let socket = dir.join("daemon.sock");
    // Left by a daemon that did not stop cleanly: the lock says none is running.
    let _ = std::fs::remove_file(&socket);
    let listener = tokio::net::UnixListener::bind(&socket)
        .with_context(|| format!("Listening on {}", socket.display()))?;
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;

    let about = About {
        edgee: options.edgee,
        run: run_of(&options.bundle),
        device: reflex_model::device_name(&options.device).to_string(),
        setting: options.setting,
    };
    eprintln!(
        "Reflex daemon {}: serving {} on the {} (pid {})",
        about.edgee,
        about.run,
        about.device,
        std::process::id()
    );
    let model = Model::default();
    let started = Instant::now();
    let (bundle, device, dtype) = (options.bundle, options.device, options.dtype);
    model.load(
        move || Bundle::load(&bundle, &device, dtype),
        move |outcome| match outcome {
            Ok(run) => eprintln!("Reflex daemon: {run} ready in {:.1?}", started.elapsed()),
            Err(e) => eprintln!("Reflex daemon: the model did not load: {e:#}"),
        },
    );
    daemon::serve(model, about, listener, options.idle).await;
    let _ = std::fs::remove_file(&socket);
    eprintln!("Reflex daemon: stopped");
    drop(lock);
    // A label still running on a blocking thread would keep the runtime from shutting down.
    std::process::exit(0);
}

/// Takes the lock, waiting a little for a daemon that is stopping.
async fn take(lock: &File) -> bool {
    let until = Instant::now() + LOCK_WAIT;
    loop {
        if lock.try_lock().is_ok() {
            return true;
        }
        if Instant::now() >= until {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
