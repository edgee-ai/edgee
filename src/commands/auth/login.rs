use std::io::IsTerminal;

use anyhow::{Context, Result};
use console::style;
use dialoguer::{theme::ColorfulTheme, Confirm};
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::commands::launch::preview;

#[derive(Debug, clap::Parser)]
pub struct Options {
    /// Authenticate with a code from any browser, without a localhost callback.
    #[arg(long)]
    pub device: bool,
    /// Run without interactive prompts: open the browser immediately and
    /// auto-select the organization when the account has exactly one. Intended
    /// for GUI front-ends that can't answer TTY prompts.
    #[arg(long)]
    pub non_interactive: bool,
    /// Organization (id or slug) to select when the account has more than one.
    /// Implies non-interactive selection.
    #[arg(long)]
    pub org: Option<String>,
    /// Emit the login result as JSON on stdout (implies non-interactive).
    #[arg(long)]
    pub json: bool,
}

/// Machine-readable result of a non-interactive login. Consumed by GUI
/// front-ends (e.g. the macOS menubar app).
#[derive(Serialize)]
pub struct LoginOutcome {
    pub logged_in: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub org_slug: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub org_id: Option<String>,
    /// True when the account has multiple orgs and none was chosen yet: the
    /// token is stored, but the caller must re-run with `--org <id|slug>`.
    pub needs_org_selection: bool,
    /// Available orgs to choose from (only populated when `needs_org_selection`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub organizations: Vec<OrgBrief>,
}

#[derive(Serialize)]
pub struct OrgBrief {
    pub id: String,
    pub slug: String,
    pub name: String,
}

/// Whether to take the headless, prompt-free path. Any of the flags selects it, and so
/// does a missing terminal: dialoguer fails with "not a terminal" when it cannot draw
/// its prompts (SSH without a PTY, CI, containers).
fn wants_headless(opts: &Options, tty: bool) -> bool {
    opts.json || opts.non_interactive || opts.org.is_some() || !tty
}

pub async fn run(opts: Options) -> Result<()> {
    // dialoguer draws on stderr and reads keys from stdin, so both must be terminals.
    let tty = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    if wants_headless(&opts, tty) {
        let outcome = perform_login_noninteractive_with_device(opts.org.as_deref(), opts.device).await?;
        if opts.json {
            println!("{}", serde_json::to_string_pretty(&outcome)?);
        } else if outcome.needs_org_selection {
            eprintln!(
                "Logged in. Multiple organizations found — re-run with `--org <id|slug>`."
            );
        } else if let Some(email) = &outcome.email {
            eprintln!("Logged in as {email}");
        }
        return Ok(());
    }

    let email = perform_login_with_device(opts.device).await?;
    let profile = crate::config::active_profile_name();

    println!();
    let line = if profile == "default" {
        format!("Logged in as {email}")
    } else {
        format!("Logged in as {email} (profile: {profile})")
    };
    println!("  {}", style(line).bold());
    println!();
    Ok(())
}

/// Headless login: browser auth without prompts, storing the token immediately
/// and selecting the org by preference / auto-selecting a sole org. When the
/// account has several orgs and none is specified, the token is still stored and
/// the returned outcome reports `needs_org_selection` with the candidates.
pub async fn perform_login_noninteractive(org_pref: Option<&str>) -> Result<LoginOutcome> {
    perform_login_noninteractive_with_device(org_pref, false).await
}

async fn perform_login_noninteractive_with_device(org_pref: Option<&str>, device: bool) -> Result<LoginOutcome> {
    let mut creds = crate::config::Credentials::default();

    if let Ok(v) = std::env::var("EDGEE_CONSOLE_URL") {
        creds.console_url = Some(v);
    }
    if let Ok(v) = std::env::var("EDGEE_CONSOLE_API_URL") {
        creds.console_api_url = Some(v);
    }
    if let Ok(v) = std::env::var("EDGEE_API_URL") {
        creds.gateway_url = Some(v);
    }
    if let Ok(v) = std::env::var("EDGEE_MCP_URL") {
        creds.mcp_url = Some(v);
    }

    let (user_token, email, user_id) = browser_auth(false, device).await?;

    // Store the token before org selection so it survives a later failure.
    creds.user_token = Some(user_token.clone());
    creds.email = email.clone();
    creds.user_id = user_id;
    crate::config::write(&creds)?;

    let client = crate::api::ApiClient::new(&user_token)?;
    let orgs = client.list_organizations().await?;
    if orgs.is_empty() {
        anyhow::bail!(
            "No organizations found. Please create one at {} first.",
            crate::config::console_base_url()
        );
    }

    let selected: Option<(String, String)> = if let Some(pref) = org_pref {
        let org = orgs
            .iter()
            .find(|o| o.id == pref || o.slug == pref)
            .ok_or_else(|| anyhow::anyhow!("Organization '{pref}' not found"))?;
        Some((org.id.clone(), org.slug.clone()))
    } else if orgs.len() == 1 {
        Some((orgs[0].id.clone(), orgs[0].slug.clone()))
    } else {
        None
    };

    match selected {
        Some((org_id, org_slug)) => {
            creds.org_slug = Some(org_slug.clone());
            creds.org_id = Some(org_id.clone());
            crate::config::write(&creds)?;
            Ok(LoginOutcome {
                logged_in: true,
                email,
                org_slug: Some(org_slug),
                org_id: Some(org_id),
                needs_org_selection: false,
                organizations: Vec::new(),
            })
        }
        None => Ok(LoginOutcome {
            logged_in: true,
            email,
            org_slug: None,
            org_id: None,
            needs_org_selection: true,
            organizations: orgs
                .iter()
                .map(|o| OrgBrief {
                    id: o.id.clone(),
                    slug: o.slug.clone(),
                    name: o.name.clone(),
                })
                .collect(),
        }),
    }
}

