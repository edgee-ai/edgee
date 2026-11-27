//! `edgee launch agy`: Antigravity CLI (<https://antigravity.google/docs/cli>).
//!
//! ## Provider: Gemini Enterprise gateway mode, env only
//!
//! `AGY_LLM_GATEWAY_URL` switches agy to a gateway and skips Google sign-in
//! (<https://docs.cloud.google.com/gemini/enterprise/docs/ai-developer-tools/connect-enterprise-gateway>).
//! `_WIRE_PROTOCOL=openai` makes it POST OpenAI Chat Completions to
//! `<url>/v1/chat/completions` (verified against agy 1.5.18: streaming with
//! `include_usage`, `Authorization: Bearer <key>`, `_HEADERS` forwarded). The
//! default `genai` protocol needs a Gemini ingress the gateway does not have.
//!
//! agy has no model discovery in this mode, so the model list is fetched from
//! the gateway's `/v1/models` and handed over through `_MODELS`.
//!
//! ## MCP: one additive entry in `~/.gemini/config/mcp_config.json`
//!
//! agy has no per-launch MCP flag and does not document env expansion in
//! `headers`, so the `edgee` server (and its bearer token) is written to the
//! global file for the run and removed on exit. Only the `edgee` key is touched.
//! agy has no per-launch prompt flag either, so the model is not nudged to use
//! the session tools.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::{json, Map, Value};

use super::util;

/// Used when the gateway lists no model of its own to pick.
const DEFAULT_MODEL: &str = "google/gemini-3-pro";

/// Escape hatch for the default model.
const MODEL_ENV_OVERRIDE: &str = "EDGEE_AGY_MODEL";

/// First agy release that documents gateway mode.
const MIN_VERSION: (u32, u32, u32) = (1, 2, 15);

const MCP_SERVER_NAME: &str = "edgee";

#[derive(Debug, clap::Parser)]
#[command(disable_help_flag = true)]
pub struct Options {
    /// Extra args passed through to the agy CLI
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub args: Vec<String>,
}

/// First `major.minor.patch` token in `agy --version` output.
fn parse_version(output: &str) -> Option<(u32, u32, u32)> {
    output.split_whitespace().find_map(|part| {
        let mut parts = part
            .trim_matches(|c: char| !c.is_ascii_digit() && c != '.')
            .split('.');
        let version = (
            parts.next()?.parse().ok()?,
            parts.next()?.parse().ok()?,
            parts.next()?.parse().ok()?,
        );
        parts.next().is_none().then_some(version)
    })
}

/// The model agy opens on: the override, else [`DEFAULT_MODEL`] when the gateway
/// serves it (or listed nothing), else the gateway's first `google/` model, else
/// its first model. A blank override reads as unset.
fn pick_default_model(override_value: Option<&str>, available: &[String]) -> String {
    if let Some(model) = override_value.map(str::trim).filter(|m| !m.is_empty()) {
        return model.to_string();
    }
    if available.is_empty() || available.iter().any(|m| m == DEFAULT_MODEL) {
        return DEFAULT_MODEL.to_string();
    }
    available
        .iter()
        .find(|m| m.starts_with("google/"))
        .or_else(|| available.first())
        .cloned()
        .unwrap_or_else(|| DEFAULT_MODEL.to_string())
}

/// Default first, then the rest of the gateway's models without duplicates.
fn model_list(default: &str, available: &[String]) -> Vec<String> {
    let mut models = vec![default.to_string()];
    for model in available {
        if !models.contains(model) {
            models.push(model.clone());
        }
    }
    models
}

/// `AGY_LLM_GATEWAY_HEADERS` value: one `Name: Value` per line.
fn gateway_headers(
    api_key: &str,
    session_id: &str,
    repo: Option<&str>,
    debug_log: Option<(&str, &str)>,
) -> String {
    let mut lines = vec![
        format!("x-edgee-api-key: {api_key}"),
        format!("x-edgee-session-id: {session_id}"),
    ];
    if let Some(repo) = repo {
        lines.push(format!("x-edgee-repo: {repo}"));
    }
    if let Some((pubkey, salt)) = debug_log {
        lines.push(format!("x-edgee-debug-pubkey: {pubkey}"));
        lines.push(format!("x-edgee-debug-salt: {salt}"));
    }
    lines.join("\n")
}

