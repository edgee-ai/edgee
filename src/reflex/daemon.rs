//! `edgee reflex daemon`: Reflex's model, loaded once for every Claude Code session on this
//! machine ([`reflex_proxy::daemon`]).
//!
//! `edgee launch claude` starts it when none answers ([`ensure`]), in the background and on its
//! own (its own process group, its output in `daemon.log`), and restarts it when it runs another
//! edgee or another model than the launch would. A lock file keeps it to one per user. It stops
//! once no session has asked it anything for [`IDLE`], or with `edgee reflex stop`.
//!
//! Its socket, lock and log live in `<data dir>/reflex/`, a folder only this user can open.

use std::fs::{File, OpenOptions};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use reflex_proxy::daemon::{self, About, Status, PROTOCOL};
use reflex_proxy::model::Model;

use super::{Bundle, SessionDevice};

/// How long the daemon stays up once no session has asked it anything.
pub const IDLE: Duration = Duration::from_secs(15 * 60);

/// How long a launch waits for a daemon it started to answer.
const START_WAIT: Duration = Duration::from_secs(10);

/// How long a new daemon waits for the one it replaces to let go of the lock.
const LOCK_WAIT: Duration = Duration::from_secs(5);

/// `<data dir>/reflex`, created private.
pub fn dir() -> Result<PathBuf> {
    let dir = crate::config::global_data_dir().join("reflex");
    std::fs::create_dir_all(&dir).with_context(|| format!("Creating {}", dir.display()))?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    Ok(dir)
}

/// Where the daemon answers.
pub fn socket() -> Result<PathBuf> {
    Ok(dir()?.join("daemon.sock"))
}

/// The daemon's output.
pub fn log() -> Result<PathBuf> {
    Ok(dir()?.join("daemon.log"))
}

/// The model's run name, as the daemon reports it: its folder's name.
pub fn run_of(bundle: &Path) -> String {
    bundle
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Runs the daemon: the model sessions use ([`super::default_bundle`]) on the device they use
/// ([`SessionDevice`]), until stopped or idle. Returns at once when another daemon holds the
/// lock.
pub async fn run() -> Result<()> {
    let dir = dir()?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("daemon.lock"))?;
    if !take(&lock).await {
        eprintln!("Reflex daemon: another one is running");
        return Ok(());
    }
    let bundle = super::default_bundle()?;
    let Some((device, dtype)) = SessionDevice::from_env()?.resolve()? else {
        bail!(
            "{}=off: Reflex does not run on this machine",
            SessionDevice::VARIABLE
        );
    };
    let socket = dir.join("daemon.sock");
    // Left by a daemon that did not stop cleanly: the lock says none is running.
    let _ = std::fs::remove_file(&socket);
    let listener = tokio::net::UnixListener::bind(&socket)
        .with_context(|| format!("Listening on {}", socket.display()))?;
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;

    let about = About {
        edgee: env!("CARGO_PKG_VERSION").to_string(),
        run: run_of(&bundle),
        device: if device.is_cpu() { "CPU" } else { "GPU" }.to_string(),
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
    model.load(
        move || Bundle::load(&bundle, &device, dtype),
        move |outcome| match outcome {
            Ok(run) => eprintln!("Reflex daemon: {run} ready in {:.1?}", started.elapsed()),
            Err(e) => eprintln!("Reflex daemon: the model did not load: {e:#}"),
        },
    );
    daemon::serve(model, about, listener, IDLE).await;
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

/// The daemon sessions label with, serving `bundle`: the one running when it is current,
/// else a new one, started in the background. Its model may still be loading.
pub async fn ensure(bundle: &Path) -> Result<Status> {
    let socket = socket()?;
    let run = run_of(bundle);
    if let Ok(status) = daemon::status(&socket).await {
        let current = status.protocol == PROTOCOL
            && status.edgee == env!("CARGO_PKG_VERSION")
            && status.run == run
            && !status.is_failed();
        if current {
            return Ok(status);
        }
        // Another edgee, another model, or a model that failed: start over.
        let _ = daemon::shutdown(&socket).await;
        let until = Instant::now() + LOCK_WAIT;
        while daemon::status(&socket).await.is_ok() && Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    start()?;
    let until = Instant::now() + START_WAIT;
    loop {
        match daemon::status(&socket).await {
            Ok(status) => return Ok(status),
            Err(_) if Instant::now() < until => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(_) => bail!(
                "Reflex's daemon did not start: see {}",
                log().map(|l| l.display().to_string()).unwrap_or_default()
            ),
        }
    }
}

/// Keeps the daemon up while a session runs: tells it the session is there every
/// [`daemon::HEARTBEAT`], and starts a new one when none answers (it crashed, or was stopped).
pub async fn keep_alive(bundle: PathBuf) {
    let Ok(socket) = socket() else { return };
    loop {
        tokio::time::sleep(daemon::HEARTBEAT).await;
        if daemon::status(&socket).await.is_err() {
            let _ = ensure(&bundle).await;
        }
    }
}

/// Stops the daemon: true when one was running.
pub async fn stop() -> Result<bool> {
    let socket = socket()?;
    if daemon::status(&socket).await.is_err() {
        return Ok(false);
    }
    daemon::shutdown(&socket).await?;
    Ok(true)
}

/// Starts `edgee reflex daemon` in the background, on its own: it outlives the launch.
fn start() -> Result<()> {
    let log = File::create(log()?)?;
    Command::new(std::env::current_exe()?)
        .args(["reflex", "daemon"])
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        // Not in the terminal's process group: Ctrl-C in the session does not reach it.
        .process_group(0)
        .spawn()
        .context("Starting Reflex's daemon")?;
    Ok(())
}