pub async fn perform_login() -> Result<String> {
    if preview::enabled() {
        anyhow::bail!("Not logged in. Run `edgee auth login` first, then print the config again.");
    }
    perform_login_with_device(false).await
}

async fn perform_login_with_device(device: bool) -> Result<String> {
    // Authenticate via browser — do NOT clear credentials before we have a new token,
    // so an aborted re-login doesn't wipe an existing valid token.
    let mut creds = crate::config::Credentials::default();

    // Persist env-var URL overrides into the profile so they survive future invocations.
    if let Ok(v) = std::env::var("EDGEE_CONSOLE_URL") { creds.console_url = Some(v); }
    if let Ok(v) = std::env::var("EDGEE_CONSOLE_API_URL") { creds.console_api_url = Some(v); }
    if let Ok(v) = std::env::var("EDGEE_API_URL") { creds.gateway_url = Some(v); }
    if let Ok(v) = std::env::var("EDGEE_MCP_URL") { creds.mcp_url = Some(v); }

    let (user_token, email, user_id) = {
        let (token, email, user_id) = browser_auth(true, device).await?;
        println!();
        println!("  {}", style("Authenticated!").green().bold());
        (token, email, user_id)
    };

    // Store new credentials immediately so the token is not lost if the user aborts org selection
    creds.user_token = Some(user_token.clone());
    creds.email = email.clone();
    creds.user_id = user_id.clone();
    crate::config::write(&creds)?;

    // --- Select organization ---
    let client = crate::api::ApiClient::new(&user_token)?;
    let orgs = client.list_organizations().await?;

    if orgs.is_empty() {
        anyhow::bail!("No organizations found. Please create one at {} first.", crate::config::console_base_url());
    }

    let (org_id, org_slug) = if orgs.len() == 1 {
        let org = &orgs[0];
        println!(
            "  {} {}",
            style("Organization:").dim(),
            style(&org.name).bold()
        );
        (org.id.clone(), org.slug.clone())
    } else {
        use dialoguer::Select;
        let items: Vec<String> = orgs.iter().map(|o| o.name.clone()).collect();
        let selection = Select::with_theme(&ColorfulTheme::default())
            .with_prompt("Select organization")
            .items(&items)
            .default(0)
            .interact()?;
        let org = &orgs[selection];
        (org.id.clone(), org.slug.clone())
    };

    // --- Store credentials ---
    creds.user_token = Some(user_token);
    creds.email = email.clone();
    creds.user_id = user_id;
    creds.org_slug = Some(org_slug);
    creds.org_id = Some(org_id);
    crate::config::write(&creds)?;

    Ok(email
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "(unknown)".to_string()))
}

/// Ensures an organization is selected. If the user already has a token but no org,
/// prompts for selection without re-doing browser auth.
pub async fn ensure_org_selected() -> Result<()> {
    let mut creds = crate::config::read()?;

    if creds.org_id.as_deref().filter(|s| !s.is_empty()).is_some() {
        return Ok(());
    }
    if preview::enabled() {
        anyhow::bail!("No organization selected. Run `edgee auth login` first, then print the config again.");
    }

    let user_token = creds.user_token.as_deref().filter(|t| !t.is_empty())
        .ok_or_else(|| anyhow::anyhow!("Not authenticated. Run `edgee auth login` first."))?
        .to_string();

    let client = crate::api::ApiClient::new(&user_token)?;
    let orgs = client.list_organizations().await?;

    if orgs.is_empty() {
        anyhow::bail!("No organizations found. Please create one at {} first.", crate::config::console_base_url());
    }

    let (org_id, org_slug) = if orgs.len() == 1 {
        let org = &orgs[0];
        println!(
            "  {} {}",
            style("Organization:").dim(),
            style(&org.name).bold()
        );
        (org.id.clone(), org.slug.clone())
    } else {
        use dialoguer::Select;
        let items: Vec<String> = orgs.iter().map(|o| o.name.clone()).collect();
        let selection = Select::with_theme(&ColorfulTheme::default())
            .with_prompt("Select organization")
            .items(&items)
            .default(0)
            .interact()?;
        let org = &orgs[selection];
        (org.id.clone(), org.slug.clone())
    };

    creds.org_slug = Some(org_slug);
    creds.org_id = Some(org_id);
    crate::config::write(&creds)?;

    Ok(())
}

