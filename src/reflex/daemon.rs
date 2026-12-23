//! `edgee reflex daemon`: Reflex's model, loaded once for every Claude Code session on this
//! machine ([`reflex_proxy::daemon`]).
//!
//! `edgee launch claude` starts it when none answers ([`ensure`]), in the background and on its
//! own (its own process group, its output in `daemon.log`). A lock file keeps it to one per user.
//!
//! Each session holds a lease on it ([`keep_alive`]). A launch that wants another edgee, model
//! or `EDGEE_REFLEX_DEVICE` than the daemon runs replaces it only when no other session holds a
//! lease: otherwise it shares the running one, says so, and its own heartbeat switches the daemon
//! to what it wants once it is the last session. It stops once no session holds a lease for
//! [`IDLE`], or with `edgee reflex stop`.
//!
//! Its socket, lock and log live in `<data dir>/reflex/`, a folder only this user can open.

use std::fs::File;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use reflex_proxy::daemon::{self, Status, PROTOCOL};

use super::runtime::{self, Runtime};
use super::SessionDevice;

/// A session's place on the daemon: its status, and why the session shares a daemon set up
/// otherwise than it asked, if it does.
pub struct Joined {
    pub status: Status,
    pub shared: Option<String>,
    /// Why the GPU runtime isn't serving it, when one is installed but failed.
    pub fallback: Option<String>,
}

/// How long the daemon stays up once no session has asked it anything.
pub const IDLE: Duration = Duration::from_secs(15 * 60);

/// How long a launch waits for a daemon it started to answer.
const START_WAIT: Duration = Duration::from_secs(10);

/// When a session first checks the daemon: soon, so a model that fails to load on the GPU
/// leaves it for the CPU within seconds. Then every [`daemon::HEARTBEAT`].
const FIRST_CHECK: Duration = Duration::from_secs(10);

/// How long a launch waits for the daemon it replaces to let go of its socket.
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

pub use reflex_runtime::daemon::run_of;

/// Runs the daemon: the model sessions use ([`super::default_bundle`]: the launch's, which
/// [`ensure`] names in `EDGEE_REFLEX_MODEL`) on the device they use ([`SessionDevice`]), until
/// stopped or idle. Returns at once when another daemon holds the lock.
pub async fn run() -> Result<()> {
    let bundle = super::default_bundle()?;
    let setting = SessionDevice::from_env()?;
    let Some((device, dtype)) = setting.resolve()? else {
        bail!(
            "{}=off: Reflex does not run on this machine",
            SessionDevice::VARIABLE
        );
    };
    reflex_runtime::daemon::run(reflex_runtime::daemon::Options {
        dir: dir()?,
        bundle,
        device,
        dtype,
        setting: setting.name().to_string(),
        edgee: env!("CARGO_PKG_VERSION").to_string(),
        idle: IDLE,
    })
    .await
}

/// How a daemon differs from what this launch wants (`run` on `setting`, this edgee), if it does.
fn difference(status: &Status, run: &str, setting: &str) -> Option<String> {
    let edgee = env!("CARGO_PKG_VERSION");
    let mut differs = Vec::new();
    if status.run != run {
        differs.push(format!("{} (not {run})", status.run));
    }
    if status.setting != setting {
        let theirs = if status.setting.is_empty() {
            "?"
        } else {
            &status.setting
        };
        differs.push(format!(
            "{}={theirs} (not {setting})",
            SessionDevice::VARIABLE
        ));
    }
    if status.edgee != edgee {
        differs.push(format!("edgee {} (not {edgee})", status.edgee));
    }
    (!differs.is_empty()).then(|| differs.join(", "))
}

