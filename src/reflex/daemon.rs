//! `edgee reflex daemon`: Reflex's model, loaded once for every session on this machine, and the
//! annotation page for all of them ([`reflex_proxy::daemon`], [`reflex_proxy::board`]).
//!
//! `edgee launch` starts it when none answers ([`ensure`]), in the background and on its
//! own (its own process group, its output in `daemon.log`). A lock file keeps it to one per user.
//!
//! Each session holds a lease on it ([`keep_alive`]). A launch that wants another edgee, model
//! or `EDGEE_REFLEX_DEVICE` than the daemon runs replaces it only when no other session holds a
//! lease: otherwise it shares the running one, says so, and its own heartbeat switches the daemon
//! to what it wants once it is the last session. It stops once no session holds a lease for
//! [`IDLE`], or with `edgee reflex stop`.
//!
//! Its socket, lock and log live in `<data dir>/reflex/`, a folder only this user can open. The
//! annotation page prefers 127.0.0.1:[`PAGE_PORT`]. Each daemon issues a new private link.

use std::fs::{File, OpenOptions};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use reflex_proxy::board::Board;
use reflex_proxy::daemon::{self, About, Status, PROTOCOL};
use reflex_proxy::model::Model;

use super::{Bundle, SessionDevice};

/// A session's place on the daemon: its status, and why the session shares a daemon set up
/// otherwise than it asked, if it does.
pub struct Joined {
    pub status: Status,
    pub shared: Option<String>,
}

/// How long the daemon stays up once no session has asked it anything.
pub const IDLE: Duration = Duration::from_secs(15 * 60);

/// How long a launch waits for a daemon it started to answer.
const START_WAIT: Duration = Duration::from_secs(10);

/// How long a new daemon waits for the one it replaces to let go of the lock.
const LOCK_WAIT: Duration = Duration::from_secs(5);

/// Where the annotation page listens, when nothing else does.
pub const PAGE_PORT: u16 = 47_219;

/// How long a new daemon waits for the one it replaces to let go of the page's port.
const PORT_WAIT: Duration = Duration::from_secs(1);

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

/// Runs the daemon: the model sessions use ([`super::default_bundle`]: the launch's, which
/// [`ensure`] names in `EDGEE_REFLEX_MODEL`) on the device they use ([`SessionDevice`]), until
/// stopped or idle. Returns at once when another daemon holds the lock.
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
        setting: SessionDevice::from_env()?.name().to_string(),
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
    let board = board().await;
    daemon::serve(model, about, listener, IDLE, board).await;
    let _ = std::fs::remove_file(&socket);
    let _ = std::fs::remove_file(dir.join("annotate.html"));
    eprintln!("Reflex daemon: stopped");
    drop(lock);
    // A label still running on a blocking thread would keep the runtime from shutting down.
    std::process::exit(0);
}

/// The annotation page and where it listens: [`PAGE_PORT`], else any port. None when it cannot
/// listen: sessions are labelled all the same.
async fn board() -> Option<(Board, tokio::net::TcpListener)> {
    let until = Instant::now() + PORT_WAIT;
    let listener = loop {
        match tokio::net::TcpListener::bind(("127.0.0.1", PAGE_PORT)).await {
            Ok(listener) => break Ok(listener),
            Err(_) if Instant::now() < until => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(_) => break tokio::net::TcpListener::bind(("127.0.0.1", 0)).await,
        }
    };
    let listener = match listener {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("Reflex daemon: no annotation page: {e}");
            return None;
        }
    };
    let origin = format!("http://{}", listener.local_addr().ok()?);
    eprintln!("Reflex daemon: annotation page on {origin}");
    Some((Board::new(&origin), listener))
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

/// How a daemon differs from what this launch wants (`run` on `setting`, this edgee), if it does.
fn difference(status: &Status, run: &str, setting: &str) -> Option<String> {
    let edgee = env!("CARGO_PKG_VERSION");
    let mut differs = Vec::new();
    if status.run != run {
        differs.push(format!(
            "{} (not {})",
            super::name_of_run(&status.run),
            super::name_of_run(run)
        ));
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
/// (0 on launch, 1 when renewing), its turns on the annotation page once it gives its socket,
/// `page`: the running one when it serves what this launch wants, or when other sessions hold
/// it (shared, never cut from under them); else a new one, started in the background. Its model
/// may still be loading.
pub async fn ensure(
    bundle: &Path,
    lease: &str,
    mine: usize,
    page: Option<&Path>,
) -> Result<Joined> {
    let socket = socket()?;
    let run = run_of(bundle);
    let setting = SessionDevice::from_env()?.name();
    if let Ok(status) = daemon::status(&socket).await {
        match decide(&status, &run, setting, mine) {
            Decision::Join => return join(&socket, lease, page, None).await,
            Decision::Share(shared) => return join(&socket, lease, page, Some(shared)).await,
            Decision::Replace => replace(&socket).await,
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
    join(&socket, lease, page, None).await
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
    page: Option<&Path>,
    shared: Option<String>,
) -> Result<Joined> {
    Ok(Joined {
        status: daemon::renew(socket, lease, page).await?,
        shared,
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

/// Register the session's page socket immediately and on each renewal, including after a
/// daemon restart. A session without a page already took its lease in `ensure`.
pub async fn keep_alive(bundle: PathBuf, lease: String, page: Option<PathBuf>) {
    let Ok(socket) = socket() else { return };
    let run = run_of(&bundle);
    let page = page.as_deref();
    if page.is_some() {
        let _ = daemon::renew(&socket, &lease, page).await;
    }
    loop {
        tokio::time::sleep(daemon::HEARTBEAT).await;
        let Ok(setting) = SessionDevice::from_env().map(SessionDevice::name) else {
            return;
        };
        match daemon::renew(&socket, &lease, page).await {
            // A model that failed to load fails again: replacing its daemon on every heartbeat
            // would only lose the annotation page's browser token. The next launch retries it;
            // another setup, once no one else holds the daemon, replaces it as usual.
            Ok(status) if status.is_failed() && difference(&status, &run, setting).is_none() => {}
            Ok(status) => {
                if decide(&status, &run, setting, 1) == Decision::Replace {
                    let _ = ensure(&bundle, &lease, 1, page).await;
                }
            }
            Err(_) => {
                let _ = ensure(&bundle, &lease, 0, page).await;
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
    let log = File::create(log()?)?;
    Command::new(std::env::current_exe()?)
        .args(["reflex", "daemon"])
        .env("EDGEE_REFLEX_MODEL", bundle)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        // Not in the terminal's process group: Ctrl-C in the session does not reach it.
        .process_group(0)
        .spawn()
        .context("Starting Reflex's daemon")?;
    Ok(())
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
            annotation_page: false,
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
    fn a_v1_daemon_without_a_page_survives_launch_and_renewal() {
        let running: Status = serde_json::from_value(serde_json::json!({
            "protocol": 1, "edgee": "older", "pid": 42, "run": "reflex-1",
            "device": "CPU", "setting": "auto", "sessions": 2, "state": "ready"
        }))
        .unwrap();
        assert!(!running.annotation_page);
        for mine in [0, 1] {
            assert!(matches!(
                decide(&running, "reflex-1", "auto", mine),
                Decision::Share(_)
            ));
        }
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
