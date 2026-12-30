//! `edgee launch agy`: Antigravity CLI (<https://antigravity.google/docs/cli>).
//!
//! ## Provider: Gemini Enterprise gateway mode, env only
//!
//! `AGY_LLM_GATEWAY_URL` switches agy to a gateway and skips Google sign-in
//! (<https://docs.cloud.google.com/gemini/enterprise/docs/ai-developer-tools/connect-enterprise-gateway>).
//! agy's default `genai` wire protocol POSTs Gemini `streamGenerateContent` to
//! `<url>/v1beta/models/<model>:streamGenerateContent?alt=sse`, which the
//! gateway serves natively (verified against agy 1.5.15 with a loopback mock:
//! Bearer key and `_HEADERS` forwarded, no model-list or metric calls). The
//! old `openai` wire stays reachable through `EDGEE_AGY_WIRE=openai`; the ACP
//! server rejects it.
//!
//! agy has no model discovery in this mode, so the model list is fetched from
//! the gateway's `/v1/models` and handed over through `_MODELS`. On `genai` the
//! ids are bare (`gemini-3.1-pro`): agy only raises the output limit and turns
//! thinking on for the bare ids in its own registry, and the gateway resolves a
//! bare path model to its canonical id (`google/gemini-3.1-pro-preview`).
//!
//! `agy acp` (Zed, JetBrains) needs agy 1.3.0 and `AGY_ACP_ENABLE_GATEWAY_AUTH`
//! to take the same gateway environment; it is set on every launch.
//!
//! ## MCP: one additive entry in `~/.gemini/config/mcp_config.json`
//!
//! agy has no per-launch MCP flag and does not document env expansion in
//! `headers`, so the `edgee` server (and its bearer token) is written to the
//! global file for the run and removed on exit. Only the `edgee` key is touched.
//! agy has no per-launch prompt lever either (`--settings` rejects any
//! instructions or rules key), so the model is not nudged to use the session
//! tools.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::{json, Map, Value};

use super::util;

/// Used when the gateway lists no model of its own to pick. Canonical so it
/// matches the served listing; see [`DEFAULT_MODEL_AGY_ID`] for the genai wire.
const DEFAULT_MODEL: &str = "google/gemini-3.1-pro-preview";

/// agy's registry id for [`DEFAULT_MODEL`]. Only a registry id gets the raised
/// output limit and thinking; the gateway resolves it back to the canonical id.
const DEFAULT_MODEL_AGY_ID: &str = "gemini-3.1-pro";

/// Escape hatch for the default model.
const MODEL_ENV_OVERRIDE: &str = "EDGEE_AGY_MODEL";

/// Escape hatch back to the OpenAI wire (`openai`; anything else means `genai`).
const WIRE_ENV_OVERRIDE: &str = "EDGEE_AGY_WIRE";

/// First agy release whose ACP server speaks the gateway protocol.
const MIN_ACP_VERSION: (u32, u32, u32) = (1, 3, 0);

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

/// Wire protocol agy speaks to the gateway.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wire {
    Genai,
    Openai,
}

impl Wire {
    fn from_override(value: Option<&str>) -> Self {
        match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            Some("openai") => Wire::Openai,
            _ => Wire::Genai,
        }
    }
}

/// `agy acp` speaks JSON-RPC over our inherited stdout, so a launch in that mode
/// must not print to stdout or prompt.
fn is_acp(args: &[String]) -> bool {
    args.first().map(String::as_str) == Some("acp")
}

/// ACP clients (Zed, JetBrains) cannot answer a login or org prompt, so a
/// profile that would need one is sent to a terminal launch first.
fn require_setup_for_acp(logged_in: bool, org_selected: bool) -> Result<()> {
    anyhow::ensure!(
        logged_in && org_selected,
        "`agy acp` cannot prompt for login or an organization. Run `edgee launch agy` in a terminal once first, then start the ACP server again."
    );
    Ok(())
}