/// Ensures the user has chosen whether to enable Edgee MCP integration.
/// If the preference is not yet set, prompts the user interactively.
pub async fn ensure_mcp_preference() -> Result<()> {
    let mut creds = crate::config::read()?;
    if creds.enable_mcp.is_some() {
        return Ok(());
    }
    if preview::enabled() {
        preview::note("The Edgee MCP integration is not set up yet: the first launch asks whether to turn it on. Shown here as off.");
        return Ok(());
    }

    println!();
    println!("  {}", style("Edgee MCP Integration").bold());
    println!(
        "{}",
        style(
            r#"  This gives the model access to the Edgee MCP server, enabling:
    - Automatic GitHub repo detection
    - Session naming for easier tracking
    - PR tracking linked to your sessions

  You can change this later in your profile config.
"#
        )
        .dim()
    );

    let confirmed = Confirm::with_theme(&ColorfulTheme::default())
        .with_prompt("Enable Edgee MCP integration?")
        .default(true)
        .interact()?;

    creds.enable_mcp = Some(confirmed);
    crate::config::write(&creds)?;
    Ok(())
}

/// First-run onboarding: let the user pick which compression techniques to enable
/// on this agent's key.
///
/// Only meaningful for a freshly minted key — callers gate this on the
/// re-provision signal from [`ensure_valid_provider_key`], so each agent
/// (claude/codex/opencode) prompts when its key is first created or recreated.
/// Best-effort: any API/IO error is reported but never blocks launching the
/// coding agent.
pub async fn ensure_onboarded(provider: &str) -> Result<()> {
    if preview::enabled() {
        return Ok(());
    }
    let creds = crate::config::read()?;

    // Bail out quietly if the prerequisites aren't in place — onboarding is a
    // convenience step and must never block the launch it runs ahead of.
    let has_auth = creds.user_token.as_deref().is_some_and(|t| !t.is_empty())
        && creds.org_id.as_deref().is_some_and(|o| !o.is_empty());
    if !has_auth {
        return Ok(());
    }

    // Run the same compression wizard as `edgee settings`, with a
    // first-run welcome banner. Keep failures non-fatal so launch proceeds.
    if let Err(e) = crate::commands::settings::agent::configure(provider, true).await {
        eprintln!(
            "  {} {}",
            style("Could not configure Edgee settings:").yellow(),
            style(e).dim()
        );
    }

    Ok(())
}

/// Display name for a provider, used in onboarding copy.
pub fn agent_label(provider: &str) -> &'static str {
    match provider {
        "claude" => "Claude Code",
        "claude_desktop" => "Claude Desktop",
        "codebuddy" => "CodeBuddy",
        "codex" => "Codex",
        "codex_desktop" => "Codex Desktop",
        "opencode" => "OpenCode",
        "crush" => "Crush",
        "pi" => "Pi",
        "deepseek" => "DeepSeek Harness",
        "kimi" => "Kimi Code",
        "kilo" => "Kilo Code",
        "antigravity" => "Antigravity",
        "copilot" => "GitHub Copilot",
        "cursor" => "Cursor",
        _ => "your agent",
    }
}

/// Whether a key's expiry has passed. The server's zero-value sentinel for
/// "no expiry" (year 1, `0001-01-01T00:00:00Z`) is not a real expiration.
pub(crate) fn key_is_expired(expires_at: time::OffsetDateTime) -> bool {
    expires_at.year() > 1 && expires_at <= time::OffsetDateTime::now_utc()
}

/// Result of [`ensure_valid_provider_key`]: whether the key was (re)created this
/// call, plus the compression settings already fetched while validating it.
/// Exposing `compression` here lets callers that need it (e.g. checking
/// `tool_surface_reduction` before launching an agent) reuse the same
/// `get_key_by_id` response instead of issuing a second, identical request.
pub struct ProviderKeyStatus {
    pub created: bool,
    pub compression: Option<crate::api::Compression>,
}