fn gateway_env(gateway_url: &str, api_key: &str, headers: String, models: &[String]) -> Vec<(&'static str, String)> {
    vec![
        ("AGY_LLM_GATEWAY_URL", gateway_url.trim_end_matches('/').to_string()),
        ("AGY_LLM_GATEWAY_API_KEY", api_key.to_string()),
        ("AGY_LLM_GATEWAY_WIRE_PROTOCOL", "openai".to_string()),
        ("AGY_LLM_GATEWAY_HEADERS", headers),
        ("AGY_LLM_GATEWAY_MODELS", models.join(",")),
    ]
}

fn home_dir() -> Option<PathBuf> {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .ok()
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

fn mcp_config_path(home: &Path) -> PathBuf {
    home.join(".gemini").join("config").join("mcp_config.json")
}

/// Machine-level admin settings, which outrank the environment in agy.
fn admin_settings_path() -> Option<PathBuf> {
    if cfg!(target_os = "macos") {
        Some(PathBuf::from("/Library/Application Support/Antigravity/admin_settings.json"))
    } else if cfg!(target_os = "linux") {
        Some(PathBuf::from("/etc/antigravity/admin_settings.json"))
    } else {
        std::env::var_os("ProgramData")
            .map(|dir| PathBuf::from(dir).join("Antigravity").join("admin_settings.json"))
    }
}

fn edgee_mcp_entry(mcp_url: &str, token: &str, launch_id: &str) -> Value {
    json!({
        "serverUrl": mcp_url,
        "headers": super::mcp::edgee_http_headers(token, launch_id),
    })
}

/// Sets (`Some`) or removes (`None`) the `edgee` server in an agy MCP config,
/// leaving every other key alone. Bails rather than clobbering a file agy would
/// refuse to load. Removal deletes a file that ends up empty.
fn set_edgee_server(path: &Path, entry: Option<Value>) -> Result<()> {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("Failed to read {}", path.display())),
    };
    let invalid = || {
        anyhow::anyhow!(
            "{} is not a valid agy MCP config (expected a JSON object with an `mcpServers` object).\nFix it, then launch agy again.",
            path.display()
        )
    };
    let mut root: Value = if content.trim().is_empty() {
        Value::Object(Map::new())
    } else {
        serde_json::from_str(&content).map_err(|_| invalid())?
    };
    let object = root.as_object_mut().ok_or_else(invalid)?;
    if !object.contains_key("mcpServers") {
        object.insert("mcpServers".into(), Value::Object(Map::new()));
    }
    let servers = object
        .get_mut("mcpServers")
        .and_then(Value::as_object_mut)
        .ok_or_else(invalid)?;

    match entry {
        Some(entry) => {
            servers.insert(MCP_SERVER_NAME.into(), entry);
        }
        None => {
            servers.remove(MCP_SERVER_NAME);
            if servers.is_empty() && object.len() == 1 {
                return match std::fs::remove_file(path) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                        Err(e).with_context(|| format!("Failed to remove {}", path.display()))
                    }
                    _ => Ok(()),
                };
            }
        }
    }

    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("Failed to create {}", dir.display()))?;
    }
    write_private(path, &format!("{}\n", serde_json::to_string_pretty(&root)?))
        .with_context(|| format!("Failed to write {}", path.display()))
}

/// The file holds a bearer token while a session runs, so a new one is
/// owner-only. An existing file keeps the mode the user gave it.
fn write_private(path: &Path, content: &str) -> std::io::Result<()> {
    use std::io::Write;

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)?.write_all(content.as_bytes())
}