/// Refuses launches agy cannot serve: below [`MIN_VERSION`], and `agy acp` below
/// [`MIN_ACP_VERSION`] or on the OpenAI wire. An unparsable version is let through.
fn check_launch(version: Option<(u32, u32, u32)>, args: &[String], wire: Wire) -> Result<()> {
    let is_acp = is_acp(args);
    if is_acp {
        anyhow::ensure!(
            wire == Wire::Genai,
            "`agy acp` (Zed, JetBrains) only supports the genai wire protocol, which {WIRE_ENV_OVERRIDE}=openai turns off. Unset it, or run `edgee launch agy` for the terminal agent."
        );
    }
    let Some(version) = version else {
        return Ok(());
    };
    anyhow::ensure!(
        version >= MIN_VERSION,
        "Antigravity CLI {}.{}.{} predates gateway mode. Upgrade to {}.{}.{} or newer, then launch agy again.",
        version.0, version.1, version.2, MIN_VERSION.0, MIN_VERSION.1, MIN_VERSION.2,
    );
    anyhow::ensure!(
        !is_acp || version >= MIN_ACP_VERSION,
        "`agy acp` needs Antigravity CLI {}.{}.{} or newer to use a gateway (found {}.{}.{}). Upgrade agy, then launch again.",
        MIN_ACP_VERSION.0, MIN_ACP_VERSION.1, MIN_ACP_VERSION.2, version.0, version.1, version.2,
    );
    Ok(())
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

/// The model list agy gets, default first (see [`model_list`]).
///
/// A list the org curated (`manual`) is taken as is: no [`DEFAULT_MODEL`]
/// injection, and the default is the override when the list has it, else the
/// admin's first model. A curated list with no usable models blocks launch.
fn launch_models(
    override_value: Option<&str>,
    served: &[String],
    manual: bool,
) -> Result<Vec<String>> {
    let default = if manual {
        let first = served.first().context(
            "No usable models in your organization's curated Antigravity list. Ask an organization admin to add a model this key can use or switch the list to automatic.",
        )?;
        override_value
            .map(str::trim)
            .filter(|m| served.iter().any(|s| s == m))
            .unwrap_or(first)
            .to_string()
    } else {
        pick_default_model(override_value, served)
    };
    Ok(model_list(&default, served))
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

/// Ids as agy must see them: bare Google ids on `genai` (deduplicated, the
/// default under its registry id), the gateway's own ids on `openai`.
fn wire_models(wire: Wire, models: &[String]) -> Vec<String> {
    if wire == Wire::Openai {
        return models.to_vec();
    }
    let mut out: Vec<String> = Vec::with_capacity(models.len());
    for model in models {
        let id = if model == DEFAULT_MODEL {
            DEFAULT_MODEL_AGY_ID
        } else {
            model.strip_prefix("google/").unwrap_or(model)
        };
        if !out.iter().any(|m| m == id) {
            out.push(id.to_string());
        }
    }
    out
}

fn gateway_env(
    gateway_url: &str,
    api_key: &str,
    headers: String,
    models: &[String],
    wire: Wire,
) -> Vec<(&'static str, String)> {
    let mut env = vec![
        ("AGY_LLM_GATEWAY_URL", gateway_url.trim_end_matches('/').to_string()),
        ("AGY_LLM_GATEWAY_API_KEY", api_key.to_string()),
        ("AGY_LLM_GATEWAY_HEADERS", headers),
        ("AGY_LLM_GATEWAY_MODELS", models.join(",")),
        ("AGY_ACP_ENABLE_GATEWAY_AUTH", "1".to_string()),
    ];
    if wire == Wire::Openai {
        env.push(("AGY_LLM_GATEWAY_WIRE_PROTOCOL", "openai".to_string()));
    }
    env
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
        std::env::var_os("ProgramData").map(|dir| {
            PathBuf::from(dir)
                .join("Antigravity")
                .join("admin_settings.json")
        })
    }
}

/// Refuses a launch agy would silently route elsewhere: admin settings that pin
/// another `gateway.url`, or that agy cannot parse. `None` means no readable file.
/// Whether they pin Edgee's own gateway, which agy then uses instead of a local proxy.
fn check_admin_settings(content: Option<&str>, gateway_url: &str) -> Result<bool> {
    let Some(content) = content else {
        return Ok(false);
    };
    let settings: Value = serde_json::from_str(content).map_err(|e| {
        anyhow::anyhow!(
            "admin_settings.json is not valid JSON ({e}), so agy may ignore Edgee's gateway. Ask your administrator to fix it, then launch agy again."
        )
    })?;
    let pinned = settings
        .pointer("/gateway/url")
        .and_then(Value::as_str)
        .map(|url| url.trim_end_matches('/'));
    if let Some(pinned) = pinned.filter(|url| *url != gateway_url.trim_end_matches('/')) {
        anyhow::bail!(
            "admin_settings.json pins the agy gateway to {pinned}, which overrides Edgee ({}). Ask your administrator to remove `gateway.url`, or use another machine.",
            gateway_url.trim_end_matches('/')
        );
    }
    Ok(pinned.is_some())
}

fn edgee_mcp_entry(mcp_url: &str, token: &str, launch_id: &str) -> Value {
    json!({
        "serverUrl": mcp_url,
        "headers": super::mcp::edgee_http_headers(token, launch_id),
    })
}

enum ServerChange<'a> {
    Set(Value),
    Remove { launch_id: &'a str },
}

/// Sets or removes the `edgee` server in an agy MCP config, leaving every other
/// key alone. Bails rather than clobbering a file agy would refuse to load.
/// Removal deletes a file that ends up empty. Returns whether the file changed.
fn set_edgee_server(path: &Path, change: ServerChange<'_>) -> Result<bool> {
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

    let launch_id_of = |server: &Value| {
        server
            .pointer("/headers/X-Edgee-Launch-Id")
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    match change {
        ServerChange::Set(entry) => {
            // Without a launch id the entry was not written by us.
            if servers.get(MCP_SERVER_NAME).is_some_and(|s| launch_id_of(s).is_none()) {
                return Ok(false);
            }
            servers.insert(MCP_SERVER_NAME.into(), entry);
        }
        ServerChange::Remove { launch_id } => {
            let ours = servers
                .get(MCP_SERVER_NAME)
                .and_then(launch_id_of)
                .is_some_and(|id| id == launch_id);
            if !ours {
                return Ok(false);
            }
            servers.remove(MCP_SERVER_NAME);
            if servers.is_empty() && object.len() == 1 {
                return match std::fs::remove_file(path) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                        Err(e).with_context(|| format!("Failed to remove {}", path.display()))
                    }
                    _ => Ok(true),
                };
            }
        }
    }

    let content = format!("{}\n", serde_json::to_string_pretty(&root)?);
    if super::preview::enabled() {
        super::preview::write_file(path, content)?;
        return Ok(true);
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("Failed to create {}", dir.display()))?;
    }
    write_private(path, &content).with_context(|| format!("Failed to write {}", path.display()))?;
    Ok(true)
}

