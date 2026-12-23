//! The local proxy `edgee launch claude` runs while the developer annotates their turns, and
//! every launch target runs then or when the organization runs Reflex for the launch
//! ([`reflex_proxy::proxy`], [`crate::commands::launch::org_reflex`]): the agent sends its
//! requests through it to the gateway, and the Claude Code mod reaches it on a Unix socket in a
//! new folder only this user can open, removed with it when dropped ([`reflex_proxy::session`]).
//!
//! Its turns go on the annotation page Reflex's daemon serves for every session
//! ([`reflex_proxy::board`]), which reads them on the same socket ([`reflex_proxy::page`]).
//! Without Reflex there is no daemon, so no page.
//!
//! It owns `x-edgee-annotate`, so `/edgee annotate off` clears the marker on the next request.
//! It keeps request ids for the mod's answers and, with Reflex, labels turns on this machine.
//! An organization can enable local labelling independently of annotation.

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Mutex;

use anyhow::Result;
use reflex_proxy::page::{Api, Page};
use reflex_proxy::session::Session;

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

impl Use {
    /// `session`, set up for this use.
    pub fn session(self, session: Session) -> Session {
        let session = session.annotated(self.annotating);
        if self.org_reflex {
            session.labelling_always()
        } else {
            session
        }
    }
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

/// The annotation page of Reflex's daemon, at `url`; `register` gives it the session's socket.
pub struct PageHost {
    pub url: String,
    pub register: Box<dyn FnOnce(PathBuf) + Send>,
}

pub struct LocalProxy {
    /// Where the mod claims its turns and switches annotation: `EDGEE_REFLEX_SOCKET`.
    pub socket: PathBuf,
    /// Where Claude Code sends its requests: `ANTHROPIC_BASE_URL`.
    pub base_url: String,
    /// Reflex, when it labels the session's turns.
    pub reflex: Option<ReflexInfo>,
    session: Session,
    _folder: tempfile::TempDir,
    /// What keeps the session's model up (its lease on Reflex's daemon), stopped with it.
    keep_alive: Option<tokio::task::JoinHandle<()>>,
    /// The daemon's annotation page, until the session's turns go on it.
    page: Mutex<Option<PageHost>>,
}

impl Drop for LocalProxy {
    fn drop(&mut self) {
        if let Some(task) = self.keep_alive.take() {
            task.abort();
        }
    }
}

impl LocalProxy {
    /// Serves `session`'s proxy to `gateway` and its mod socket.
    pub fn serve(session: Session, gateway: &str) -> Result<Self> {
        // Created private (tempfile's default follows the umask), before the socket exists.
        let folder = tempfile::Builder::new()
            .prefix("edgee-reflex-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let socket = folder.path().join("reflex.sock");
        let listener = tokio::net::UnixListener::bind(&socket)?;
        let proxy_listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        proxy_listener.set_nonblocking(true)?;
        let base_url = format!("http://{}", proxy_listener.local_addr()?);
        let proxy_listener = tokio::net::TcpListener::from_std(proxy_listener)?;
        let proxy = reflex_proxy::proxy::Proxy::new(gateway, session.clone())?;
        tokio::spawn(session.clone().serve_unix(listener));
        tokio::spawn(proxy.serve(proxy_listener));
        Ok(Self {
            socket,
            base_url,
            reflex: None,
            session,
            _folder: folder,
            keep_alive: None,
            page: Mutex::new(None),
        })
    }

    /// Puts the session's turns on Reflex's annotation page, saving its answers to `api`, as
    /// `set_up` leaves it: the page's address. None without one: no Reflex, or a daemon from
    /// before the page.
    pub fn open_page(&self, api: Api, set_up: impl FnOnce(Page) -> Page) -> Result<Option<String>> {
        let Some(host) = self.page.lock().unwrap().take() else {
            return Ok(None);
        };
        let url = self.session.open_page(set_up(Page::new(host.url, api)?));
        (host.register)(self.socket.clone());
        Ok(Some(url))
    }

    /// The proxy without Reflex, `why`: turns are claimed and their request ids kept, none
    /// labelled.
    pub fn without_reflex(gateway: &str, why: &str, used: Use) -> Result<Self> {
        Self::serve(used.session(Session::without_model(why)), gateway)
    }

    /// The same proxy, labelling with Reflex as `info` says, kept up by `keep_alive`, its
    /// turns on the daemon's annotation `page` when it serves one.
    pub fn with_reflex(
        mut self,
        info: ReflexInfo,
        keep_alive: Option<tokio::task::JoinHandle<()>>,
        page: Option<PageHost>,
    ) -> Self {
        self.reflex = Some(info);
        self.keep_alive = keep_alive;
        self.page = Mutex::new(page);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_session_serves_from_a_private_folder_removed_after_it() {
        // No model: the proxy starts anyway, and turns go unlabelled.
        let used = Use {
            annotating: true,
            org_reflex: false,
        };
        let proxy = LocalProxy::without_reflex("http://127.0.0.1:1", "no model", used).unwrap();
        assert!(proxy.base_url.starts_with("http://127.0.0.1:"));
        assert!(proxy.reflex.is_none());
        let folder = proxy.socket.parent().unwrap().to_path_buf();
        assert!(proxy.socket.exists());
        assert_eq!(
            std::fs::metadata(&folder).unwrap().permissions().mode() & 0o777,
            0o700
        );
        drop(proxy);
        assert!(!folder.exists());
    }
}