/// Joins the daemon that serves `bundle` as session `lease`, holding `mine` of its leases already
/// (0 on launch, 1 when renewing): the running one when it serves what this launch wants, or
/// when other sessions hold it (shared, never cut from under them); else a new one, started in
/// the background. Its model may still be loading. A `new_session` also tries a GPU runtime
/// left aside for a reason that may pass.
pub async fn ensure(bundle: &Path, lease: &str, mine: usize, new_session: bool) -> Result<Joined> {
    let socket = socket()?;
    let run = run_of(bundle);
    let session = SessionDevice::from_env()?;
    let setting = session.name();
    if let Ok(status) = daemon::status(&socket).await {
        if status.is_failed() && is_runtime(&status.device) {
            // A GPU runtime whose model would not load there: edgee's own daemon instead.
            if let Some(runtime) = runtime::find() {
                let said = status.error.as_deref().unwrap_or("its model did not load");
                runtime.mark_failed(&runtime::explain(said));
            }
        }
        match decide(&status, &run, setting, mine) {
            Decision::Join => return join(&socket, lease, None, None).await,
            Decision::Share(shared) => return join(&socket, lease, Some(shared), None).await,
            Decision::Replace => replace(&socket).await,
        }
    }
    let mut fallback = None;
    let usable = |runtime: &Runtime| runtime::allowed(session) && runtime.usable(new_session);
    if let Some(runtime) = runtime::find().filter(usable) {
        match start_runtime(&runtime, bundle, session).await {
            Ok(()) => {
                runtime.clear_failure();
                return join(&socket, lease, None, None).await;
            }
            Err(why) => {
                runtime.mark_failed(&why);
                let then = if runtime::passing(&why) {
                    "this edgee's own daemon serves this session, the next one tries the GPU again"
                } else {
                    "this edgee's own daemon serves it"
                };
                fallback = Some(format!(
                    "the {} runtime didn't start ({why}): {then}",
                    runtime.backend
                ));
            }
        }
    }
    start(bundle)?;
    let until = Instant::now() + START_WAIT;
    while daemon::status(&socket).await.is_err() {
        if Instant::now() >= until {
            bail!(
                "Reflex's daemon did not start: see {}",
                log().map(|l| l.display().to_string()).unwrap_or_default()
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    join(&socket, lease, None, fallback).await
}

/// Whether a daemon reporting `device` is a GPU runtime: edgee's own serves the CPU and the
/// Mac's GPU only.
fn is_runtime(device: &str) -> bool {
    !matches!(device, "CPU" | "GPU (Metal)")
}

/// Starts the GPU runtime's daemon and waits for it to answer: Err with why, in the
/// developer's words, when it exits first (a CUDA library missing, no usable GPU) or doesn't
/// answer in time.
async fn start_runtime(
    runtime: &Runtime,
    bundle: &Path,
    setting: SessionDevice,
) -> std::result::Result<(), String> {
    let socket = socket().map_err(|e| format!("{e:#}"))?;
    let mut child = spawn(runtime.daemon(&dir().map_err(|e| format!("{e:#}"))?, bundle, setting))
        .map_err(|e| format!("{e:#}"))?;
    let until = Instant::now() + START_WAIT;
    loop {
        if daemon::status(&socket).await.is_ok() {
            return Ok(());
        }
        if let Ok(Some(_)) = child.try_wait() {
            let said = log()
                .ok()
                .and_then(|log| std::fs::read_to_string(log).ok())
                .unwrap_or_default();
            return Err(runtime::explain(&said));
        }
        if Instant::now() >= until {
            let _ = child.kill();
            return Err(runtime::too_slow(START_WAIT));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Decision {
    /// It serves what this launch wants.
    Join,
    /// It does not, but other sessions hold it: share it rather than cut them off (why, for
    /// the developer).
    Share(String),
    /// Another protocol, a model that failed, or another setup no one else holds.
    Replace,
}

/// What a launch wanting `run` on `setting`, and holding `mine` of its leases, does with the
/// running daemon.
fn decide(status: &Status, run: &str, setting: &str, mine: usize) -> Decision {
    if status.protocol != PROTOCOL || status.is_failed() {
        return Decision::Replace;
    }
    let others = status.sessions.saturating_sub(mine);
    match difference(status, run, setting) {
        None => Decision::Join,
        Some(_) if others == 0 => Decision::Replace,
        Some(differs) => {
            let sessions = if others == 1 {
                "another session"
            } else {
                "other sessions"
            };
            Decision::Share(format!(
                "shared with {sessions}, which started it with {differs}; this session switches it once they end"
            ))
        }
    }
}

/// Takes the session's lease on the running daemon.
async fn join(
    socket: &Path,
    lease: &str,
    shared: Option<String>,
    fallback: Option<String>,
) -> Result<Joined> {
    Ok(Joined {
        status: daemon::renew(socket, lease).await?,
        shared,
        fallback,
    })
}

/// Stops the running daemon and waits for it to let go of its socket.
async fn replace(socket: &Path) {
    let _ = daemon::shutdown(socket).await;
    let until = Instant::now() + LOCK_WAIT;
    while daemon::status(socket).await.is_ok() && Instant::now() < until {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Holds the session's lease while it runs: renews it every [`daemon::HEARTBEAT`]; starts a
/// new daemon when none answers (it crashed, or was stopped); and switches a daemon set up
/// otherwise than this launch wants once this session is the last one holding it.
pub async fn keep_alive(bundle: PathBuf, lease: String) {
    let Ok(socket) = socket() else { return };
    let run = run_of(&bundle);
    let mut wait = FIRST_CHECK;
    loop {
        tokio::time::sleep(wait).await;
        wait = daemon::HEARTBEAT;
        let Ok(setting) = SessionDevice::from_env().map(SessionDevice::name) else {
            return;
        };
        match daemon::renew(&socket, &lease).await {
            Ok(status) => {
                if decide(&status, &run, setting, 1) == Decision::Replace {
                    let _ = ensure(&bundle, &lease, 1, false).await;
                }
            }
            Err(_) => {
                let _ = ensure(&bundle, &lease, 0, false).await;
            }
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

/// Starts `edgee reflex daemon` in the background, on its own: it outlives the launch. It serves
/// `bundle`, the one the launch wants, never the newest installed one, which may differ (an
/// organization's model rolled back to one installed earlier): a daemon serving another would be
/// replaced at every heartbeat.
fn start(bundle: &Path) -> Result<()> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args(["reflex", "daemon"])
        .env("EDGEE_REFLEX_MODEL", bundle);
    spawn(command)?;
    Ok(())
}

/// Runs a daemon command in the background, on its own, its output in the daemon's log.
fn spawn(mut command: Command) -> Result<Child> {
    let log = File::create(log()?)?;
    command
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        // Not in the terminal's process group: Ctrl-C in the session does not reach it.
        .process_group(0)
        .spawn()
        .context("Starting Reflex's daemon")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(run: &str, setting: &str, sessions: usize, state: &str) -> Status {
        Status {
            protocol: PROTOCOL,
            edgee: env!("CARGO_PKG_VERSION").to_string(),
            pid: 1,
            run: run.into(),
            device: "GPU".into(),
            setting: setting.into(),
            sessions,
            state: state.into(),
            error: None,
            questions: vec![],
        }
    }

    #[test]
    fn a_launch_joins_a_daemon_that_serves_what_it_wants() {
        let running = status("reflex-1", "auto", 2, "ready");
        assert_eq!(decide(&running, "reflex-1", "auto", 0), Decision::Join);
        let loading = status("reflex-1", "auto", 0, "loading");
        assert_eq!(decide(&loading, "reflex-1", "auto", 0), Decision::Join);
    }

    #[test]
    fn another_setup_is_shared_while_other_sessions_hold_it() {
        let other_model = status("reflex-1", "auto", 1, "ready");
        let Decision::Share(why) = decide(&other_model, "reflex-2", "auto", 0) else {
            panic!("another session holds it: never cut it off");
        };
        assert!(why.contains("another session"), "{why}");
        assert!(why.contains("reflex-1 (not reflex-2)"), "{why}");
        let other_device = status("reflex-1", "gpu", 2, "ready");
        let Decision::Share(why) = decide(&other_device, "reflex-1", "cpu", 0) else {
            panic!("a device setting is part of the setup");
        };
        assert!(why.contains("EDGEE_REFLEX_DEVICE=gpu (not cpu)"), "{why}");
    }

    #[test]
    fn another_setup_no_one_else_holds_is_replaced() {
        let unheld = status("reflex-1", "auto", 0, "ready");
        assert_eq!(decide(&unheld, "reflex-2", "auto", 0), Decision::Replace);
        // A session renewing its own lease, the last one holding it.
        let mine = status("reflex-1", "auto", 1, "ready");
        assert_eq!(decide(&mine, "reflex-2", "auto", 1), Decision::Replace);
        let failed = status("reflex-1", "auto", 3, "failed");
        assert_eq!(decide(&failed, "reflex-1", "auto", 0), Decision::Replace);
        let mut older = status("reflex-1", "auto", 3, "ready");
        older.protocol = PROTOCOL + 1;
        assert_eq!(decide(&older, "reflex-1", "auto", 0), Decision::Replace);
    }
}