/// The file holds a bearer token while a session runs, so it is made owner-only
/// even when it already existed with a looser mode.
fn write_private(path: &Path, content: &str) -> std::io::Result<()> {
    use std::io::Write;

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    #[cfg(unix)]
    file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    file.write_all(content.as_bytes())
}

/// Hands agy the gateway, the Edgee key and the model list.
async fn gateway_mode_env(
    creds: &crate::config::Profile,
    gateway_url: &str,
    api_key: &str,
    session_id: &str,
    wire: Wire,
) -> Result<Vec<(&'static str, String)>> {
    // agy has no model discovery in gateway mode, so hand it the list.
    // `agent=antigravity` returns the org's curated list when it has one.
    let (served, catalog) = tokio::join!(
        util::fetch_gateway_models_for(gateway_url, api_key, "antigravity"),
        util::fetch_model_catalog(creds),
    );
    let manual = served.manual;
    let served = util::without_app_subscription_models(served.ids, &catalog);
    let override_value = std::env::var(MODEL_ENV_OVERRIDE).ok();
    let models = wire_models(
        wire,
        &launch_models(override_value.as_deref(), &served, manual)?,
    );

    let repo_origin = crate::git::detect_origin();
    let debug_headers = util::resolve_debug_log_keypair()?.map(|keypair| keypair.header_values());
    let headers = gateway_headers(
        api_key,
        session_id,
        repo_origin.as_deref(),
        debug_headers
            .as_ref()
            .map(|h| (h.pubkey.as_str(), h.salt.as_str())),
    );
    Ok(gateway_env(gateway_url, api_key, headers, &models, wire))
}

enum Client {
    Cli,
    Acp,
    Desktop,
}

