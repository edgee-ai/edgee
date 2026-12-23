//! `edgee reflex daemon`: the one local proxy, and Reflex's model, for every session on this
//! machine ([`reflex_proxy::daemon`]).
//!
//! `edgee launch` starts it when none answers ([`join`]), in the background and on its own (its
//! own process group, its output in `daemon.log`). A lock file keeps it to one per user.
//!
//! Each session registers with it and holds a lease ([`keep_alive`]). Agents keep the proxy
//! address they were launched with, so a daemon that goes away is started again at once by its
//! sessions, on the same port (`daemon.port`), and they register again. A launch from another
//! edgee version replaces the daemon only when no session holds a lease: otherwise it shares the
//! running one and says so. It stops once no session holds a lease for [`IDLE`], or with
//! `edgee reflex stop`.
//!
//! Its sockets, lock and log live in `<data dir>/reflex/`, a folder only this user can open.

use std::fs::{File, OpenOptions};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use reflex_proxy::daemon::{self, Loader, Logged, Registration, Status, Wanted, PROTOCOL};
use reflex_proxy::model::Model;

use super::{Bundle, SessionDevice};

/// How long the daemon stays up once no session has asked it anything.
pub const IDLE: Duration = Duration::from_secs(15 * 60);

/// How long a launch waits for a daemon it started to answer.
const START_WAIT: Duration = Duration::from_secs(10);

/// How long a new daemon waits for the one it replaces to let go of the lock.
const LOCK_WAIT: Duration = Duration::from_secs(5);

/// How long a session waits to try again when the daemon cannot be started.
const RETRY: Duration = Duration::from_secs(1);

/// The log starts over past this size.
const MAX_LOG: u64 = 4 << 20;

/// The open files the daemon asks for: each request in flight, of any session, takes two, and
/// macOS gives a process 256.
const OPEN_FILES: libc::rlim_t = 8192;

/// The bundle that stands for [`reflex_proxy::session::Simulated`] (debug builds only).
#[cfg(debug_assertions)]
const SIMULATED: &str = "simulated";

/// `<data dir>/reflex`, created private.
pub fn dir() -> Result<PathBuf> {
    let dir = crate::config::global_data_dir().join("reflex");
    std::fs::create_dir_all(&dir).with_context(|| format!("Creating {}", dir.display()))?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    Ok(dir)
}

/// Where the daemon answers. Named for its protocol: an edgee that speaks another has its own.
pub fn socket() -> Result<PathBuf> {
    Ok(dir()?.join(format!("daemon-{PROTOCOL}.sock")))
}

/// The daemon's output.
pub fn log() -> Result<PathBuf> {
    Ok(dir()?.join("daemon.log"))
}

/// The model in `bundle`, run as `EDGEE_REFLEX_DEVICE` says.
pub fn wanted(bundle: &Path) -> Result<Wanted> {
    Ok(Wanted {
        // The daemon runs in another folder than the launch.
        bundle: std::path::absolute(bundle)?,
        run: bundle
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        setting: SessionDevice::from_env()?.name().to_string(),
    })
}

/// The stand-in with fixed rules, in place of a model.
#[cfg(debug_assertions)]
pub fn simulated() -> Wanted {
    Wanted {
        bundle: SIMULATED.into(),
        run: SIMULATED.into(),
        setting: SessionDevice::Auto.name().into(),
    }
}

/// Runs the daemon until stopped or idle. Returns at once when another daemon holds the lock.
pub async fn run() -> Result<()> {
    let dir = dir()?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(format!("daemon-{PROTOCOL}.lock")))?;
    if !take(&lock).await {
        eprintln!("Reflex daemon: another one is running");
        return Ok(());
    }
    raise_open_files();
    let proxy = listen(&dir.join(format!("daemon-{PROTOCOL}.port"))).await?;
    let socket = socket()?;
    // Left by a daemon that did not stop cleanly: the lock says none is running.
    let _ = std::fs::remove_file(&socket);
    let listener = tokio::net::UnixListener::bind(&socket)
        .with_context(|| format!("Listening on {}", socket.display()))?;
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;

    let edgee = env!("CARGO_PKG_VERSION");
    eprintln!(
        "Reflex daemon {edgee}: proxy on {} (pid {})",
        proxy.local_addr()?,
        std::process::id()
    );
    let loader: Loader = Arc::new(load);
    daemon::serve(edgee, loader, listener, proxy, IDLE).await?;
    let _ = std::fs::remove_file(&socket);
    eprintln!("Reflex daemon: stopped");
    drop(lock);
    // A label still running on a blocking thread would keep the runtime from shutting down.
    std::process::exit(0);
}

