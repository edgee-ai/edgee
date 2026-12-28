//! Resolve main once. All HTTP requests for this UI then use the same Space commit.
//! Only the manifest points to a complete, verified UI. Interrupted downloads leave
//! the previous manifest and its content-addressed files usable offline.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use bytes::Bytes;
use reqwest::Client;
use serde::Deserialize;
use sha1::Sha1;
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;
use tokio::task::JoinSet;

const HUB: &str = "https://huggingface.co";
const SPACE: &str = "edgee/reflex-code";
const MAX_UI: usize = 8 * 1024 * 1024;
const MAX_MANIFEST: usize = 256 * 1024;

#[derive(Deserialize)]
struct Revision {
    sha: String,
    siblings: Vec<File>,
}

#[derive(Deserialize)]
struct File {
    rfilename: String,
    #[serde(rename = "blobId")]
    blob: String,
    size: usize,
    lfs: Option<Lfs>,
}

#[derive(Deserialize)]
struct Lfs {
    sha256: String,
}

fn git_id(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

impl File {
    fn matches(&self, bytes: &[u8]) -> bool {
        if self.size != bytes.len() {
            return false;
        }
        // The Hub reports the Git blob ID of the pointer for LFS, not the file.
        if let Some(lfs) = &self.lfs {
            return format!("{:x}", Sha256::digest(bytes)) == lfs.sha256;
        }
        let mut hash = Sha1::new();
        hash.update(format!("blob {}\0", self.size));
        hash.update(bytes);
        format!("{:x}", hash.finalize()) == self.blob
    }
}

fn mime(path: &str) -> Option<&'static str> {
    Some(match path.rsplit_once('.')?.1 {
        "css" => "text/css",
        "js" | "mjs" => "text/javascript",
        "json" => "application/json",
        "svg" => "image/svg+xml",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        "woff2" => "font/woff2",
        _ => return None,
    })
}

pub(super) struct Ui {
    pub(super) template: String,
    assets: HashMap<String, Bytes>,
}

impl Ui {
    pub(super) fn asset(&self, path: &str) -> Option<(&'static str, Bytes)> {
        Some((
            mime(path)?,
            self.assets.get(path.strip_prefix('/')?)?.clone(),
        ))
    }
}

async fn get(client: &Client, url: &str, limit: usize) -> Result<Vec<u8>> {
    let mut response = client.get(url).send().await?.error_for_status()?;
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(data.len() + chunk.len() <= limit, "Unexpected file size");
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}

fn save(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut temp = NamedTempFile::new_in(path.parent().context("Missing cache directory")?)?;
    temp.write_all(bytes)?;
    temp.persist(path)?;
    Ok(())
}

async fn snapshot(cache: &Path, manifest: &[u8], remote: Option<(&Client, &str)>) -> Result<Ui> {
    let Revision { sha, siblings } = serde_json::from_slice(manifest)?;
    ensure!(git_id(&sha), "Invalid Space revision");
    let mut assets = HashMap::new();
    let mut downloads = JoinSet::new();
    let mut remaining = MAX_UI;
    for file in siblings {
        let name = &file.rfilename;
        if name != "index.html" && !(name.starts_with("static/") && mime(name).is_some()) {
            continue;
        }
        ensure!(
            git_id(&file.blob)
                && name.split('/').all(|part| !matches!(part, "" | "." | "..")
                    && part
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))),
            "Invalid Space asset"
        );
        remaining = remaining
            .checked_sub(file.size)
            .context("Playground UI too large")?;
        // Never use a remote filename as a filesystem path.
        let path = cache.join(&file.blob);
        if let Ok(bytes) = fs::read(&path) {
            if file.matches(&bytes) {
                assets.insert(file.rfilename, Bytes::from(bytes));
                continue;
            }
        }
        let (client, hub) = remote.context("Incomplete playground cache")?;
        let url = format!("{hub}/spaces/{SPACE}/resolve/{sha}/{name}");
        let client = client.clone();
        downloads.spawn(async move {
            let bytes = get(&client, &url, file.size).await?;
            ensure!(
                file.matches(&bytes),
                "File verification failed for {}",
                file.rfilename
            );
            save(&path, &bytes)?;
            Ok::<_, anyhow::Error>((file.rfilename, Bytes::from(bytes)))
        });
    }
    while let Some(download) = downloads.join_next().await {
        let (name, data) = download??;
        assets.insert(name, data);
    }
    let html = assets
        .remove("index.html")
        .context("Missing Space template")?;
    let template = std::str::from_utf8(&html)?;
    ensure!(
        template.contains("{{examples}}")
            && template.contains("</body>")
            && assets.contains_key("static/playground.js")
            && assets.contains_key("static/playground.css"),
        "This Space revision is incompatible with the local playground"
    );
    Ok(Ui {
        template: template.to_owned(),
        assets,
    })
}