/// Ensures the active profile holds an API key that still exists server-side
/// and has not expired, re-provisioning it if the cached key was deleted or
/// expired in the console.
///
/// Returns [`ProviderKeyStatus`]: `created` is `true` when a fresh key was
/// minted this launch — either because the cache was empty (first run for
/// this agent) or because the cached key is gone or expired — so callers can
/// (re-)run first-run onboarding. `compression` carries the key's current
/// server-side compression settings whenever they were fetched as part of
/// this call (`None` when the key was validated purely from cache, or the
/// server was unreachable). A cached key is validated by id; only a
/// definitive not-found or expiry triggers re-provisioning. Transient errors
/// keep the existing key so a network blip never wipes a valid setup.
///
/// A rejected login (HTTP 401) is not transient. The agent's LLM traffic rides
/// the cached key and would keep working, but the stored user token also
/// authenticates the session MCP server the launch wires into the agent, so a
/// dead token silently drops session names, repo/PR attribution and session
/// reroutes. Every launch target funnels through here, which makes it the place
/// to catch that: re-login in a terminal, warn without one (see
/// [`expired_login_action`]).
pub async fn ensure_valid_provider_key(provider: &str) -> Result<ProviderKeyStatus> {
    if preview::enabled() {
        return preview_provider_key(provider).await;
    }
    let err = match check_provider_key(provider).await {
        Err(err) if crate::api::is_auth_expired(&err) => err,
        other => return other,
    };

    // dialoguer and the browser flow need both ends of a terminal.
    let tty = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    let has_cached_key = crate::config::read()?
        .provider(provider)
        .is_some_and(|c| !c.api_key.is_empty());

    match expired_login_action(tty, has_cached_key) {
        ExpiredLoginAction::Relogin => {
            println!();
            println!(
                "  {}",
                style("Your Edgee login has expired. Log in again to continue.").yellow()
            );
            refresh_expired_login().await?;
            check_provider_key(provider).await
        }
        ExpiredLoginAction::KeepCachedKey => {
            eprintln!(
                "{} your Edgee login has expired. Requests still go through, but session \
                 names, repo and PR attribution, and session reroutes are off until you run \
                 `edgee auth login`.",
                style("warning:").yellow().bold()
            );
            Ok(ProviderKeyStatus {
                created: false,
                compression: None,
            })
        }
        ExpiredLoginAction::Fail => Err(err),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ExpiredLoginAction {
    /// Run the browser login, then validate again.
    Relogin,
    /// No terminal to log in from: launch on the cached key and say what is off.
    KeepCachedKey,
    /// No terminal and no key to fall back on: surface the 401.
    Fail,
}

/// What a launch does once the console has rejected the stored user token.
/// Without a terminal (desktop relay, scripted runs) a login prompt would hang
/// or fail, so a launch that still has a cached key proceeds rather than
/// breaking requests that would otherwise work.
fn expired_login_action(tty: bool, has_cached_key: bool) -> ExpiredLoginAction {
    match (tty, has_cached_key) {
        (true, _) => ExpiredLoginAction::Relogin,
        (false, true) => ExpiredLoginAction::KeepCachedKey,
        (false, false) => ExpiredLoginAction::Fail,
    }
}

/// Re-authenticates after the console rejected the stored token, replacing
/// only the token. Unlike [`perform_login`], which starts the profile over,
/// this keeps the selected org, cached agent keys and connection choices, so
/// the launch carries on where it was. Only the same account may refresh in
/// place: another account must not inherit this profile's org and keys.
async fn refresh_expired_login() -> Result<()> {
    let (user_token, email, user_id) = browser_auth(true, false).await?;
    let mut creds = crate::config::read()?;
    if !same_account(&creds, user_id.as_deref(), email.as_deref()) {
        anyhow::bail!(
            "You logged in with a different account than this profile uses. \
             Run `edgee auth login` to switch accounts."
        );
    }
    creds.user_token = Some(user_token);
    if email.is_some() {
        creds.email = email;
    }
    if user_id.is_some() {
        creds.user_id = user_id;
    }
    crate::config::write(&creds)?;
    println!("  {}", style("Authenticated!").green().bold());
    Ok(())
}

/// Whether a fresh login belongs to the account stored in `creds`. Compares
/// user ids, else emails; a profile that recorded neither cannot be checked
/// and is accepted.
fn same_account(creds: &crate::config::Credentials, user_id: Option<&str>, email: Option<&str>) -> bool {
    let known = |v: &Option<String>| v.as_deref().filter(|s| !s.is_empty()).map(str::to_owned);
    match (known(&creds.user_id), user_id, known(&creds.email), email) {
        (Some(stored), Some(fresh), _, _) => stored == fresh,
        (_, _, Some(stored), Some(fresh)) => stored.eq_ignore_ascii_case(fresh),
        _ => true,
    }
}

async fn check_provider_key(provider: &str) -> Result<ProviderKeyStatus> {
    // Reject an unknown provider up front — otherwise a bad key falls through to
    // `fetch_provider_key`, which hits the server before failing on store.
    coding_assistant_name(provider)?;

    let creds = crate::config::read()?;

    let cached = creds.provider(provider);
    let cached_key_present = cached.is_some_and(|c| !c.api_key.is_empty());
    let cached_key_id = cached.and_then(|c| c.api_key_id.clone());

    // No usable cached key → mint one (first run for this agent).
    if !cached_key_present {
        let key_item = fetch_provider_key(provider).await?;
        return Ok(ProviderKeyStatus {
            created: key_item.created,
            compression: key_item.compression,
        });
    }

    // Validate the cached key still exists. Without a key id (older configs) we
    // can't check, so we trust the cache rather than risk wiping a live key.
    let (Some(token), Some(org_id), Some(key_id)) = (
        creds.user_token.as_deref().filter(|t| !t.is_empty()),
        creds.org_id.as_deref().filter(|o| !o.is_empty()),
        cached_key_id.as_deref(),
    ) else {
        return Ok(ProviderKeyStatus {
            created: false,
            compression: None,
        });
    };

    let client = crate::api::ApiClient::new(token)?;
    match client.get_key_by_id(org_id, key_id).await {
        // Key was deleted in the console → re-provision and signal the caller to
        // re-run onboarding for the fresh key.
        Ok(None) => {
            let key_item = fetch_provider_key(provider).await?;
            Ok(ProviderKeyStatus {
                created: key_item.created,
                compression: key_item.compression,
            })
        }
        // Key still exists but has expired → same re-provisioning path as deletion.
        Ok(Some(key_item)) if key_is_expired(key_item.expires_at) => {
            let key_item = fetch_provider_key(provider).await?;
            Ok(ProviderKeyStatus {
                created: key_item.created,
                compression: key_item.compression,
            })
        }
        // Key still exists and is valid → keep the cached key, surface its
        // current compression settings from this same request.
        Ok(Some(key_item)) => Ok(ProviderKeyStatus {
            created: false,
            compression: key_item.compression,
        }),
        // Login rejected → the caller decides how to recover.
        Err(err) if crate::api::is_auth_expired(&err) => Err(err),
        // Server was unreachable → keep the cached key; compression unknown.
        Err(_) => Ok(ProviderKeyStatus {
            created: false,
            compression: None,
        }),
    }
}

/// Gets-or-creates the provider key and returns the full key item, so callers
/// can read the key's current server-side compression settings.
/// Ensures the key exists and persists it into the active profile as a side effect.
/// Read-only stand-in for [`ensure_valid_provider_key`] under
/// `edgee print-config`: uses the cached key as is, never mints one.
async fn preview_provider_key(provider: &str) -> Result<ProviderKeyStatus> {
    coding_assistant_name(provider)?;
    let creds = crate::config::read()?;
    if !creds.provider_configured(provider) {
        anyhow::bail!(
            "No {} key yet. Launch it through Edgee once to create the key, then print the config again.",
            agent_label(provider)
        );
    }
    let compression = match (
        creds.user_token.as_deref().filter(|t| !t.is_empty()),
        creds.org_id.as_deref().filter(|o| !o.is_empty()),
        creds.provider(provider).and_then(|p| p.api_key_id.as_deref()),
    ) {
        (Some(token), Some(org_id), Some(key_id)) => crate::api::ApiClient::new(token)?
            .get_key_by_id(org_id, key_id)
            .await
            .ok()
            .flatten()
            .and_then(|key| key.compression),
        _ => None,
    };
    Ok(ProviderKeyStatus {
        created: false,
        compression,
    })
}

pub async fn fetch_provider_key(provider: &str) -> Result<crate::api::ApiKeyItem> {
    if preview::enabled() {
        anyhow::bail!(
            "No {} key yet. Launch it through Edgee once to create the key, then print the config again.",
            agent_label(provider)
        );
    }
    let mut creds = crate::config::read()?;

    let user_token = creds.user_token.as_deref().filter(|t| !t.is_empty())
        .ok_or_else(|| anyhow::anyhow!("Not authenticated. Run `edgee auth login` first."))?;
    let org_id = creds.org_id.as_deref().filter(|t| !t.is_empty())
        .ok_or_else(|| anyhow::anyhow!("No organization selected. Run `edgee auth login` first."))?;

    let assistant_name = coding_assistant_name(provider)?;

    let client = crate::api::ApiClient::new(user_token)?;
    let key_item = client.get_or_create_key(org_id, assistant_name).await
        .context(format!("Failed to get or create {} API key", assistant_name))?;
    let api_key = key_item.key.clone()
        .ok_or_else(|| anyhow::anyhow!("API key response did not include a key value"))?;

    let provider_config = crate::config::ProviderConfig {
        api_key,
        api_key_id: Some(key_item.id.clone()),
        connection: None,
    };
    provider_config_mut(&mut creds, provider)?.replace(provider_config);
    crate::config::write(&creds)?;

    Ok(key_item)
}

pub(crate) fn coding_assistant_name(provider: &str) -> Result<&'static str> {
    match provider {
        "claude" => Ok("claude_code"),
        "claude_desktop" => Ok("claude_desktop"),
        "codebuddy" => Ok("codebuddy"),
        "codex" => Ok("codex"),
        "codex_desktop" => Ok("codex_desktop"),
        "opencode" => Ok("opencode"),
        "crush" => Ok("crush"),
        "pi" => Ok("pi"),
        "deepseek" => Ok("deepseek"),
        "kimi" => Ok("kimi"),
        "kilo" => Ok("kilo"),
        "antigravity" => Ok("antigravity"),
        "copilot" => Ok("copilot"),
        "cursor" => Ok("cursor"),
        _ => anyhow::bail!("Unsupported provider `{provider}`"),
    }
}

pub(in crate::commands) fn provider_config_mut<'a>(
    creds: &'a mut crate::config::Credentials,
    provider: &str,
) -> Result<&'a mut Option<crate::config::ProviderConfig>> {
    match provider {
        "claude" => Ok(&mut creds.claude),
        "claude_desktop" => Ok(&mut creds.claude_desktop),
        "codebuddy" => Ok(&mut creds.codebuddy),
        "codex" => Ok(&mut creds.codex),
        "codex_desktop" => Ok(&mut creds.codex_desktop),
        "opencode" => Ok(&mut creds.opencode),
        "crush" => Ok(&mut creds.crush),
        "pi" => Ok(&mut creds.pi),
        "deepseek" => Ok(&mut creds.deepseek),
        "kimi" => Ok(&mut creds.kimi),
        "kilo" => Ok(&mut creds.kilo),
        "antigravity" => Ok(&mut creds.antigravity),
        "copilot" => Ok(&mut creds.copilot),
        "cursor" => Ok(&mut creds.cursor),
        _ => anyhow::bail!("Unsupported provider `{provider}`"),
    }
}