/// Loads the model a session wants into `model`, in the background.
fn load(model: &Model, wanted: &Wanted) -> Result<String> {
    #[cfg(debug_assertions)]
    if wanted.bundle.as_os_str() == SIMULATED {
        model.load(
            || Ok(Logged(reflex_proxy::session::Simulated)),
            |_| eprintln!("Reflex daemon: simulated"),
        );
        return Ok("CPU".into());
    }
    let Some((device, dtype)) = SessionDevice::parse(Some(&wanted.setting))?.resolve()? else {
        bail!(
            "{}=off: Reflex does not run on this machine",
            SessionDevice::VARIABLE
        );
    };
    let place = if device.is_cpu() { "CPU" } else { "GPU" };
    eprintln!("Reflex daemon: loading {} on the {place}", wanted.run);
    let bundle = wanted.bundle.clone();
    let started = Instant::now();
    model.load(
        move || Bundle::load(&bundle, &device, dtype).map(Logged),
        move |outcome| match outcome {
            Ok(run) => eprintln!("Reflex daemon: {run} ready in {:.1?}", started.elapsed()),
            Err(e) => eprintln!("Reflex daemon: the model did not load: {e:#}"),
        },
    );
    Ok(place.into())
}

/// The proxy's listener, on the port the last daemon had (kept in `file`): the agents of
/// sessions still running send their requests there.
async fn listen(file: &Path) -> Result<tokio::net::TcpListener> {
    let last = std::fs::read_to_string(file)
        .ok()
        .and_then(|port| port.trim().parse::<u16>().ok());
    if let Some(port) = last {
        match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
            Ok(listener) => return Ok(listener),
            Err(e) => eprintln!(
                "Reflex daemon: port {port} is taken ({e}): sessions already running lose their proxy"
            ),
        }
    }
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    std::fs::write(file, listener.local_addr()?.port().to_string())?;
    Ok(listener)
}

/// Asks for [`OPEN_FILES`], or as many as this process may have.
fn raise_open_files() {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: both calls only read or write `limit`, which outlives them.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0 && limit.rlim_cur < OPEN_FILES {
            limit.rlim_cur = OPEN_FILES.min(limit.rlim_max);
            libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
        }
    }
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

/// Opens a launch's session on the daemon: the running one, unless another edgee version runs it
/// and no session holds it; else a new one, started in the background. Its model may still be
/// loading.
pub async fn join(session: &Registration) -> Result<Status> {
    let socket = socket()?;
    if let Ok(status) = daemon::status(&socket).await {
        if status.edgee == env!("CARGO_PKG_VERSION") || status.sessions > 0 {
            return daemon::register(&socket, session).await;
        }
        replace(&socket).await;
    }
    start_and_register(&socket, session).await
}

