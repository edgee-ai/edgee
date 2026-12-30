//! A launch owns a gateway proxy. Only annotated sessions need a private Unix socket
//! for the daemon to read turns and save answers.

use std::future::Future;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use anyhow::Result;
use reflex_proxy::session::Session;
use tokio::task::JoinSet;

/// The session socket's name in its private folder.
const SOCKET: &str = "reflex.sock";

/// Reflex as a session's proxy runs it.
#[derive(Debug, Clone, Default)]
pub struct ReflexInfo {
    /// The model, as shown to the developer (`reflex-code 0.2.1`).
    pub name: String,
    /// Where the model runs (`GPU`, `CPU`), when the daemon said.
    pub device: Option<String>,
    /// The daemon's model was still loading when the session started.
    pub loading: bool,
    /// Why the session shares a daemon set up otherwise than it asked, if it does.
    pub shared: Option<String>,
}

pub struct LocalProxy {
    /// The agent's model endpoint.
    pub base_url: String,
    pub reflex: ReflexInfo,
    folder: Option<tempfile::TempDir>,
    /// Dropping the launch aborts its listeners and lease renewal.
    tasks: JoinSet<()>,
}

impl LocalProxy {
    /// Serve model requests and, for an annotated session, the daemon's page requests.
    pub fn serve(session: Session, gateway: &str, reflex: ReflexInfo) -> Result<Self> {
        let proxy_listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        proxy_listener.set_nonblocking(true)?;
        let base_url = format!("http://{}", proxy_listener.local_addr()?);
        let proxy_listener = tokio::net::TcpListener::from_std(proxy_listener)?;
        let mut tasks = JoinSet::new();
        let folder = if session.annotating() {
            let folder = tempfile::Builder::new()
                .prefix("edgee-reflex-")
                .permissions(std::fs::Permissions::from_mode(0o700))
                .tempdir()?;
            let listener = tokio::net::UnixListener::bind(folder.path().join(SOCKET))?;
            tasks.spawn(session.clone().serve_unix(listener));
            Some(folder)
        } else {
            None
        };
        let proxy = reflex_proxy::proxy::Proxy::new(gateway, session)?;
        tasks.spawn(proxy.serve(proxy_listener));
        Ok(Self {
            base_url,
            reflex,
            folder,
            tasks,
        })
    }

    pub fn annotating(&self) -> bool {
        self.folder.is_some()
    }

    pub fn page_socket(&self) -> Option<PathBuf> {
        self.folder.as_ref().map(|dir| dir.path().join(SOCKET))
    }

    /// Keep the daemon lease alive until the agent exits.
    pub fn keep_alive(&mut self, renewal: impl Future<Output = ()> + Send + 'static) {
        self.tasks.spawn(renewal);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_session_serves_from_a_private_folder_removed_after_it() {
        let api = crate::api::ApiClient::with_base_url("token", "http://127.0.0.1:1")
            .unwrap()
            .into_annotation_api("org", "s1")
            .unwrap();
        let page = reflex_proxy::page::Page::new(api, "Claude Code");
        // No labeller: `Simulated` is debug-only, and the socket needs none.
        let session = Session::default().with_page(page);
        let proxy =
            LocalProxy::serve(session, "http://127.0.0.1:1", ReflexInfo::default()).unwrap();
        assert!(proxy.base_url.starts_with("http://127.0.0.1:"));
        let socket = proxy.page_socket().unwrap();
        let folder = socket.parent().unwrap();
        assert!(socket.exists());
        assert_eq!(
            std::fs::metadata(folder).unwrap().permissions().mode() & 0o777,
            0o700
        );
        drop(proxy);
        assert!(!folder.exists());
    }
}