async fn browser_auth(interactive: bool, device: bool) -> Result<(String, Option<String>, Option<String>)> {
    if device || std::env::var_os("SSH_CONNECTION").is_some() || std::env::var_os("SSH_TTY").is_some() {
        return super::device::authenticate().await;
    }
    if interactive {
        println!();
        println!(
            "  {} {}",
            style("Login required.").bold(),
            style("Sign in to connect your Edgee account to the CLI.").dim()
        );
        println!(
            "  {}",
            style("Once you sign in or create an account, you'll get access to usage analytics,")
                .dim()
        );
        println!(
            "  {}",
            style("token consumption insights, and session history for your Claude Code usage.")
                .dim()
        );
        println!();
        println!(
            "  {}",
            style("Your Edgee API key will be automatically created and saved in the CLI.").dim()
        );
        println!();

        let selection = dialoguer::Select::with_theme(&ColorfulTheme::default())
            .with_prompt("How would you like to sign in?")
            .items([
                "Open a browser on this machine",
                "Use a browser on another device",
            ])
            .default(0)
            .interact_opt()?;

        match selection {
            Some(0) => {}
            Some(_) => return super::device::authenticate().await,
            None => anyhow::bail!("Login cancelled."),
        }
    }

    // Only the local-browser flow needs a loopback listener.
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();

    let callback = format!("http://127.0.0.1:{port}");
    let url = format!(
        "{}/authorize/oauth/apikey?callback={}&name=Edgee+CLI",
        crate::config::console_base_url(),
        percent_encode(&callback),
    );

    if interactive {
        println!();
        println!("  {}", style("If the browser does not open, visit:").dim());
        println!("  {}", style(&url).cyan().underlined());
        println!();
    } else {
        // Headless: no prompt, and progress goes to stderr so stdout stays clean
        // for a machine-readable (`--json`) result.
        eprintln!("Opening browser for Edgee login…");
        eprintln!("If it does not open, visit: {url}");
    }

    if let Err(e) = open::that(&url) {
        eprintln!("Could not open browser automatically: {e}");
    }

    if interactive {
        println!("  {}", style("Waiting for authentication…").dim());
    }
    // Interactive logins wait indefinitely — signup/email-verification can take a
    // while. Headless callers (`--non-interactive`) get a bound instead, so an
    // abandoned browser flow (tab closed, no callback) can't hang a front-end.
    let (mut stream, _) = if interactive {
        listener.accept().await?
    } else {
        match tokio::time::timeout(std::time::Duration::from_secs(300), listener.accept()).await {
            Ok(result) => result?,
            Err(_) => anyhow::bail!(
                "Timed out waiting for the login callback (5 min). Re-run `edgee auth login`."
            ),
        }
    };

    let mut buf = vec![0u8; 4096];
    let n = stream.read(&mut buf).await?;
    let request = String::from_utf8_lossy(&buf[..n]);

    let user_token = extract_param(&request, "api_key")
        .ok_or_else(|| anyhow::anyhow!("No api_key found in callback URL"))?;
    let email = extract_param(&request, "email");
    let user_id = extract_param(&request, "user_id");

    let html = r##"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>Edgee — Authenticated</title>
<style>
*,*::before,*::after{box-sizing:border-box;margin:0;padding:0}
body{background:#1a1622;color:hsl(209,20%,95%);font-family:system-ui,-apple-system,sans-serif;min-height:100vh;display:flex;align-items:center;justify-content:center}
.card{text-align:center;max-width:420px;padding:48px 40px}
.logo{margin-bottom:28px;display:inline-block}
.accent{height:3px;width:48px;background:linear-gradient(90deg,#9400D3 0%,#3D2EB3 100%);margin:20px auto 24px;border-radius:2px}
h1{font-family:Georgia,'Times New Roman',serif;font-size:2rem;font-weight:600;letter-spacing:-0.02em;color:hsl(209,20%,95%)}
p{color:hsl(209,15%,60%);font-size:1rem;line-height:1.6;margin-top:4px}
</style>
</head>
<body>
<div class="card">
  <div class="logo">
    <svg width="120" height="28" viewBox="0 0 120 28" fill="none" xmlns="http://www.w3.org/2000/svg">
      <path d="M114.209 21.176C110.203 21.176 107.65 18.6644 107.65 14.0276C107.65 9.9704 110.34 6.7688 114.072 6.7688C117.503 6.7688 119.89 8.9768 120 12.9788V13.586H110.559V13.9448C110.559 17.4776 112.371 19.382 115.28 19.382C116.789 19.382 117.914 18.9128 119.012 18.14L119.671 18.9956C118.244 20.3756 116.405 21.176 114.209 21.176ZM110.642 12.3164L117.256 12.2336C117.173 9.722 115.993 8.066 114.127 8.066C112.233 8.066 110.998 9.6392 110.642 12.3164Z" fill="white"/>
      <path d="M98.4044 21.176C94.3976 21.176 91.8453 18.6644 91.8453 14.0276C91.8453 9.9704 94.5348 6.7688 98.2672 6.7688C101.698 6.7688 104.085 8.9768 104.195 12.9788V13.586H94.7544V13.9448C94.7544 17.4776 96.5657 19.382 99.4747 19.382C100.984 19.382 102.109 18.9128 103.207 18.14L103.866 18.9956C102.439 20.3756 100.6 21.176 98.4044 21.176ZM94.8367 12.3164L101.451 12.2336C101.368 9.722 100.188 8.066 98.3221 8.066C96.4284 8.066 95.1935 9.6392 94.8367 12.3164Z" fill="white"/>
      <path d="M81.5879 27.8C78.0202 27.8 75.8521 26.5028 75.8521 24.2672C75.8521 23.0804 76.5657 22.004 78.1849 20.9276C76.7029 20.5688 76.1266 19.8512 76.1266 18.6092C76.1266 18.416 76.1266 18.278 76.154 18.14L78.2672 15.2972C76.8401 14.4692 76.0168 13.1168 76.0168 11.516C76.0168 8.9492 78.4593 6.7688 81.8898 6.7688C83.015 6.7688 84.003 6.962 84.8263 7.3208L88.5861 6.7688H89.2997L89.1899 8.7008L86.3906 8.3972C87.2414 9.1976 87.7079 10.274 87.7079 11.5712C87.7079 14.2208 85.2928 16.1804 81.8898 16.1804C80.9292 16.1804 80.1059 16.0424 79.3649 15.7664L78.5416 17.1188C78.5142 17.2292 78.5142 17.3948 78.5142 17.5052C78.5142 18.1676 79.3375 18.692 81.039 18.692H84.7989C87.8726 18.692 89.3271 19.796 89.3271 22.2248C89.3271 25.5092 86.0887 27.8 81.5879 27.8ZM81.8898 14.9108C83.7011 14.9108 84.8537 13.6136 84.8537 11.516C84.8537 9.3908 83.6736 8.0384 81.8898 8.0384C79.9962 8.0384 78.871 9.6116 78.871 11.516C78.871 13.5584 80.0236 14.9108 81.8898 14.9108ZM82.5759 26.0888C85.3752 26.0888 87.4884 24.902 87.4884 23.246C87.4884 21.8936 86.6925 21.2036 84.497 21.2036H81.1488C80.545 21.2036 80.051 21.2036 79.4473 21.1484C78.5691 21.9488 78.13 22.8044 78.13 23.6324C78.13 25.2608 79.6943 26.0888 82.5759 26.0888Z" fill="white"/>
      <path d="M63.8278 21.176C60.3424 21.176 58.0646 18.3056 58.0646 14.5244C58.0646 9.722 60.8639 6.7688 65.2823 6.7688C66.3527 6.7688 67.3955 7.0724 68.2188 7.5968V4.34C68.2188 3.236 67.9444 2.9048 67.176 2.7116L66.1606 2.4908V1.8008L70.2771 0.199998L70.9084 0.586398V17.5328C70.9084 18.4988 71.1554 18.83 72.061 18.9404L73.0764 19.0508L73.1862 19.7684L69.6185 21.176H69.0422L68.2737 18.9128C66.929 20.3756 65.3647 21.176 63.8278 21.176ZM64.953 19.1612C66.2429 19.1612 67.423 18.4712 68.2188 17.45V10.8536C68.1365 9.1148 66.9015 8.066 65.1177 8.066C62.6752 8.066 60.9736 10.3568 60.9736 13.724C60.9736 17.036 62.4556 19.1612 64.953 19.1612Z" fill="white"/>
      <path d="M48.8188 21.176C44.8119 21.176 42.2597 18.6644 42.2597 14.0276C42.2597 9.9704 44.9492 6.7688 48.6815 6.7688C52.112 6.7688 54.4997 8.9768 54.6094 12.9788V13.586H45.1687V13.9448C45.1687 17.4776 46.98 19.382 49.8891 19.382C51.3985 19.382 52.5237 18.9128 53.6215 18.14L54.2801 18.9956C52.853 20.3756 51.0143 21.176 48.8188 21.176ZM45.251 12.3164L51.865 12.2336C51.7827 9.722 50.6026 8.066 48.7364 8.066C46.8428 8.066 45.6078 9.6392 45.251 12.3164Z" fill="white"/>
      <path d="M11.9146 0.628193C12.0839 0.246001 12.4596 0 12.8739 0H23.4087C24.1705 0 24.6793 0.793671 24.3679 1.49647L23.0569 4.45582C22.8876 4.83801 22.5119 5.08401 22.0976 5.08401H11.5629C10.801 5.08401 10.2922 4.29034 10.6036 3.58754L11.9146 0.628193Z" fill="white"/>
      <path d="M1.404 12.1621C1.57331 11.7799 1.94897 11.5339 2.36328 11.5339H15.0752C15.8371 11.5339 16.3459 12.3275 16.0345 13.0303L14.7235 15.9897C14.5542 16.3719 14.1785 16.6179 13.7642 16.6179H1.05226C0.290392 16.6179 -0.218379 15.8242 0.0929685 15.1214L1.404 12.1621Z" fill="white"/>
      <path d="M1.404 23.5442C1.57331 23.162 1.94897 22.916 2.36328 22.916H19.8801C20.6419 22.916 21.1507 23.7097 20.8394 24.4125L19.5283 27.3718C19.359 27.754 18.9834 28 18.5691 28H1.05226C0.290392 28 -0.218379 27.2063 0.0929685 26.5035L1.404 23.5442Z" fill="white"/>
    </svg>
  </div>
  <h1>You&#39;re all set</h1>
  <div class="accent"></div>
  <p>Authentication successful. You can close this tab<br>and head back to your terminal.</p>
</div>
</body>
</html>"##;
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        html.len(),
        html
    );
    stream.write_all(response.as_bytes()).await?;

    Ok((user_token, email, user_id))
}

fn percent_encode(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            ':' => "%3A".to_string(),
            '/' => "%2F".to_string(),
            _ => c.to_string(),
        })
        .collect()
}

