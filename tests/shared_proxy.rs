//! Two real launches of a stand-in Claude Code, labelled by the simulated model: one daemon
//! serves both, and they keep their address when it is killed under them.
#![cfg(all(unix, feature = "reflex", debug_assertions))]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::{Child, Command};

/// Edgee's console and gateway in one: the gateway's answers say what reached it.
async fn edgee() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let gateway = url.clone();
    tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let gateway = gateway.clone();
            tokio::spawn(async move {
                let mut socket = BufReader::new(socket);
                let mut head = Vec::new();
                loop {
                    let mut line = String::new();
                    if socket.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    if line.trim().is_empty() {
                        break;
                    }
                    head.push(line.trim().to_string());
                }
                let header = |name: &str| {
                    head.iter().find_map(|line| {
                        let (key, value) = line.split_once(": ")?;
                        key.eq_ignore_ascii_case(name).then(|| value.to_string())
                    })
                };
                let length = header("content-length").map_or(0, |n| n.parse().unwrap());
                socket.read_exact(&mut vec![0; length]).await.unwrap();
                let path = head[0].split(' ').nth(1).unwrap();
                let (status, body) = match path.split('?').next().unwrap() {
                    "/v1/organizations/org" => (
                        "200 OK",
                        json!({"id": "org", "name": "Org", "slug": "org", "gateway_api_url": gateway}),
                    ),
                    "/v1/organizations/org/ai-gateway-settings" => (
                        "200 OK",
                        json!({"reflex_enabled": true, "reflex_model_sources": {}}),
                    ),
                    "/v1/messages" => (
                        "200 OK",
                        json!({"path": path, "reflex": header("x-edgee-reflex")}),
                    ),
                    _ => ("404 Not Found", json!({})),
                };
                let body = body.to_string();
                let answer = format!(
                    "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(answer.as_bytes()).await;
            });
        }
    });
    url
}

fn command(home: &Path, url: &str, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_edgee"));
    command
        .args(args)
        .env_clear()
        .env("HOME", home)
        .env("TMPDIR", home)
        .env("PATH", format!("{}:/usr/bin:/bin", home.display()))
        .env("EDGEE_NO_UPDATE_CHECK", "1")
        .env("EDGEE_CONSOLE_API_URL", url)
        .env("EDGEE_REFLEX_SIMULATE", "1")
        .current_dir(home);
    command
}

/// Launches the stand-in as `name`: it notes the address it was given, then runs until the file
/// `done` exists.
async fn launch(home: &Path, url: &str, name: &str) -> (Child, String) {
    let child = command(home, url, &["-p", "test", "launch", "claude", name])
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let file = home.join(format!("{name}.url"));
    for _ in 0..300 {
        if let Ok(address) = fs::read_to_string(&file) {
            if address.ends_with('\n') {
                return (child, address.trim().to_string());
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("{name} did not start");
}

async fn send(address: &str) -> reqwest::Result<Value> {
    reqwest::Client::new()
        .post(format!("{address}/v1/messages"))
        .json(&json!({"tools": [{"name": "Bash"}], "messages": [{"role": "user", "content": "fix the login page"}]}))
        .timeout(Duration::from_secs(5))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await
}

/// The daemons started so far, from their log.
fn daemons(home: &Path) -> Vec<String> {
    let log = fs::read_to_string(home.join(".local/share/edgee/reflex/daemon.log"));
    log.unwrap_or_default()
        .lines()
        .filter_map(|line| line.split_once("(pid ")?.1.strip_suffix(')'))
        .map(String::from)
        .collect()
}

/// Kills the last daemon, whatever the test's outcome.
struct Cleanup<'a>(&'a Path);

impl Drop for Cleanup<'_> {
    fn drop(&mut self) {
        if let Some(pid) = daemons(self.0).last() {
            let _ = std::process::Command::new("kill")
                .args(["-9", pid])
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn launches_share_one_proxy_and_keep_it_when_the_daemon_dies() {
    // Short: a Unix socket's path has 104 bytes at most on macOS.
    let folder = tempfile::tempdir_in("/tmp").unwrap();
    let home = folder.path();
    fs::create_dir(home.join(".edgee")).unwrap();
    fs::write(
        home.join(".edgee/credentials.toml"),
        r#"version = 4
[profiles.test]
user_token = "token"
org_id = "org"
org_slug = "org"
enable_mcp = false
[profiles.test.claude]
api_key = "key"
connection = "api"
"#,
    )
    .unwrap();
    let claude = home.join("claude");
    fs::write(
        &claude,
        r#"#!/bin/sh
[ "$1" = --version ] && { echo '2.1.287 (Claude Code)'; exit; }
for name; do :; done
echo "$ANTHROPIC_BASE_URL" > "$HOME/$name.url"
while [ ! -e "$HOME/done" ]; do sleep 0.1; done
"#,
    )
    .unwrap();
    fs::set_permissions(&claude, fs::Permissions::from_mode(0o755)).unwrap();
    let url = edgee().await;
    let _cleanup = Cleanup(home);

    // At once: both may try to start the daemon.
    let ((mut a, first), (mut b, second)) =
        tokio::join!(launch(home, &url, "a"), launch(home, &url, "b"));
    let origin = |address: &str| address.rsplit_once('/').unwrap().0.to_string();
    assert!(first.starts_with("http://127.0.0.1:"), "{first}");
    assert_eq!(origin(&first), origin(&second), "one proxy");
    assert_ne!(first, second, "each session its own path");
    for address in [&first, &second] {
        let answer = send(address).await.unwrap();
        assert_eq!(answer["path"], "/v1/messages");
        let label = answer["reflex"].as_str().unwrap();
        assert!(label.contains("run=simulated"), "{label}");
    }
    assert_eq!(daemons(home).len(), 1);

    let killed = daemons(home).pop().unwrap();
    let status = std::process::Command::new("kill")
        .args(["-9", &killed])
        .status()
        .unwrap();
    assert!(status.success());
    for address in [&first, &second] {
        let mut answer = send(address).await;
        for _ in 0..100 {
            if answer.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            answer = send(address).await;
        }
        assert_eq!(answer.unwrap()["path"], "/v1/messages", "same address");
    }
    assert_ne!(daemons(home).last(), Some(&killed));

    fs::write(home.join("done"), "").unwrap();
    assert!(a.wait().await.unwrap().success());
    assert!(b.wait().await.unwrap().success());
    let left = fs::read_dir(home).unwrap().flatten().filter(|entry| {
        entry
            .file_name()
            .to_string_lossy()
            .starts_with("edgee-reflex-")
    });
    assert_eq!(left.count(), 0, "each session's folder is removed");
    let stopped = command(home, &url, &["reflex", "stop"])
        .output()
        .await
        .unwrap();
    assert!(String::from_utf8_lossy(&stopped.stdout).contains("stopped"));
}
