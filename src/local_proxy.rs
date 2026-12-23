//! A session's place on the local proxy: `edgee launch claude` takes one while the developer
//! annotates their turns, and every launch target when the organization runs Reflex for the
//! launch ([`crate::commands::launch::org_reflex`]). The agent sends its requests through it to
//! the gateway, and the Claude Code mod reaches it on a Unix socket in a new folder only this
//! user can open, removed when dropped ([`reflex_proxy::session`]).
//!
//! One proxy serves every session: Reflex's daemon ([`reflex_proxy::daemon`]), started by the
//! first launch that needs it. Only an edgee built without the `reflex` feature, which has no
//! daemon, runs a session's proxy in the launch itself.
//!
//! The proxy owns `x-edgee-annotate`, so `/edgee annotate off` clears the marker on the next
//! request. It keeps request ids for the mod's answers and, with Reflex, labels turns on this
//! machine. An organization can enable local labelling independently of annotation.

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use anyhow::Result;

/// What the session's proxy is for: the developer annotates, the organization runs Reflex for
/// this launch (the whole org, or a squad, member or key it covers), or both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Use {
    /// The developer annotates the session's turns (`EDGEE_ANNOTATE`, `/edgee annotate on`).
    pub annotating: bool,
    /// The organization runs Reflex for this launch: its turns are labelled whatever the
    /// developer annotates.
    pub org_reflex: bool,
}

/// Reflex as a session's proxy runs it.
#[derive(Debug, Clone, Default)]
pub struct ReflexInfo {
    pub run: String,
    /// Where the model runs (`GPU`, `CPU`), when the daemon said.
    pub device: Option<String>,
    /// The daemon's model was still loading when the session started.
    pub loading: bool,
    /// Why the session shares a daemon set up otherwise than it asked, if it does.
    pub shared: Option<String>,
}

pub struct LocalProxy {
    /// Where the mod claims its turns and switches annotation: `EDGEE_REFLEX_SOCKET`.
    pub socket: PathBuf,
    /// Where Claude Code sends its requests: `ANTHROPIC_BASE_URL`.
    pub base_url: String,
    /// Reflex, when it labels the session's turns.
    pub reflex: Option<ReflexInfo>,
    _folder: tempfile::TempDir,
    /// What serves the session, stopped with it: its hold on the daemon, or the proxy itself.
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for LocalProxy {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// A new folder for the session's mod socket, private before the socket exists (tempfile's
/// default follows the umask), and the socket's path in it.
fn private_folder() -> Result<(tempfile::TempDir, PathBuf)> {
    let folder = tempfile::Builder::new()
        .prefix("edgee-reflex-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let socket = folder.path().join("reflex.sock");
    Ok((folder, socket))
}

impl LocalProxy {
    /// Opens a session to `gateway` on the daemon, labelling with `model`, or with none and why.
    #[cfg(feature = "reflex")]
    pub async fn open(
        gateway: &str,
        used: Use,
        model: Result<reflex_proxy::daemon::Wanted, String>,
    ) -> Result<Self> {
        use crate::reflex::daemon;

        let (folder, socket) = private_folder()?;
        let session = reflex_proxy::daemon::Registration {
            id: uuid::Uuid::new_v4().simple().to_string(),
            gateway: gateway.to_string(),
            socket: socket.clone(),
            annotating: used.annotating,
            always: used.org_reflex,
            model,
        };
        let status = daemon::join(&session).await?;
        let wanted = session.model.as_ref().ok();
        Ok(Self {
            socket,
            base_url: status.base_url(&session.id),
            reflex: wanted.map(|wanted| ReflexInfo {
                run: status.run.clone(),
                device: Some(status.device.clone()).filter(|device| !device.is_empty()),
                loading: !status.is_ready(),
                shared: daemon::shared(&status, Some(wanted)),
            }),
            _folder: folder,
            tasks: vec![tokio::spawn(daemon::keep_alive(session))],
        })
    }

    /// Serves a session to `gateway` from this process, without Reflex, `why`: turns are claimed
    /// and their request ids kept, none labelled.
    #[cfg(not(feature = "reflex"))]
    pub fn serve(gateway: &str, used: Use, why: &str) -> Result<Self> {
        let session = reflex_proxy::session::Session::without_model(why).annotated(used.annotating);
        let (folder, socket) = private_folder()?;
        let listener = tokio::net::UnixListener::bind(&socket)?;
        let proxy_listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        proxy_listener.set_nonblocking(true)?;
        let base_url = format!("http://{}", proxy_listener.local_addr()?);
        let proxy_listener = tokio::net::TcpListener::from_std(proxy_listener)?;
        let proxy = reflex_proxy::proxy::Proxy::new(gateway, session.clone())?;
        Ok(Self {
            socket,
            base_url,
            reflex: None,
            _folder: folder,
            tasks: vec![
                tokio::spawn(session.serve_unix(listener)),
                tokio::spawn(proxy.serve(proxy_listener)),
            ],
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sessions_folder_is_private_and_removed_after_it() {
        let (folder, socket) = private_folder().unwrap();
        let path = folder.path().to_path_buf();
        assert_eq!(socket.parent(), Some(path.as_path()));
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o700
        );
        drop(folder);
        assert!(!path.exists());
    }
}