fn extract_param(request: &str, name: &str) -> Option<String> {
    let first_line = request.lines().next()?;
    let path = first_line.split_whitespace().nth(1)?;
    let (_, query) = path.split_once('?')?;
    for param in query.split('&') {
        if let Some((key, value)) = param.split_once('=') {
            if key == name {
                return Some(percent_decode(value));
            }
        }
    }
    None
}

fn percent_decode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '%' {
            let h1 = chars.next();
            let h2 = chars.next();
            if let (Some(h1), Some(h2)) = (h1, h2) {
                if let Ok(byte) = u8::from_str_radix(&format!("{h1}{h2}"), 16) {
                    out.push(byte as char);
                    continue;
                }
            }
        }
        out.push(if c == '+' { ' ' } else { c });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_provider_to_coding_assistant_name() {
        assert_eq!(coding_assistant_name("claude").unwrap(), "claude_code");
        assert_eq!(
            coding_assistant_name("claude_desktop").unwrap(),
            "claude_desktop"
        );
        assert_eq!(coding_assistant_name("codebuddy").unwrap(), "codebuddy");
        assert_eq!(coding_assistant_name("codex").unwrap(), "codex");
        assert_eq!(
            coding_assistant_name("codex_desktop").unwrap(),
            "codex_desktop"
        );
        assert_eq!(coding_assistant_name("opencode").unwrap(), "opencode");
        assert_eq!(coding_assistant_name("deepseek").unwrap(), "deepseek");
        assert_eq!(agent_label("deepseek"), "DeepSeek Harness");
        assert!(coding_assistant_name("unknown").is_err());
    }

    #[test]
    fn deepseek_uses_dedicated_provider_slot() {
        let mut creds = crate::config::Credentials::default();
        provider_config_mut(&mut creds, "deepseek").unwrap().replace(
            crate::config::ProviderConfig { api_key: "test-key".to_string(), ..Default::default() }
        );
        assert_eq!(creds.provider_api_key("deepseek"), Some("test-key"));
        assert!(creds.kimi.is_none());
    }

    #[test]
    fn selects_the_correct_provider_slot() {
        let mut creds = crate::config::Credentials::default();

        provider_config_mut(&mut creds, "claude")
            .unwrap()
            .replace(crate::config::ProviderConfig::default());
        provider_config_mut(&mut creds, "claude_desktop")
            .unwrap()
            .replace(crate::config::ProviderConfig::default());
        provider_config_mut(&mut creds, "codebuddy")
            .unwrap()
            .replace(crate::config::ProviderConfig::default());
        provider_config_mut(&mut creds, "codex")
            .unwrap()
            .replace(crate::config::ProviderConfig::default());
        provider_config_mut(&mut creds, "codex_desktop")
            .unwrap()
            .replace(crate::config::ProviderConfig::default());
        provider_config_mut(&mut creds, "opencode")
            .unwrap()
            .replace(crate::config::ProviderConfig::default());

        assert!(creds.claude.is_some());
        assert!(creds.claude_desktop.is_some());
        assert!(creds.codebuddy.is_some());
        assert!(creds.codex.is_some());
        assert!(creds.codex_desktop.is_some());
        assert!(creds.opencode.is_some());
    }

    fn opts(non_interactive: bool, org: Option<&str>, json: bool) -> Options {
        Options {
            device: false,
            non_interactive,
            org: org.map(str::to_string),
            json,
        }
    }

    #[test]
    fn login_is_interactive_only_with_a_terminal_and_no_flags() {
        assert!(!wants_headless(&opts(false, None, false), true));
        assert!(wants_headless(&opts(false, None, false), false));
    }

    #[test]
    fn login_flags_force_the_headless_path() {
        assert!(wants_headless(&opts(true, None, false), true));
        assert!(wants_headless(&opts(false, Some("acme"), false), true));
        assert!(wants_headless(&opts(false, None, true), true));
    }

    #[test]
    fn key_is_expired_for_past_timestamp() {
        use time::macros::datetime;
        assert!(key_is_expired(datetime!(2020-01-01 00:00:00 UTC)));
    }

    #[test]
    fn key_is_expired_false_for_future_timestamp() {
        use time::macros::datetime;
        assert!(!key_is_expired(datetime!(2999-01-01 00:00:00 UTC)));
    }

    #[test]
    fn key_is_expired_false_for_no_expiry_sentinel() {
        use time::macros::datetime;
        assert!(!key_is_expired(datetime!(0001-01-01 00:00:00 UTC)));
    }

    #[test]
    fn expired_login_relogs_in_a_terminal() {
        assert_eq!(expired_login_action(true, true), ExpiredLoginAction::Relogin);
        assert_eq!(expired_login_action(true, false), ExpiredLoginAction::Relogin);
    }

    #[test]
    fn expired_login_without_terminal_keeps_a_cached_key_or_fails() {
        assert_eq!(expired_login_action(false, true), ExpiredLoginAction::KeepCachedKey);
        assert_eq!(expired_login_action(false, false), ExpiredLoginAction::Fail);
    }

    #[test]
    fn refresh_accepts_only_the_profile_account() {
        let creds = crate::config::Credentials {
            user_id: Some("u1".into()),
            email: Some("Dev@Example.com".into()),
            ..Default::default()
        };
        assert!(same_account(&creds, Some("u1"), None));
        assert!(!same_account(&creds, Some("u2"), Some("dev@example.com")));
        // No fresh user id: fall back to a case-insensitive email match.
        assert!(same_account(&creds, None, Some("dev@example.com")));
        assert!(!same_account(&creds, None, Some("other@example.com")));
    }

    #[test]
    fn refresh_accepts_a_profile_that_recorded_no_identity() {
        let creds = crate::config::Credentials::default();
        assert!(same_account(&creds, Some("u1"), Some("dev@example.com")));
    }
}