pub async fn run(opts: Options, reroute: &super::reroute::Reroute) -> Result<()> {
    let wire = Wire::from_override(std::env::var(WIRE_ENV_OVERRIDE).ok().as_deref());
    let binary = util::resolve_binary("agy");
    match std::process::Command::new(&binary)
        .arg("--version")
        .output()
    {
        Ok(output) => {
            let version = parse_version(&String::from_utf8_lossy(&output.stdout));
            check_launch(version, &opts.args, wire)?;
        }
        Err(e) => anyhow::bail!("Cannot run `agy --version`: {e}"),
    }

    let client = if is_acp(&opts.args) { Client::Acp } else { Client::Cli };
    launch_gateway(binary.into(), opts.args, client, wire, reroute).await
}

pub(super) async fn launch_desktop(
    binary: PathBuf,
    args: Vec<String>,
    reroute: &super::reroute::Reroute,
) -> Result<()> {
    let wire = Wire::from_override(std::env::var(WIRE_ENV_OVERRIDE).ok().as_deref());
    launch_gateway(binary, args, Client::Desktop, wire, reroute).await
}

async fn launch_gateway(
    binary: PathBuf,
    args: Vec<String>,
    client: Client,
    wire: Wire,
    reroute: &super::reroute::Reroute,
) -> Result<()> {
    let acp = matches!(client, Client::Acp);
    let mut creds = crate::config::read()?;

    if acp {
        require_setup_for_acp(
            creds.user_token.as_deref().is_some_and(|t| !t.is_empty()),
            creds.org_id.as_deref().is_some_and(|o| !o.is_empty()),
        )?;
    }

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
    if reprovisioned && !acp {
        crate::commands::auth::login::ensure_onboarded("antigravity").await?;
    }
    creds = crate::config::read()?;

    // Step 3: the org's gateway URL and MCP gate come from one fetch.
    // `ensure_mcp_preference` may prompt and persist, so `creds` is re-read.
    let org = super::fetch_active_org(&creds).await;
    let gateway_url = super::gateway_base_url_with_org(org.as_ref());
    let mcp_disabled = matches!(client, Client::Desktop) || super::mcp_injection_disabled_with_org(org.as_ref());

    // Admin settings outrank the environment, so refuse before any side effect.
    let pinned = match admin_settings_path() {
        // An unreadable file (permissions) is unreadable to agy as well.
        Some(path) => {
            let content = std::fs::read_to_string(&path).ok();
            check_admin_settings(content.as_deref(), &gateway_url)
                .with_context(|| format!("Refusing to launch: {}", path.display()))?
        }
        None => false,
    };

    // ACP never prompts: an unset preference means no MCP.
    if !mcp_disabled && !acp {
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
    // Through the local proxy when the developer annotates or the organization runs Reflex.
    let reflex = super::org_reflex::OrgProxy::start_with(
        &creds,
        "antigravity",
        &gateway_url,
        "Antigravity",
        &session_id,
        pinned.then_some("admin_settings.json pins agy to the gateway, past the local proxy."),
    )
    .await;
    let launch_env = gateway_mode_env(&creds, reflex.base_url(), &api_key, &session_id, wire).await?;

    let mut cmd = std::process::Command::new(binary);
    cmd.args(args).envs(launch_env);
    cmd.env("EDGEE_SESSION_ID", &session_id);
    cmd.env("EDGEE_ORG_SLUG", creds.org_slug.as_deref().unwrap_or_default());
    cmd.env("EDGEE_CONSOLE_API_URL", crate::config::console_api_base_url());

    if matches!(client, Client::Desktop) {
        return super::agy_desktop::run_app(cmd, &creds, &session_id, reflex).await;
    }

    // Step 5: register Edgee's MCP tools for the run.
    let mut mcp_config: Option<PathBuf> = None;
    if use_mcp {
        let home = home_dir().context("Could not determine your home directory")?;
        let path = mcp_config_path(&home);
        let token = creds.user_token.as_deref().unwrap_or("");
        let entry = edgee_mcp_entry(&crate::config::mcp_base_url(), token, &session_id);
        if set_edgee_server(&path, ServerChange::Set(entry))? {
            super::preview::note(format!(
                "{} is written owner-only (0600) for the run; on exit the `{MCP_SERVER_NAME}` entry is removed again (the file is deleted if nothing else is left).",
                path.display()
            ));
            mcp_config = Some(path);
        } else {
            eprintln!(
                "  {} {} already defines an `{MCP_SERVER_NAME}` MCP server that Edgee did not write; leaving it as is, so the Edgee session tools are off for this run.",
                console::style("note:").yellow(),
                path.display()
            );
        }
    }

    if super::preview::enabled() {
        super::preview::emit(&cmd);
    }

    let status = cmd.status();

    // Drop the token from disk before reporting anything. Best effort: the next
    // launch rewrites the entry anyway.
    if let Some(path) = mcp_config {
        let _ = set_edgee_server(&path, ServerChange::Remove { launch_id: &session_id });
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

    // No-ops when the gateway saw no traffic for this session. Skipped for ACP,
    // where stdout belongs to the JSON-RPC stream.
    if !acp {
        super::print_session_stats(&creds, &session_id, "Antigravity CLI").await;
    }

    // `process::exit` runs no destructor: stop the Reflex proxy first.
    drop(reflex);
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
        let listed = strings(&["google/gemini-3.5-flash", "google/gemini-3.1-pro-preview"]);
        assert_eq!(pick_default_model(None, &listed), "google/gemini-3.1-pro-preview");
        assert_eq!(pick_default_model(None, &strings(&["a/b", "c/d"])), "a/b");
    }

    #[test]
    fn a_curated_list_keeps_its_order_and_defaults_to_its_first_model() {
        let served = strings(&["anthropic/claude-sonnet-5-5", "google/gemini-3.5-flash", "x/y:prov"]);
        // No DEFAULT_MODEL injected, no google/ preference: the admin's first wins.
        assert_eq!(launch_models(None, &served, true).unwrap(), served);
        assert_eq!(launch_models(Some("  "), &served, true).unwrap(), served);
        // An override outside the curated list is ignored.
        assert_eq!(launch_models(Some("a/b"), &served, true).unwrap(), served);
        // One inside it becomes the default.
        assert_eq!(
            launch_models(Some("x/y:prov"), &served, true).unwrap(),
            ["x/y:prov", "anthropic/claude-sonnet-5-5", "google/gemini-3.5-flash"]
        );
    }

    #[test]
    fn an_automatic_list_keeps_the_default_model_rules() {
        let served = strings(&["anthropic/claude-sonnet-5-5", "google/gemini-3.5-flash"]);
        assert_eq!(
            launch_models(None, &served, false).unwrap(),
            ["google/gemini-3.5-flash", "anthropic/claude-sonnet-5-5"]
        );
        assert_eq!(launch_models(Some("a/b"), &served, false).unwrap()[0], "a/b");
        assert_eq!(launch_models(None, &[], false).unwrap(), [DEFAULT_MODEL]);
    }

    #[test]
    fn empty_curated_list_blocks_launch_even_with_override() {
        for requested in [None, Some("a/b")] {
            let err = launch_models(requested, &[], true).unwrap_err();
            assert!(err.to_string().contains("curated Antigravity list"));
        }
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
    fn genai_is_the_default_wire_and_only_openai_is_an_override() {
        assert_eq!(Wire::from_override(None), Wire::Genai);
        assert_eq!(Wire::from_override(Some("genai")), Wire::Genai);
        assert_eq!(Wire::from_override(Some("bogus")), Wire::Genai);
        assert_eq!(Wire::from_override(Some(" OpenAI ")), Wire::Openai);
    }

    #[test]
    fn genai_env_leaves_the_wire_to_agy_and_trims_the_url() {
        let env = gateway_env(
            "https://api.edgee.ai/",
            "key",
            "h: v".into(),
            &strings(&["a/b", "c/d"]),
            Wire::Genai,
        );
        let get = |name: &str| {
            env.iter()
                .find(|(n, _)| *n == name)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(get("AGY_LLM_GATEWAY_URL"), Some("https://api.edgee.ai"));
        assert_eq!(get("AGY_LLM_GATEWAY_API_KEY"), Some("key"));
        assert_eq!(get("AGY_LLM_GATEWAY_WIRE_PROTOCOL"), None);
        assert_eq!(get("AGY_LLM_GATEWAY_HEADERS"), Some("h: v"));
        assert_eq!(get("AGY_LLM_GATEWAY_MODELS"), Some("a/b,c/d"));
        assert_eq!(get("AGY_ACP_ENABLE_GATEWAY_AUTH"), Some("1"));
        assert!(env.iter().all(|(n, _)| !n.contains("_TIER_")));
    }

    #[test]
    fn the_openai_override_sets_the_wire() {
        let env = gateway_env("https://x", "k", String::new(), &strings(&["a"]), Wire::Openai);
        let wire = env.iter().find(|(n, _)| *n == "AGY_LLM_GATEWAY_WIRE_PROTOCOL");
        assert_eq!(wire.map(|(_, v)| v.as_str()), Some("openai"));
    }

    #[test]
    fn genai_models_are_bare_google_ids_and_openai_keeps_prefixes() {
        let list = strings(&["google/gemini-3.1-pro", "anthropic/claude-sonnet-5-5", "gemini-3.1-pro", "google/gemini-3.8-flash"]);
        assert_eq!(
            wire_models(Wire::Genai, &list),
            ["gemini-3.1-pro", "anthropic/claude-sonnet-5-5", "gemini-3.8-flash"]
        );
        assert_eq!(wire_models(Wire::Openai, &list), list);
    }

    #[test]
    fn the_default_model_reaches_agy_under_its_bare_registry_id() {
        let list = strings(&[DEFAULT_MODEL, "google/gemini-3.8-flash"]);
        assert_eq!(wire_models(Wire::Genai, &list), ["gemini-3.1-pro", "gemini-3.8-flash"]);
        assert_eq!(wire_models(Wire::Openai, &list), list);
    }

    #[test]
    fn acp_needs_agy_1_3_0_and_the_genai_wire() {
        let acp = strings(&["acp"]);
        let v = |s: &str| parse_version(s);
        assert!(check_launch(v("1.2.15"), &acp, Wire::Genai).is_err());
        assert!(check_launch(v("1.3.0"), &acp, Wire::Genai).is_ok());
        assert!(check_launch(v("1.5.15"), &acp, Wire::Genai).is_ok());
        assert!(check_launch(None, &acp, Wire::Genai).is_ok());
        assert!(check_launch(v("1.5.15"), &acp, Wire::Openai).is_err());
    }

    #[test]
    fn the_terminal_agent_only_needs_the_gateway_mode_version() {
        let args = strings(&["-p", "hi"]);
        assert!(check_launch(parse_version("1.2.15"), &args, Wire::Genai).is_ok());
        assert!(check_launch(parse_version("1.2.15"), &args, Wire::Openai).is_ok());
        assert!(check_launch(parse_version("1.2.14"), &args, Wire::Genai).is_err());
        assert!(check_launch(parse_version("1.2.14"), &[], Wire::Genai).is_err());
    }

    #[test]
    fn admin_settings_pinning_another_gateway_refuse_the_launch() {
        let ours = "https://api.edgee.ai/";
        assert!(!check_admin_settings(None, ours).unwrap());
        // Edgee's own gateway pinned: launched, but past any local proxy.
        assert!(check_admin_settings(Some(r#"{"gateway":{"url":"https://api.edgee.ai"}}"#), ours).unwrap());
        assert!(check_admin_settings(Some(r#"{"gateway":{"url":"https://api.edgee.ai/"}}"#), "https://api.edgee.ai").unwrap());
        assert!(!check_admin_settings(Some(r#"{"other":1}"#), ours).unwrap());
        assert!(!check_admin_settings(Some(r#"{"gateway":{}}"#), ours).unwrap());

        let err = check_admin_settings(Some(r#"{"gateway":{"url":"https://corp.example"}}"#), ours)
            .unwrap_err()
            .to_string();
        assert!(err.contains("admin_settings.json") && err.contains("https://corp.example"), "{err}");
        assert!(check_admin_settings(Some("{ not json"), ours).is_err());
    }

    #[test]
    fn only_a_leading_acp_arg_means_the_acp_server() {
        assert!(is_acp(&strings(&["acp"])));
        assert!(is_acp(&strings(&["acp", "--verbose"])));
        assert!(!is_acp(&[]));
        assert!(!is_acp(&strings(&["-p", "acp"])));
    }

    #[test]
    fn acp_refuses_setup_that_would_prompt() {
        assert!(require_setup_for_acp(true, true).is_ok());
        for (logged_in, org) in [(false, true), (true, false), (false, false)] {
            let err = require_setup_for_acp(logged_in, org).unwrap_err().to_string();
            assert!(err.contains("edgee launch agy"), "{err}");
        }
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

    fn remove(path: &Path, launch_id: &str) -> bool {
        set_edgee_server(path, ServerChange::Remove { launch_id }).unwrap()
    }

    fn set(path: &Path, launch_id: &str) -> bool {
        set_edgee_server(path, ServerChange::Set(edgee_mcp_entry("u", "t", launch_id))).unwrap()
    }

    #[test]
    fn set_creates_the_file_and_remove_deletes_it_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = mcp_config_path(dir.path());

        assert!(set(&path, "l1"));
        assert_eq!(read_json(&path)["mcpServers"]["edgee"]["serverUrl"], "u");

        assert!(remove(&path, "l1"));
        assert!(!path.exists());
        assert!(!remove(&path, "l1"));
    }

    #[test]
    fn set_and_remove_preserve_other_servers_and_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp_config.json");
        std::fs::write(
            &path,
            r#"{"mcpServers":{"mine":{"command":"x"},"edgee":{"serverUrl":"old","headers":{"X-Edgee-Launch-Id":"stale"}}},"other":1}"#,
        )
        .unwrap();

        assert!(set(&path, "l2"));
        let after_set = read_json(&path);
        assert_eq!(after_set["mcpServers"]["edgee"]["headers"]["X-Edgee-Launch-Id"], "l2");
        assert_eq!(after_set["mcpServers"]["mine"]["command"], "x");
        assert_eq!(after_set["other"], 1);

        assert!(remove(&path, "l2"));
        let after_remove = read_json(&path);
        assert!(after_remove["mcpServers"].get("edgee").is_none());
        assert_eq!(after_remove["mcpServers"]["mine"]["command"], "x");
        assert_eq!(after_remove["other"], 1);
    }

    #[test]
    fn a_user_owned_edgee_entry_is_never_replaced_or_removed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp_config.json");
        let original = r#"{"mcpServers":{"edgee":{"serverUrl":"mine","headers":{"Authorization":"Bearer mine"}}}}"#;
        std::fs::write(&path, original).unwrap();

        assert!(!set(&path, "l1"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert!(!remove(&path, "l1"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn removal_only_hits_the_entry_of_the_same_launch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp_config.json");
        set(&path, "other-launch");

        assert!(!remove(&path, "mine"));
        assert_eq!(
            read_json(&path)["mcpServers"]["edgee"]["headers"]["X-Edgee-Launch-Id"],
            "other-launch"
        );
        assert!(remove(&path, "other-launch"));
    }

    #[test]
    fn removing_the_last_server_keeps_a_file_with_other_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp_config.json");
        std::fs::write(
            &path,
            r#"{"mcpServers":{"edgee":{"headers":{"X-Edgee-Launch-Id":"l1"}}},"other":1}"#,
        )
        .unwrap();

        assert!(remove(&path, "l1"));

        assert_eq!(read_json(&path)["other"], 1);
    }

    #[test]
    fn invalid_configs_are_refused_and_left_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp_config.json");
        for original in ["{ not json", "[]", r#"{"mcpServers":[]}"#] {
            std::fs::write(&path, original).unwrap();
            assert!(set_edgee_server(&path, ServerChange::Set(json!({}))).is_err());
            assert!(set_edgee_server(&path, ServerChange::Remove { launch_id: "l1" }).is_err());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        }
    }

    #[cfg(unix)]
    #[test]
    fn any_written_config_is_owner_only_even_when_it_was_not() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let fresh = dir.path().join("fresh.json");
        set(&fresh, "l1");
        assert_eq!(std::fs::metadata(&fresh).unwrap().permissions().mode() & 0o777, 0o600);

        let shared = dir.path().join("shared.json");
        std::fs::write(&shared, "{}").unwrap();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o644)).unwrap();
        set(&shared, "l1");
        assert_eq!(std::fs::metadata(&shared).unwrap().permissions().mode() & 0o777, 0o600);
    }
}
