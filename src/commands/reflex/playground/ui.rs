//! Pin the reviewed Space revision and each asset's SHA-256 in the CLI.
//! The Hub and the old current.json cache cannot authorize executable content.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use bytes::Bytes;
use reqwest::Client;
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;
use tokio::task::JoinSet;

const HUB: &str = "https://huggingface.co";
const SPACE: &str = "edgee/reflex-code";
const PINNED_UI: &str = include_str!("ui.json");

#[derive(Deserialize)]
struct Snapshot {
    revision: String,
    files: Vec<File>,
}

#[derive(Deserialize)]
struct File {
    name: String,
    // Preserve the existing blob cache, including LFS pointer IDs.
    blob: String,
    size: usize,
    sha256: String,
}

impl File {
    fn matches(&self, bytes: &[u8]) -> bool {
        self.size == bytes.len() && format!("{:x}", Sha256::digest(bytes)) == self.sha256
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
    template: String,
    assets: HashMap<String, Bytes>,
}

impl Ui {
    pub(super) fn page(&self, metadata: &Value, sensitivity: bool) -> Result<Bytes> {
        let examples = self
            .assets
            .get("static/examples.json")
            .context("Missing Space examples")?;
        let prompts: Value = serde_json::from_slice(examples)?;
        // Even JSON script elements can be closed by a custom model's name.
        let script_json = |value: &Value| value.to_string().replace('<', r"\u003c");
        let page = self
            .template
            .replace("{{sensitivity}}", if sensitivity { "1" } else { "0" })
            .replace("v{{model_version}}", "")
            .replace("{{examples}}", &script_json(&prompts))
            .replace(
                "</body>",
                &format!(
                    r#"<script id="edgee-local-metadata" type="application/json">{}</script><script type="module" src="/local.js"></script></body>"#,
                    script_json(metadata)
                ),
            );
        Ok(page.into())
    }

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

async fn load_from(cache: &Path, hub: &str, snapshot: Snapshot) -> Result<Ui> {
    fs::create_dir_all(cache).context("Cannot create the playground cache")?;
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(12))
        .build()?;
    let mut assets = HashMap::new();
    let mut downloads = JoinSet::new();
    for file in snapshot.files {
        let path = cache.join(&file.blob);
        if let Ok(bytes) = fs::read(&path) {
            if file.matches(&bytes) {
                assets.insert(file.name, Bytes::from(bytes));
                continue;
            }
        }
        let url = format!(
            "{hub}/spaces/{SPACE}/resolve/{}/{}",
            snapshot.revision, file.name
        );
        let client = client.clone();
        downloads.spawn(async move {
            let bytes = get(&client, &url, file.size).await?;
            ensure!(
                file.matches(&bytes),
                "File verification failed for {}",
                file.name
            );
            save(&path, &bytes)?;
            Ok::<_, anyhow::Error>((file.name, Bytes::from(bytes)))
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

pub(super) async fn load() -> Result<Ui> {
    load_from(
        &crate::config::global_data_dir().join("reflex/playground"),
        HUB,
        serde_json::from_str(PINNED_UI)?,
    )
    .await
    .context("Could not load the verified playground UI. Connect to Hugging Face and retry `edgee reflex playground`.")
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use std::sync::{Arc, Mutex};

    use http_body_util::Full;
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use tokio::net::TcpListener;

    use super::*;

    const HTML: &str = "<body>{{examples}}</body>";

    #[test]
    fn sensitivity_flag_matches_the_local_classifier() {
        let ui = Ui {
            template: r#"<html data-sensitivity="{{sensitivity}}">"#.into(),
            assets: HashMap::from([("static/examples.json".into(), Bytes::from_static(b"{}"))]),
        };
        for enabled in [true, false] {
            let page = ui.page(&Value::Null, enabled).unwrap();
            assert_eq!(page, format!(r#"<html data-sensitivity="{}">"#, u8::from(enabled)));
        }
    }

    #[test]
    fn page_embeds_space_prompts_separately_from_local_model_metadata() {
        let prompts = r#"{"checkout":[{"text":"Fix it"}],"context":[]}"#;
        let ui = Ui {
            template: r#"<body>{{examples}}<div id="local-model" hidden>Local server</div></body>"#
                .into(),
            assets: HashMap::from([("static/examples.json".into(), Bytes::from(prompts))]),
        };
        let metadata = serde_json::json!({"model":"</script><script>","hardware":"CPU"});
        let page = ui.page(&metadata, false).unwrap();
        let html = std::str::from_utf8(&page).unwrap();
        assert!(html.starts_with(&format!("<body>{prompts}")));
        assert!(html.contains(r#"<script id="edgee-local-metadata" type="application/json">"#));
        assert!(html.contains(r#""hardware":"CPU""#));
        assert!(!html.contains("</script><script>"));
        assert!(!html.contains("turns"));
    }

    fn snapshot() -> Snapshot {
        let files = [
            ("index.html", HTML),
            ("static/playground.css", "css"),
            ("static/playground.js", "first"),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, (name, data))| File {
            name: name.into(),
            blob: i.to_string(),
            size: data.len(),
            sha256: format!("{:x}", Sha256::digest(data)),
        })
        .collect();
        Snapshot {
            revision: "a".repeat(40),
            files,
        }
    }

    #[test]
    fn embedded_snapshot_pins_the_space_and_its_assets() {
        let snapshot: Snapshot = serde_json::from_str(PINNED_UI).unwrap();
        let hex = |s: &str, len| s.len() == len && s.bytes().all(|b| b.is_ascii_hexdigit());
        assert!(hex(&snapshot.revision, 40));
        for name in [
            "index.html",
            "static/playground.js",
            "static/playground.css",
            "static/examples.json",
        ] {
            assert!(snapshot.files.iter().any(|f| f.name == name));
        }
        for file in snapshot.files {
            assert!(hex(&file.blob, 40) && hex(&file.sha256, 64));
            assert!(
                file.name == "index.html"
                    || (file.name.starts_with("static/") && mime(&file.name).is_some())
            );
        }
    }

    #[tokio::test]
    async fn only_pinned_assets_are_accepted_online_and_offline() {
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
                        _ if path.ends_with("/index.html") => HTML.to_owned(),
                        _ if path.ends_with("/static/playground.css") => "css".into(),
                        _ if path.ends_with("/static/playground.js") => js.into(),
                        _ => "invalid".into(),
                    };
                    async move { Ok::<_, Infallible>(http::Response::new(Full::new(Bytes::from(body)))) }
                });
                tokio::spawn(http1::Builder::new().serve_connection(TokioIo::new(stream), service));
            }
        });

        let load = || load_from(cache.path(), &hub, snapshot());
        let ui = load().await.unwrap();
        assert_eq!(ui.template, HTML);
        assert!(ui.asset("/app.py").is_none());
        assert!(ui.asset("/static/../current.json").is_none());
        let paths = std::mem::take(&mut *requests.lock().unwrap());
        assert_eq!(paths.len(), 3);
        let pinned = format!("/spaces/{SPACE}/resolve/{}/", snapshot().revision);
        assert!(paths.iter().all(|p| p.starts_with(&pinned)));

        *latest.lock().unwrap() = "other";
        let cached = load().await.unwrap();
        assert_eq!(cached.asset("/static/playground.js").unwrap().1, "first");
        assert!(requests.lock().unwrap().is_empty());

        let js = cache.path().join("2");
        fs::write(&js, "other").unwrap();
        assert!(load().await.is_err());
        assert_eq!(requests.lock().unwrap().len(), 1);
        *latest.lock().unwrap() = "first";
        load().await.unwrap();
        assert_eq!(fs::read(&js).unwrap(), b"first");

        server.abort();
        let _ = server.await;
        let offline = load().await.unwrap();
        assert_eq!(offline.asset("/static/playground.js").unwrap().1, "first");
        fs::write(js, "other").unwrap();
        assert!(load().await.is_err());
    }
}
