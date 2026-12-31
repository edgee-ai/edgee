#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::Command;

async fn preview(org_reflex: bool, annotate: bool) {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join(".edgee");
    fs::create_dir(&config).unwrap();
    let credentials = r#"version = 4
[profiles.preview]
user_token = "token"
org_id = "org"
org_slug = "org"
enable_mcp = false
[profiles.preview.claude]
api_key = "key"
connection = "api"
"#;
    fs::write(config.join("credentials.toml"), credentials).unwrap();
    let claude = home.path().join("claude");
    fs::write(
        &claude,
        "#!/bin/sh\n[ \"$1\" = --version ] || exit 99\necho '2.1.287 (Claude Code)'\n",
    )
    .unwrap();
    fs::set_permissions(claude, fs::Permissions::from_mode(0o755)).unwrap();

    let console = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", console.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = console.accept().await.unwrap();
            let mut lines = BufReader::new(&mut socket).lines();
            let request = lines.next_line().await.unwrap().unwrap();
            while lines
                .next_line()
                .await
                .unwrap()
                .is_some_and(|s| !s.is_empty())
            {}
            let body = match request.split_whitespace().nth(1).unwrap() {
                "/v1/organizations/org" => serde_json::json!({
                    "id": "org", "name": "Org", "slug": "org",
                    "gateway_api_url": "https://gateway.example.org"
                }),
                // No usable source: even a regression must not fetch real weights.
                "/v1/organizations/org/ai-gateway-settings" => serde_json::json!({
                    "reflex_enabled": org_reflex, "reflex_model_sources": {}
                }),
                other => panic!("unexpected request: {other}"),
            };
            let response = format!("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\n\r\n{body}");
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    });

    let output = Command::new(env!("CARGO_BIN_EXE_edgee"))
        .args(["-p", "preview", "print-config", "claude", "--settings={}"])
        .env_clear()
        .env("HOME", home.path())
        .env("TMPDIR", home.path())
        .env("PATH", home.path())
        .env("EDGEE_NO_UPDATE_CHECK", "1")
        .env("EDGEE_CONSOLE_API_URL", url)
        .env("EDGEE_ANNOTATE", if annotate { "1" } else { "0" })
        .current_dir(home.path())
        .output()
        .await
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(!stderr.contains("Reflex"), "{stderr}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains("ANTHROPIC_BASE_URL=https://gateway.example.org"),
        "{stdout}"
    );
    assert!(stdout.contains("ENABLE_TOOL_SEARCH=true"), "{stdout}");
    assert!(!stdout.contains("EDGEE_REFLEX_SOCKET"), "{stdout}");
    assert!(!stdout.contains("EDGEE_ANNOTATE=1"), "{stdout}");
    assert!(!stdout.contains("x-edgee-annotate: 1"), "{stdout}");
    assert_eq!(
        fs::read_to_string(config.join("credentials.toml")).unwrap(),
        credentials
    );
    assert_eq!(fs::read_dir(config).unwrap().count(), 1);
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 2);
}

#[cfg(feature = "reflex")]
#[tokio::test]
async fn org_reflex_preview_skips_model_setup() {
    preview(true, false).await;
}

#[tokio::test]
async fn annotated_preview_skips_the_session_proxy() {
    preview(false, true).await;
}