/// Starts a daemon and opens `session` on the one that answers, this one or another session's.
async fn start_and_register(socket: &Path, session: &Registration) -> Result<Status> {
    start()?;
    let until = Instant::now() + START_WAIT;
    while daemon::status(socket).await.is_err() {
        if Instant::now() >= until {
            bail!("Reflex's daemon did not start: see {}", log()?.display());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    daemon::register(socket, session).await
}

/// Why the session shares a daemon set up otherwise than it asked, if it does.
pub fn shared(status: &Status, wanted: Option<&Wanted>) -> Option<String> {
    let edgee = env!("CARGO_PKG_VERSION");
    let mut differs = Vec::new();
    if let Some(wanted) = wanted {
        if status.run != wanted.run {
            differs.push(format!("{} (not {})", status.run, wanted.run));
        }
        if status.setting != wanted.setting {
            differs.push(format!(
                "{}={} (not {})",
                SessionDevice::VARIABLE,
                status.setting,
                wanted.setting
            ));
        }
    }
    if status.edgee != edgee {
        differs.push(format!("edgee {} (not {edgee})", status.edgee));
    }
    (!differs.is_empty()).then(|| {
        format!(
            "shared with your other sessions, which run {} until they end",
            differs.join(", ")
        )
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

/// Holds the session while its agent runs: renews its lease every [`daemon::HEARTBEAT`], and
/// starts a new daemon as soon as the running one goes away (it crashed, or was stopped), since
/// the agent's requests go through it.
pub async fn keep_alive(session: Registration) {
    let Ok(socket) = socket() else { return };
    loop {
        let _ = tokio::time::timeout(daemon::HEARTBEAT, daemon::gone(&socket)).await;
        if daemon::register(&socket, &session).await.is_err()
            && start_and_register(&socket, &session).await.is_err()
        {
            tokio::time::sleep(RETRY).await;
        }
    }
}

/// Stops the daemon: the sessions it was serving, None when none was running. They start it
/// again.
pub async fn stop() -> Result<Option<usize>> {
    let socket = socket()?;
    let Ok(status) = daemon::status(&socket).await else {
        return Ok(None);
    };
    daemon::shutdown(&socket).await?;
    Ok(Some(status.sessions))
}

/// Starts `edgee reflex daemon` in the background, on its own: it outlives the launch.
fn start() -> Result<()> {
    let path = log()?;
    // Several sessions may start one at once: only one stays, and the others must not wipe its
    // log.
    let full = std::fs::metadata(&path).is_ok_and(|log| log.len() > MAX_LOG);
    let log = OpenOptions::new().create(true).append(true).open(path)?;
    if full {
        log.set_len(0)?;
    }
    Command::new(std::env::current_exe()?)
        .args(["reflex", "daemon"])
        // Any folder that stays: the launch's may be removed or unmounted.
        .current_dir(dir()?)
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

    fn status(run: &str, setting: &str) -> Status {
        Status {
            edgee: env!("CARGO_PKG_VERSION").to_string(),
            pid: 1,
            port: 1,
            run: run.into(),
            device: "GPU".into(),
            setting: setting.into(),
            sessions: 2,
            state: "ready".into(),
            error: None,
        }
    }

    fn wants(run: &str, setting: &str) -> Wanted {
        Wanted {
            bundle: run.into(),
            run: run.into(),
            setting: setting.into(),
        }
    }

    #[test]
    fn a_session_hears_what_it_shares_and_did_not_ask_for() {
        let running = status("reflex-1", "gpu");
        assert_eq!(shared(&running, Some(&wants("reflex-1", "gpu"))), None);
        assert_eq!(shared(&running, None), None);
        let why = shared(&running, Some(&wants("reflex-2", "cpu"))).unwrap();
        assert!(why.contains("reflex-1 (not reflex-2)"), "{why}");
        assert!(why.contains("EDGEE_REFLEX_DEVICE=gpu (not cpu)"), "{why}");
        let mut older = status("reflex-1", "gpu");
        older.edgee = "0.0.1".into();
        assert!(shared(&older, None).unwrap().contains("edgee 0.0.1 (not"));
    }

    #[tokio::test]
    async fn the_next_daemon_listens_where_the_last_one_did() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("port");
        let first = listen(&file).await.unwrap();
        let port = first.local_addr().unwrap().port();
        let elsewhere = listen(&file).await.unwrap().local_addr().unwrap().port();
        assert_ne!(elsewhere, port, "taken: another port, kept from now on");
        drop(first);
        let next = listen(&file).await.unwrap();
        assert_eq!(next.local_addr().unwrap().port(), elsewhere);
    }
}