pub async fn run(opts: Options, reroute: &super::reroute::Reroute) -> Result<()> {
    anyhow::ensure!(
        opts.args.first().map(String::as_str) != Some("acp"),
        "`agy acp` (Zed, JetBrains) rejects the OpenAI gateway protocol Edgee uses, so it cannot be routed yet. Run `edgee launch agy` for the terminal agent."
    );

    match std::process::Command::new(util::resolve_binary("agy"))
        .arg("--version")
        .output()
    {
        Ok(output) => {
            let text = String::from_utf8_lossy(&output.stdout);
            if let Some(version) = parse_version(&text) {
                anyhow::ensure!(
                    version >= MIN_VERSION,
                    "Antigravity CLI {}.{}.{} predates gateway mode. Upgrade to {}.{}.{} or newer, then launch agy again.",
                    version.0, version.1, version.2, MIN_VERSION.0, MIN_VERSION.1, MIN_VERSION.2,
                );
            }
        }
        Err(e) => anyhow::bail!("Cannot run `agy --version`: {e}"),
    }

    let mut creds = crate::config::read()?;

    // Step 1: ensure we are authenticated
    if creds.user_token.as_deref().unwrap_or("").is_empty() {
        crate::commands::auth::login::perform_login().await?;
    }

    // Step 1b: ensure an org is selected (handles partial state after aborted login)
    crate::commands::auth::login::ensure_org_selected().await?;

    // Step 2: ensure we have a live api_key for agy. Re-provisions if the
    // cached key was deleted in the console; re-runs onboarding for a fresh key.
    let reprovisioned = crate::commands::auth::login::ensure_valid_provider_key("antigravity")
        .await?
        .created;
    if reprovisioned {
        crate::commands::auth::login::ensure_onboarded("antigravity").await?;
    }
    creds = crate::config::read()?;

    // Step 3: the org's gateway URL and MCP gate come from one fetch.
    // `ensure_mcp_preference` may prompt and persist, so `creds` is re-read.
    let org = super::fetch_active_org(&creds).await;
    let gateway_url = super::gateway_base_url_with_org(org.as_ref());
    let mcp_disabled = super::mcp_injection_disabled_with_org(org.as_ref());
    if !mcp_disabled {
        crate::commands::auth::login::ensure_mcp_preference().await?;
        creds = crate::config::read()?;
    }
    let use_mcp = creds.enable_mcp.unwrap_or(false) && !mcp_disabled;

    let api_key = creds
        .antigravity
        .as_ref()
        .map(|p| p.api_key.clone())
        .context("No Antigravity key after onboarding")?;
    let session_id = reroute.create_session(&creds, "antigravity").await?;

    // Step 4: agy has no model discovery in gateway mode, so hand it the list.
    let (served, catalog) = tokio::join!(
        util::fetch_gateway_models(&gateway_url, &api_key),
        util::fetch_model_catalog(&creds),
    );
    let served = util::without_app_subscription_models(served, &catalog);
    let default_model = pick_default_model(std::env::var(MODEL_ENV_OVERRIDE).ok().as_deref(), &served);
    let models = model_list(&default_model, &served);

    let repo_origin = crate::git::detect_origin();
    let debug_headers = util::resolve_debug_log_keypair()?.map(|keypair| keypair.header_values());
    let headers = gateway_headers(
        &api_key,
        &session_id,
        repo_origin.as_deref(),
        debug_headers
            .as_ref()
            .map(|h| (h.pubkey.as_str(), h.salt.as_str())),
    );

    if let Some(path) = admin_settings_path().filter(|p| p.exists()) {
        eprintln!(
            "  {} found {}: agy applies admin settings over the environment, so Edgee routing may be overridden.",
            console::style("warning:").yellow(),
            path.display()
        );
    }

    let mut cmd = std::process::Command::new(util::resolve_binary("agy"));
    for (name, value) in gateway_env(&gateway_url, &api_key, headers, &models) {
        cmd.env(name, value);
    }
    cmd.env("EDGEE_SESSION_ID", &session_id);
    cmd.env("EDGEE_ORG_SLUG", creds.org_slug.as_deref().unwrap_or_default());
    cmd.env("EDGEE_CONSOLE_API_URL", crate::config::console_api_base_url());

    // Step 5: register Edgee's MCP tools for the run.
    let mut mcp_config: Option<PathBuf> = None;
    if use_mcp {
        let home = home_dir().context("Could not determine your home directory")?;
        let path = mcp_config_path(&home);
        let token = creds.user_token.as_deref().unwrap_or("");
        set_edgee_server(
            &path,
            Some(edgee_mcp_entry(&crate::config::mcp_base_url(), token, &session_id)),
        )?;
        mcp_config = Some(path);
    }

    cmd.args(&opts.args);
    let status = cmd.status();

    // Drop the token from disk before reporting anything. Best effort: the next
    // launch rewrites the entry anyway.
    if let Some(path) = mcp_config {
        let _ = set_edgee_server(&path, None);
    }

    let status = status.map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            anyhow::anyhow!(
                "Antigravity CLI is not installed. Install it with `curl -fsSL https://antigravity.google/cli/install.sh | bash`"
            )
        } else {
            anyhow::anyhow!(e)
        }
    })?;

    // No-ops when the gateway saw no traffic for this session.
    super::print_session_stats(&creds, &session_id, "Antigravity CLI").await;

    if let Some(code) = status.code() {
        std::process::exit(code);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn gateway_mode_needs_agy_1_2_15() {
        assert_eq!(parse_version("agy 1.5.18"), Some((1, 5, 18)));
        assert_eq!(parse_version("1.2.15\n"), Some((1, 2, 15)));
        assert!(parse_version("1.2.14").unwrap() < MIN_VERSION);
        assert!(parse_version("1.2.15").unwrap() >= MIN_VERSION);
        assert_eq!(parse_version("unknown"), None);
        assert_eq!(parse_version("1.2"), None);
    }

    #[test]
    fn default_model_prefers_override_then_default_then_gateway() {
        let served = strings(&["anthropic/claude-sonnet-5-5", "google/gemini-3.5-flash"]);
        assert_eq!(pick_default_model(Some("x/y"), &served), "x/y");
        assert_eq!(pick_default_model(Some("  "), &[]), DEFAULT_MODEL);
        assert_eq!(pick_default_model(None, &[]), DEFAULT_MODEL);
        assert_eq!(pick_default_model(None, &strings(&[DEFAULT_MODEL, "a/b"])), DEFAULT_MODEL);
        assert_eq!(pick_default_model(None, &served), "google/gemini-3.5-flash");
        assert_eq!(pick_default_model(None, &strings(&["a/b", "c/d"])), "a/b");
    }

    #[test]
    fn model_list_puts_the_default_first_without_duplicates() {
        let served = strings(&["a/b", "google/gemini-3-pro", "a/b", "c/d"]);
        assert_eq!(
            model_list("google/gemini-3-pro", &served),
            ["google/gemini-3-pro", "a/b", "c/d"]
        );
        assert_eq!(model_list("m", &[]), ["m"]);
    }

    #[test]
    fn headers_carry_session_repo_and_debug_keys() {
        let full = gateway_headers("k", "42999158-ae9f-5b44-8834-27675aacf427", Some("o/r"), Some(("pub", "salt")));
        assert_eq!(
            full,
            "x-edgee-api-key: k\nx-edgee-session-id: 42999158-ae9f-5b44-8834-27675aacf427\nx-edgee-repo: o/r\nx-edgee-debug-pubkey: pub\nx-edgee-debug-salt: salt"
        );
        let bare = gateway_headers("k", "s", None, None);
        assert_eq!(bare, "x-edgee-api-key: k\nx-edgee-session-id: s");
    }

    #[test]
    fn env_selects_the_openai_wire_and_trims_the_url() {
        let env = gateway_env("https://api.edgee.ai/", "key", "h: v".into(), &strings(&["a/b", "c/d"]));
        let get = |name: &str| env.iter().find(|(n, _)| *n == name).map(|(_, v)| v.as_str());
        assert_eq!(get("AGY_LLM_GATEWAY_URL"), Some("https://api.edgee.ai"));
        assert_eq!(get("AGY_LLM_GATEWAY_API_KEY"), Some("key"));
        assert_eq!(get("AGY_LLM_GATEWAY_WIRE_PROTOCOL"), Some("openai"));
        assert_eq!(get("AGY_LLM_GATEWAY_HEADERS"), Some("h: v"));
        assert_eq!(get("AGY_LLM_GATEWAY_MODELS"), Some("a/b,c/d"));
    }

    fn read_json(path: &Path) -> Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn mcp_entry_uses_server_url_and_launch_headers() {
        let entry = edgee_mcp_entry("https://mcp.test/mcp", "tok", "launch-1");
        assert_eq!(entry["serverUrl"], "https://mcp.test/mcp");
        assert_eq!(entry["headers"]["Authorization"], "Bearer tok");
        assert_eq!(entry["headers"]["X-Edgee-Launch-Id"], "launch-1");
        assert!(entry.get("url").is_none() && entry.get("type").is_none());
    }

    #[test]
    fn set_creates_the_file_and_remove_deletes_it_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = mcp_config_path(dir.path());

        set_edgee_server(&path, Some(json!({"serverUrl": "u"}))).unwrap();
        assert_eq!(read_json(&path)["mcpServers"]["edgee"]["serverUrl"], "u");

        set_edgee_server(&path, None).unwrap();
        assert!(!path.exists());
        set_edgee_server(&path, None).unwrap();
    }

    #[test]
    fn set_and_remove_preserve_other_servers_and_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp_config.json");
        std::fs::write(
            &path,
            r#"{"mcpServers":{"mine":{"command":"x"},"edgee":{"serverUrl":"old"}},"other":1}"#,
        )
        .unwrap();

        set_edgee_server(&path, Some(json!({"serverUrl": "new"}))).unwrap();
        let after_set = read_json(&path);
        assert_eq!(after_set["mcpServers"]["edgee"]["serverUrl"], "new");
        assert_eq!(after_set["mcpServers"]["mine"]["command"], "x");
        assert_eq!(after_set["other"], 1);

        set_edgee_server(&path, None).unwrap();
        let after_remove = read_json(&path);
        assert!(after_remove["mcpServers"].get("edgee").is_none());
        assert_eq!(after_remove["mcpServers"]["mine"]["command"], "x");
        assert_eq!(after_remove["other"], 1);
    }

    #[test]
    fn removing_the_last_server_keeps_a_file_with_other_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp_config.json");
        std::fs::write(&path, r#"{"mcpServers":{"edgee":{}},"other":1}"#).unwrap();

        set_edgee_server(&path, None).unwrap();

        assert_eq!(read_json(&path)["other"], 1);
    }

    #[test]
    fn invalid_configs_are_refused_and_left_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp_config.json");
        for original in ["{ not json", "[]", r#"{"mcpServers":[]}"#] {
            std::fs::write(&path, original).unwrap();
            assert!(set_edgee_server(&path, Some(json!({}))).is_err());
            assert!(set_edgee_server(&path, None).is_err());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_new_config_is_owner_only_and_an_existing_mode_is_kept() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let fresh = dir.path().join("fresh.json");
        set_edgee_server(&fresh, Some(json!({}))).unwrap();
        assert_eq!(std::fs::metadata(&fresh).unwrap().permissions().mode() & 0o777, 0o600);

        let shared = dir.path().join("shared.json");
        std::fs::write(&shared, "{}").unwrap();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o644)).unwrap();
        set_edgee_server(&shared, Some(json!({}))).unwrap();
        assert_eq!(std::fs::metadata(&shared).unwrap().permissions().mode() & 0o777, 0o644);
    }
}