async fn load_from(cache: &Path, hub: &str) -> Result<Ui> {
    fs::create_dir_all(cache).context("Cannot create the playground cache")?;
    let current = cache.join("current.json");
    let refresh = async {
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(12))
            .build()?;
        let url = format!("{hub}/api/spaces/{SPACE}/revision/main?blobs=true");
        let manifest = get(&client, &url, MAX_MANIFEST).await?;
        let ui = snapshot(cache, &manifest, Some((&client, hub))).await?;
        if fs::read(&current).ok().as_deref() != Some(&manifest) {
            save(&current, &manifest)?;
        }
        Ok::<_, anyhow::Error>(ui)
    };
    match refresh.await {
        Ok(ui) => Ok(ui),
        Err(error) => {
            if let Ok(bytes) = fs::read(current) {
                if let Ok(ui) = snapshot(cache, &bytes, None).await {
                    eprintln!("  Could not refresh the playground. Using the cached interface.");
                    return Ok(ui);
                }
            }
            Err(error).context("No usable playground UI cached. Connect to Hugging Face and retry `edgee reflex playground`.")
        }
    }
}

pub(super) async fn load() -> Result<Ui> {
    load_from(
        &crate::config::global_data_dir().join("reflex/playground"),
        HUB,
    )
    .await
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use std::sync::{Arc, Mutex};

    use http_body_util::Full;
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use serde_json::json;
    use tokio::net::TcpListener;

    use super::*;

    const HTML: &str = "<body>{{examples}}</body>";

    fn entry(name: &str, data: &str) -> serde_json::Value {
        let hash = Sha1::digest(format!("blob {}\0{data}", data.len()));
        json!({"rfilename":name, "size":data.len(), "blobId":format!("{hash:x}")})
    }

    fn manifest(js: &str) -> String {
        json!({
            "sha": "a".repeat(40),
            "siblings": [
                entry("index.html", HTML),
                entry("static/playground.css", "css"),
                entry("static/playground.js", js),
                entry("app.py", "server"),
            ]
        })
        .to_string()
    }

    #[tokio::test]
    async fn refresh_reuses_blobs_and_preserves_a_complete_offline_ui() {
        let cache = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hub = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = requests.clone();
        let latest = Arc::new(Mutex::new("first"));
        let version = latest.clone();
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let log = log.clone();
                let version = version.clone();
                let service = service_fn(move |request: hyper::Request<hyper::body::Incoming>| {
                    let path = request.uri().path();
                    log.lock().unwrap().push(path.to_owned());
                    let js = *version.lock().unwrap();
                    let body = match path {
                        "/api/spaces/edgee/reflex-code/revision/main" => manifest(js),
                        _ if path.ends_with("/index.html") => HTML.to_owned(),
                        _ if path.ends_with("/static/playground.css") => "css".into(),
                        _ if path.ends_with("/static/playground.js") && js != "broken" => js.into(),
                        _ => "invalid".into(),
                    };
                    async move { Ok::<_, Infallible>(http::Response::new(Full::new(Bytes::from(body)))) }
                });
                tokio::spawn(http1::Builder::new().serve_connection(TokioIo::new(stream), service));
            }
        });

        let refresh = || load_from(cache.path(), &hub);
        let ui = refresh().await.unwrap();
        assert_eq!(ui.template, HTML);
        assert!(ui.asset("/app.py").is_none());
        assert!(ui.asset("/static/../current.json").is_none());
        let paths = std::mem::take(&mut *requests.lock().unwrap());
        assert_eq!(paths.len(), 4);
        let pinned = format!("/spaces/{SPACE}/resolve/{}/", "a".repeat(40));
        assert!(paths[1..].iter().all(|p| p.starts_with(&pinned)));

        refresh().await.unwrap();
        assert_eq!(requests.lock().unwrap().len(), 1);
        *latest.lock().unwrap() = "next";
        let updated = refresh().await.unwrap();
        assert_eq!(updated.asset("/static/playground.js").unwrap().1, "next");
        assert_eq!(requests.lock().unwrap().len(), 3);

        *latest.lock().unwrap() = "broken";
        let fallback = refresh().await.unwrap();
        assert_eq!(fallback.asset("/static/playground.js").unwrap().1, "next");
        server.abort();
        let _ = server.await;
        let offline = refresh().await.unwrap();
        assert_eq!(offline.asset("/static/playground.js").unwrap().1, "next");
        let empty = tempfile::tempdir().unwrap();
        assert!(load_from(empty.path(), &hub).await.is_err());
    }

    #[test]
    fn lfs_files_use_the_downloaded_contents_sha256() {
        let data = b"image";
        let file = File {
            rfilename: "static/test.jpg".into(),
            size: data.len(),
            blob: "a".repeat(40),
            lfs: Some(Lfs {
                sha256: format!("{:x}", Sha256::digest(data)),
            }),
        };
        assert!(file.matches(data));
        assert!(!file.matches(b"wrong"));
    }
}
