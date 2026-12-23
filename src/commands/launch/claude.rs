use std::ffi::OsString;
use std::path::Path;

use anyhow::{Context, Result};

use super::util;
use crate::commands::util::plugins;

#[derive(Debug, clap::Parser)]
#[command(disable_help_flag = true)]
pub struct Options {
    /// Launch through a local relay (MITM) proxy — same as `edgee relay claude`.
    #[arg(long)]
    pub relay: bool,

    /// Extra args passed through to the claude CLI
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub args: Vec<String>,
}

const EDGEE_ALLOWED_TOOLS: &str = "mcp__edgee__setSessionName,mcp__edgee__addSessionPullRequest,mcp__edgee__addSessionCommit,mcp__edgee__setSessionGitRepo";

pub async fn run(opts: Options, reroute: &super::reroute::Reroute) -> Result<()> {
    if !super::preview::enabled() {
        crate::commands::claude_settings::remove_legacy_statusline();
    }
    if opts.relay {
        return crate::commands::relay::run_for_agent("claude", reroute).await;
    }

    let mut creds = crate::config::read()?;

    // Step 1: ensure we are authenticated
    if creds.user_token.as_deref().unwrap_or("").is_empty() {
        crate::commands::auth::login::perform_login().await?;
    }

    // Step 1b: ensure an org is selected (handles partial state after aborted login)
    crate::commands::auth::login::ensure_org_selected().await?;

    // Step 2: ensure we have a live api_key for Claude. Re-provisions if the
    // cached key was deleted in the console; re-runs onboarding for a fresh key.
    let key_status = crate::commands::auth::login::ensure_valid_provider_key("claude").await?;
    if key_status.created {
        crate::commands::auth::login::ensure_onboarded("claude").await?;
    }
    creds = crate::config::read()?;

    // Step 3: ensure we have a connection choice (default to "plan")
    if creds
        .claude
        .as_ref()
        .and_then(|c| c.connection.as_deref())
        .is_none()
    {
        let provider = creds.claude.get_or_insert_with(Default::default);
        provider.connection = Some("plan".to_string());
        crate::config::write(&creds)?;
    }

    // Step 3b: ensure MCP preference is set — unless injection is off for this
    // launch, in which case the local answer would be moot. Fetched once here
    // and reused below for the gateway URL.
    let org = super::fetch_active_org(&creds).await;
    let mcp_disabled = super::mcp_injection_disabled_with_org(org.as_ref());
    if !mcp_disabled {
        crate::commands::auth::login::ensure_mcp_preference().await?;
        creds = crate::config::read()?;
    }

    // Step 4: launch claude with the correct env vars
    let claude = creds.claude.as_ref().unwrap();
    let api_key = &claude.api_key;
    let gateway_url = super::gateway_base_url_with_org(org.as_ref());
    let session_id = reroute.create_session(&creds, "claude").await?;
    
    let repo_origin = crate::git::detect_origin();
    let repo_header = repo_origin
        .as_ref()
        .map(|url| format!("\nx-edgee-repo: {url}"))
        .unwrap_or_default();


    let debug_log_header = util::resolve_debug_log_keypair()?
        .map(|keypair| {
            let headers = keypair.header_values();
            format!(
                "\nx-edgee-debug-pubkey: {}\nx-edgee-debug-salt: {}",
                headers.pubkey, headers.salt
            )
        })
        .unwrap_or_default();
    let claude_binary = util::resolve_binary("claude");
    let mut cmd = std::process::Command::new(&claude_binary);

    // Set up the environment for the claude CLI to talk to Edgee's gateway instead of Anthropic's API.
    let custom_headers = format!(
        "x-edgee-api-key: {api_key}\nx-edgee-session-id: {session_id}{repo_header}{debug_log_header}"
    );
    cmd.env("ANTHROPIC_BASE_URL", &gateway_url)
        .env("ANTHROPIC_CUSTOM_HEADERS", &custom_headers);

    // Opt-in (env var or the member's console flag): the Edgee key as bearer skips Claude's
    // login and key prompt, but outranks the user's subscription. A user `ANTHROPIC_API_KEY`
    // would outrank it, so drop it.
    let skip_login = super::skip_agent_login_with_org(org.as_ref(), super::LoginAgent::Claude);
    if skip_login {
        cmd.env("ANTHROPIC_AUTH_TOKEN", api_key)
            .env_remove("ANTHROPIC_API_KEY");
    }

    // On a plan connection the gateway forwards the user's own Anthropic subscription, so tell
    // Claude Code to treat Edgee's base URL as Anthropic's API. Behind any other host, Claude
    // Code skips its model catalog and `/model` falls back to a row Anthropic's server sends,
    // which can lag a release (it kept offering Fable 5.1 after Fable 5.2 shipped).
    // A value the user set themselves wins. Without a login there is no subscription to forward.
    if !skip_login
        && claude.connection.as_deref() == Some("plan")
        && std::env::var_os("_CLAUDE_CODE_ASSUME_FIRST_PARTY_BASE_URL").is_none()
    {
        cmd.env("_CLAUDE_CODE_ASSUME_FIRST_PARTY_BASE_URL", "1");
    }

    // Report which Claude subscription the login is on, for the plan-usage page. Only a plan
    // connection with the user's own login has one. Background and best-effort.
    if !skip_login && claude.connection.as_deref() == Some("plan") {
        if super::preview::enabled() {
            super::preview::note("Reports the Claude plan of this login to Edgee, in the background.");
        } else if let (Some(user_token), Some(org_id)) = (
            creds.user_token.as_deref().filter(|t| !t.is_empty()),
            creds.org_id.as_deref().filter(|id| !id.is_empty()),
        ) {
            super::claude_plan::spawn_report(user_token.to_owned(), org_id.to_owned());
        }
    }

    // Step 4b: list the org's models in Claude Code's `/model` picker.
    // Best-effort unless the org's curated list has no usable rows.
    if let Some(arg) =
        model_picker_settings_arg(&opts.args, &creds, &gateway_url, api_key, skip_login).await?
    {
        cmd.arg(arg);
    }

    // Set up the environment for Edgee session tracking and console API access.
    cmd.env("EDGEE_SESSION_ID", &session_id);
    // The mod reads session savings through this binary, with the launch profile.
    cmd.env("EDGEE_CLI_PATH", std::env::current_exe()?);
    cmd.env("EDGEE_ORG_ID", creds.org_id.as_deref().unwrap_or_default());
    cmd.env(
        "EDGEE_ORG_SLUG",
        creds.org_slug.as_deref().unwrap_or_default(),
    );
    cmd.env("EDGEE_PROFILE", crate::config::active_profile_name());
    cmd.env(
        "EDGEE_CONSOLE_API_URL",
        crate::config::console_api_base_url(),
    );

    // Force-enable Claude Code's client-side "MCP Tool Search" when the key has
    // tool_surface_reduction enabled, unless the user has explicitly set it
    // themselves. Reuses the compression settings already fetched by
    // `ensure_valid_provider_key` above instead of a second `get_key_by_id` call.
    let tool_surface_reduction_enabled = key_status
        .compression
        .map(|c| c.tool_surface_reduction)
        .unwrap_or(false);
    if tool_surface_reduction_enabled && std::env::var_os("ENABLE_TOOL_SEARCH").is_none() {
        cmd.env("ENABLE_TOOL_SEARCH", "true");
    }

    // Step 5: conditionally set up MCP integration. Injection being off is a
    // hard override — a member who opted in locally still gets none, unless
    // they set the env var (see `mcp_injection_disabled_with_org`).
    let wants_mcp = creds.enable_mcp.unwrap_or(false);
    if mcp_disabled && wants_mcp {
        super::mcp::print_injection_skipped();
    }
    let use_mcp = wants_mcp && !mcp_disabled;
    // Gateway tools and session tracking share a config, but are enabled independently.
    let gateway_server = super::mcp::gateway_key(org.as_ref(), &creds, "claude")
        .await
        .map(|key| super::mcp::edgee_mcp_gateway_server(&gateway_url, &key));
    let token = creds.user_token.as_deref().unwrap_or("");
    let config = mcp_config(
        use_mcp.then(|| super::mcp::edgee_http_server(token, &session_id)),
        gateway_server,
    );
    let mcp_config_file = configure_mcp(&mut cmd, config)?;

    let annotate = annotate_turns(crate::config::annotate_env_override(), creds.annotate);
    let mut annotating = false;
    if use_mcp {
        // The bundled mods drive the Edgee MCP server, so they ride along with
        // it: no MCP, no mods.
        let mod_dirs = super::claude_mods::prepare(claude_binary.as_ref());
        // The `edgee` mod reports the session's name, repo, commits and pull
        // requests itself; the model is only asked to when the mod is not loaded.
        let system_prompt_path = if mod_dirs.is_empty() {
            let session_url = super::mcp::session_url(&creds, &session_id)?;
            let system_prompt = super::mcp::session_instructions(
                &session_id,
                repo_origin.as_deref(),
                &session_url,
            );
            Some(write_system_prompt_file(&system_prompt)?)
        } else {
            None
        };
        cmd.args(mcp_injection_args(
            system_prompt_path.as_deref(),
            !mod_dirs.is_empty(),
        ));
        for dir in &mod_dirs {
            cmd.arg("--plugin-dir").arg(dir);
        }
        annotating = annotate && !mod_dirs.is_empty();
    }
    // The local proxy forwards requests to the gateway, sets the annotation marker
    // while the mod asks questions and runs Reflex locally when available.
    #[cfg(all(feature = "reflex", unix))]
    let (org_reflex, reflex_sources) = org_runs_reflex(&creds).await;
    #[cfg(all(not(feature = "reflex"), unix))]
    let (org_reflex, reflex_sources) = (false, None::<crate::api::ReflexSources>);
    #[cfg(unix)]
    let proxy_requested = annotating || org_reflex;
    #[cfg(unix)]
    let preview_proxy = proxy_requested && super::preview::enabled();
    #[cfg(unix)]
    let local_proxy = if preview_proxy {
        super::preview::note(
            "ANTHROPIC_BASE_URL shows the upstream gateway. A live launch tries to start a local proxy and supplies its temporary URL and socket to Claude if it starts.",
        );
        if org_reflex {
            super::preview::note(
                "Your organization enables Reflex Code. A live launch checks the model, installs it if needed and tries to start or reuse the local daemon.",
            );
        }
        if annotating {
            super::preview::note(
                "The proxy sets x-edgee-annotate while annotation is on. If the proxy cannot start, Claude sends the header for the whole session.",
            );
        }
        None
    } else if proxy_requested {
        let used = crate::local_proxy::Use {
            annotating,
            org_reflex,
        };
        start_local_proxy(&gateway_url, used, reflex_sources.as_ref()).await
    } else {
        None
    };
    #[cfg(unix)]
    let direct = local_proxy.is_none() && !preview_proxy;
    #[cfg(not(unix))]
    let direct = true;
    #[cfg(unix)]
    if let Some(proxy) = &local_proxy {
        cmd.env("EDGEE_REFLEX_SOCKET", &proxy.socket)
            .env("ANTHROPIC_BASE_URL", &proxy.base_url);
    }
    if direct {
        cmd.env_remove("EDGEE_REFLEX_SOCKET");
    }
    if annotating {
        cmd.env("EDGEE_ANNOTATE", "1");
        if direct {
            cmd.env(
                "ANTHROPIC_CUSTOM_HEADERS",
                annotated_headers(&custom_headers),
            );
        }
    } else {
        cmd.env_remove("EDGEE_ANNOTATE");
        if annotate {
            eprintln!(
                "{} it needs the Edgee mod, which loads with the Edgee MCP integration (`edgee auth login` turns it on) and Claude Code 2.1.287+.",
                console::style("Annotation not available:").yellow()
            );
        }
    }

    // Step 6: deliver the org's plugins. `--plugin-dir` loads a directory for
    // this session only and carries skills, subagents, hooks and MCP servers at
    // once, so nothing is ever written into the user's own `~/.claude`.
    //
    // Best-effort by construction: a failed fetch reuses whatever was
    // materialized last time, and a total failure delivers nothing. Neither
    // stops Claude from starting.
    let plugins = plugins::sync_for_target(&creds, plugins::Target::Claude).await;
    for dir in &plugins.plugin_dirs {
        cmd.arg("--plugin-dir").arg(dir);
    }
    plugins::report_launch(&plugins);

    cmd.args(&opts.args);

    if super::preview::enabled() {
        super::preview::emit(&cmd);
    }

    let status = cmd.status().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            anyhow::anyhow!(
                "Claude Code is not installed. Install it from https://code.claude.com/docs/en/quickstart"
            )
        } else {
            anyhow::anyhow!(e)
        }
    })?;
    // Claude has exited: its credentials file is no longer needed (and
    // `process::exit` below would skip the drop).
    drop(mcp_config_file);

    super::print_session_stats(&creds, &session_id, "Claude").await;

    // `process::exit` runs no destructor: remove the session's socket folder first.
    #[cfg(unix)]
    drop(local_proxy);

    if let Some(code) = status.code() {
        std::process::exit(code);
    }

    Ok(())
}

/// The annotated session's proxy to `gateway`: labelling with Reflex when this build has it and
/// a model is installed, else without (launch says why). None when it cannot start: the session
/// then talks to the gateway directly.
#[cfg(unix)]
async fn start_local_proxy(
    gateway: &str,
    used: crate::local_proxy::Use,
    reflex_sources: Option<&crate::api::ReflexSources>,
) -> Option<crate::local_proxy::LocalProxy> {
    #[cfg(feature = "reflex")]
    let why = match start_reflex(gateway, used, reflex_sources).await {
        Ok(proxy) => return Some(proxy),
        Err(why) => why,
    };
    #[cfg(not(feature = "reflex"))]
    let why = {
        let _ = reflex_sources;
        "this edgee has no Reflex".to_string()
    };
    // Without Reflex the proxy is there for the annotation only.
    if !used.annotating {
        return None;
    }
    match crate::local_proxy::LocalProxy::without_reflex(gateway, &why, used) {
        Ok(proxy) => Some(proxy),
        Err(e) => {
            eprintln!(
                "  {} {e:#}: `/edgee annotate off` will not reach the gateway this session.",
                console::style("Annotation proxy not started:").yellow()
            );
            None
        }
    }
}

/// Whether the organization runs Reflex on every session (an admin's setting in the console,
/// read fresh at each launch), and where Edgee says to install its model from, per bundle format. Off when Edgee
/// cannot say in time: the session starts as usual.
#[cfg(all(feature = "reflex", unix))]
async fn org_runs_reflex(creds: &crate::config::Credentials) -> (bool, Option<crate::api::ReflexSources>) {
    let (Some(token), Some(org_id)) = (
        creds.user_token.as_deref().filter(|t| !t.is_empty()),
        creds.org_id.as_deref().filter(|o| !o.is_empty()),
    ) else {
        return (false, None);
    };
    let Ok(client) = crate::api::ApiClient::new(token) else {
        return (false, None);
    };
    match tokio::time::timeout(ORG_REFLEX_TIMEOUT, client.get_org_reflex(org_id)).await {
        Ok(Ok(org)) => (org.enabled, org.model_sources),
        Ok(Err(e)) => {
            eprintln!(
                "  {} could not read your organization's setting ({e:#}): off this session.",
                console::style("Reflex:").dim()
            );
            (false, None)
        }
        Err(_) => {
            eprintln!(
                "  {} Edgee did not say in time whether your organization runs it: off this session.",
                console::style("Reflex:").dim()
            );
            (false, None)
        }
    }
}

/// How long launch waits for the organization's Reflex setting.
#[cfg(all(feature = "reflex", unix))]
const ORG_REFLEX_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Labels this session's turns with Reflex's daemon, which serves the installed model to every
/// session (started now if none runs), through the proxy to `gateway`, if there is a model.
/// Without one, why (launch says how to install it).
#[cfg(all(feature = "reflex", unix))]
async fn start_reflex(
    gateway: &str,
    used: crate::local_proxy::Use,
    sources: Option<&crate::api::ReflexSources>,
) -> Result<crate::local_proxy::LocalProxy, String> {
    // A stand-in with fixed rules, to try annotation end to end without a model.
    #[cfg(debug_assertions)]
    if crate::config::parse_bool_flag(&std::env::var("EDGEE_REFLEX_SIMULATE").unwrap_or_default())
        == Some(true)
    {
        return match crate::reflex::simulated(gateway, used) {
            Ok(reflex) => {
                eprintln!(
                    "  {} simulated (EDGEE_REFLEX_SIMULATE): fixed rules, no model",
                    console::style("Reflex:").dim()
                );
                Ok(reflex)
            }
            Err(e) => {
                eprintln!("  {} {e:#}", console::style("Reflex not started:").yellow());
                Err(format!("{e:#}"))
            }
        };
    }
    // The organization runs Reflex: its model is installed now if need be, the launch waiting.
    let bundle = if used.org_reflex {
        match crate::commands::reflex::install_for_launch(sources).await {
            Ok(bundle) => bundle,
            Err(e) => {
                eprintln!("  {} {e:#}", console::style("Reflex not installed:").yellow());
                return Err(format!("{e:#}"));
            }
        }
    } else if let Ok(bundle) = crate::reflex::default_bundle() {
        bundle
    } else {
        eprintln!(
            "  {} no model installed: the band asks without suggestions. `edgee reflex pull` installs one.",
            console::style("Reflex:").dim()
        );
        return Err("No Reflex model installed".into());
    };
    match crate::reflex::SessionDevice::from_env().and_then(crate::reflex::SessionDevice::resolve) {
        Ok(Some(_)) => {}
        Ok(None) => {
            eprintln!(
                "  {} off ({}=off): the band asks without suggestions.",
                console::style("Reflex:").dim(),
                crate::reflex::SessionDevice::VARIABLE
            );
            return Err(format!("Reflex is off ({}=off)", crate::reflex::SessionDevice::VARIABLE));
        }
        Err(e) => {
            eprintln!("  {} {e:#}", console::style("Reflex not started:").yellow());
            return Err(format!("{e:#}"));
        }
    }
    match crate::reflex::start(bundle, gateway, used).await {
        Ok(proxy) => {
            if let Some(reflex) = &proxy.reflex {
                if let Some(fallback) = &reflex.fallback {
                    eprintln!("  {} {fallback}", console::style("Reflex:").yellow());
                }
                let place = reflex.device.as_deref().unwrap_or("CPU");
                let loading = if reflex.loading { ", loading" } else { "" };
                eprintln!(
                    "  {} {} answers on this machine's {place} (shared by your sessions{loading})",
                    console::style("Reflex:").dim(),
                    reflex.run
                );
                if let Some(shared) = &reflex.shared {
                    eprintln!("  {} {shared}", console::style("Reflex:").dim());
                }
            }
            Ok(proxy)
        }
        Err(e) => {
            eprintln!("  {} {e:#}", console::style("Reflex not started:").yellow());
            Err(format!("{e:#}"))
        }
    }
}

/// Whether this launch annotates its turns: `EDGEE_ANNOTATE`, else the profile's `annotate`,
/// else off.
fn annotate_turns(env: Option<bool>, profile: Option<bool>) -> bool {
    env.or(profile).unwrap_or(false)
}

/// The session's gateway headers plus the one marking it annotated.
fn annotated_headers(headers: &str) -> String {
    format!("{headers}\nx-edgee-annotate: 1")
}

/// `--mcp-config=<file>`, wiring the servers of [`mcp_config`] into a session.
///
/// `--mcp-config <configs...>` is **variadic** in Claude Code, so it is passed
/// as `--flag=value`; see [`mcp_injection_args`].
fn mcp_config_arg(config_path: &Path) -> OsString {
    // Built as OsString rather than formatted: paths need not be UTF-8.
    let mut arg = OsString::from("--mcp-config=");
    arg.push(config_path);
    arg
}

/// Flags that wire the Edgee session-tracking MCP server into a session, on
/// top of [`mcp_config_arg`]. Only its own tools are pre-approved: the user
/// approves calls to tools on `edgee-mcp-gateway`.
///
/// `--mcp-config <configs...>` and `--allowedTools <tools...>` are **variadic**
/// in Claude Code, so they are passed as `--flag=value`. Separated by a space,
/// commander keeps consuming every following non-flag arg as another value and
/// eats whatever the user appended — their prompt (`claude "fix this"` starts an
/// empty session) or a subcommand (`claude mcp add --transport http …` fails with
/// "unknown option '--transport'", because `--transport` then lands on the root
/// parser).
///
/// The system prompt is injected via `--append-system-prompt-file`, pointing at
/// a file on disk, rather than `--append-system-prompt <text>` inline. The
/// prompt text is multi-line, and on Windows `claude` commonly resolves to an
/// npm-installed `claude.cmd` batch shim rather than a native `.exe`. When the
/// spawned program is a `.bat`/`.cmd` file, `std::process::Command` rejects any
/// argument containing `\r`/`\n` outright — a CVE-2024-24576 ("BatBadBut")
/// mitigation — with the error "batch file arguments are invalid". Routing the
/// prompt through a file sidesteps that entirely, since the path itself is a
/// single line.
///
/// With the bundled mods loaded (`with_mods`, see `claude_mods`) the model is
/// not asked to set session metadata: the mod does it, so there is no system
/// prompt and only the reroute tools the mod's pane calls are allowed. Without
/// them, `system_prompt_path` carries the instructions and the metadata tools
/// are allowed for the model to call.
fn mcp_injection_args(system_prompt_path: Option<&Path>, with_mods: bool) -> Vec<OsString> {
    let mut args = Vec::new();

    if let Some(path) = system_prompt_path {
        let mut system_prompt_file = OsString::from("--append-system-prompt-file=");
        system_prompt_file.push(path);
        args.push(system_prompt_file);
    }

    let allowed_tools = if with_mods {
        super::claude_mods::EDGEE_MOD_TOOLS
    } else {
        EDGEE_ALLOWED_TOOLS
    };
    args.push(OsString::from(format!("--allowedTools={allowed_tools}")));
    args
}

/// `--settings=<file>` adding the org's models to Claude Code's `/model`
/// picker through its `modelPicker` setting, or `None` when there is nothing to
/// add.
///
/// Skipped when the user passes `--settings` themselves: Claude Code takes the
/// whole picker lineup from the highest-priority source, so ours would silently
/// replace theirs.
async fn model_picker_settings_arg(
    user_args: &[String],
    creds: &crate::config::Credentials,
    gateway_url: &str,
    api_key: &str,
    skip_login: bool,
) -> Result<Option<OsString>> {
    if user_passes_settings(user_args) {
        return Ok(None);
    }
    let Some(token) = creds.user_token.as_deref().filter(|t| !t.is_empty()) else {
        return Ok(None);
    };
    let Some(org_id) = creds.org_id.as_deref().filter(|o| !o.is_empty()) else {
        return Ok(None);
    };
    let Ok(client) = crate::api::ApiClient::new(token) else {
        return Ok(None);
    };
    // Time out independently so a slow catalog cannot discard a known manual listing.
    let (available, served) = tokio::join!(
        tokio::time::timeout(
            MODEL_PICKER_FETCH_TIMEOUT,
            client.list_available_models(org_id)
        ),
        tokio::time::timeout(
            MODEL_PICKER_FETCH_TIMEOUT,
            util::fetch_gateway_models_for(gateway_url, api_key, "claude"),
        ),
    );
    let Ok(served) = served else {
        return Ok(None);
    };
    // A curated list stands on its own: without the catalog its rows only lose
    // their display names and windows.
    let available = match available {
        Ok(Ok(available)) => available,
        _ if served.manual => Vec::new(),
        _ => return Ok(None),
    };
    picker_arg_for_listing(&available, &served, skip_login)
}

fn picker_arg_for_listing(
    available: &[crate::api::GatewayModel],
    served: &util::GatewayModels,
    skip_login: bool,
) -> Result<Option<OsString>> {
    let Some(settings) = model_picker_settings(available, served, skip_login) else {
        if served.manual {
            anyhow::bail!(
                "No usable models in your organization's curated Claude Code list. Ask an organization admin to add a compatible model this key can use or switch the list to automatic."
            );
        }
        return Ok(None);
    };
    let Ok(path) = write_settings_file(&settings) else {
        return Ok(None);
    };
    let mut arg = OsString::from("--settings=");
    arg.push(path);
    Ok(Some(arg))
}

const MODEL_PICKER_FETCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

fn user_passes_settings(args: &[String]) -> bool {
    args.iter()
        .take_while(|a| *a != "--")
        .any(|a| a == "--settings" || a.starts_with("--settings="))
}

/// The gateway's virtual Smart-routing model: no providers of its own.
const AUTO_MODEL_ID: &str = "edgee/auto";
/// Claude Code's default window for a model it doesn't recognize.
const CLAUDE_ASSUMED_WINDOW: u64 = 200_000;
/// Smallest `autoCompactWindow` Claude Code accepts; a model with a smaller
/// window can't hold a Claude Code session and is left out.
const MIN_PICKER_WINDOW: u64 = 100_000;
/// Window Claude Code assumes for an id carrying the `[1m]` suffix.
const ONE_M_WINDOW: u64 = 1_000_000;

/// One `/model` row per org-enabled model, narrowed to the key's gateway
/// listing (`served`; not fetched = no narrowing, fetched but empty = nothing).
/// Embedding and image-only models are left out. Claude Code assumes
/// 200K for unknown ids, so 1M+ windows get `[1m]` and sub-200K windows an
/// earlier `autoCompactWindow`.
///
/// `no_claude` (no Claude login, so no subscription behind Claude Code's
/// built-in rows) hides those rows and makes the first catalog row the default.
///
/// A list the org curated (`served.manual`) is shown as is: see
/// [`curated_model_picker_settings`].
fn model_picker_settings(
    available: &[crate::api::GatewayModel],
    served: &util::GatewayModels,
    no_claude: bool,
) -> Option<serde_json::Value> {
    if served.manual {
        return curated_model_picker_settings(available, &served.ids);
    }
    let (fetched, served) = (served.fetched, &served.ids);
    let mut options = Vec::new();
    let mut model_settings = serde_json::Map::new();
    let mut models: Vec<_> = available
        .iter()
        .filter(|m| m.active && !m.app_subscription_only() && m.produces_text())
        .filter_map(|m| Some((m.catalog_id()?, m)))
        // The virtual Auto choice has no providers; the gateway lists it only
        // when the key has a Smart routing strategy, so require that listing.
        .filter(|(id, m)| {
            if id == AUTO_MODEL_ID {
                fetched && served.contains(id)
            } else {
                !m.providers.is_empty() && (!fetched || served.contains(id))
            }
        })
        .collect();
    // Auto leads, as in the gateway's ranked listing; the rest alphabetical.
    models.sort_by(|a, b| (a.0 != AUTO_MODEL_ID, &a.0).cmp(&(b.0 != AUTO_MODEL_ID, &b.0)));
    for (id, m) in models {
        let window = m.context_limit();
        if window.is_some_and(|w| w < MIN_PICKER_WINDOW) {
            continue;
        }
        let label = if m.display_name.is_empty() {
            id.clone()
        } else {
            m.display_name.clone()
        };
        options.push(picker_option(id, label, window, &mut model_settings));
    }
    picker_settings(options, model_settings, no_claude)
}

/// `/model` rows for a list the org curated for Claude Code: exactly the served
/// ids (already access-filtered by the gateway), in the admin's order, with the
/// first one as the session default and Claude Code's built-in rows hidden.
///
/// Display name and context window come from the console catalog. A
/// provider-pinned id (`author/model:provider`) joins on its bare `author/model`
/// for metadata only. Always send the gateway's id, including any provider pin.
fn curated_model_picker_settings(
    available: &[crate::api::GatewayModel],
    served: &[String],
) -> Option<serde_json::Value> {
    let catalog: std::collections::HashMap<String, &crate::api::GatewayModel> = available
        .iter()
        .filter_map(|m| Some((m.catalog_id()?, m)))
        .collect();
    let mut options = Vec::new();
    let mut model_settings = serde_json::Map::new();
    for id in served {
        let (entry, provider) = match catalog.get(id) {
            Some(m) => (Some(*m), None),
            None => match id.rsplit_once(':') {
                Some((bare, provider)) => (catalog.get(bare).copied(), Some(provider)),
                None => (None, None),
            },
        };
        // Relay-only models exist for usage pricing; Claude Code can't reach them.
        if entry.is_some_and(|m| m.app_subscription_only()) {
            continue;
        }
        // A pinned route's own window when it declares one, else the model's.
        let window = entry.and_then(|m| {
            provider
                .and_then(|p| m.providers.get(p))
                .map(|p| p.context_max_size)
                .filter(|w| *w > 0)
                .or_else(|| m.context_limit())
        });
        if window.is_some_and(|w| w < MIN_PICKER_WINDOW) {
            continue;
        }
        let name = entry
            .map(|m| m.display_name.as_str())
            .filter(|n| !n.is_empty());
        let label = match (name, provider) {
            (Some(name), Some(provider)) => format!("{name} ({provider})"),
            (Some(name), None) => name.to_string(),
            (None, _) => id.clone(),
        };
        let option = picker_option(id.clone(), label, window, &mut model_settings);
        if !options.iter().any(|o: &serde_json::Value| o["model"] == option["model"]) {
            options.push(option);
        }
    }
    picker_settings(options, model_settings, true)
}

/// One `/model` row. Claude Code assumes [`CLAUDE_ASSUMED_WINDOW`] for an
/// unknown id, so a 1M+ window gets `[1m]` and a smaller one an earlier
/// `autoCompactWindow` (recorded in `model_settings`).
fn picker_option(
    base: String,
    label: String,
    window: Option<u64>,
    model_settings: &mut serde_json::Map<String, serde_json::Value>,
) -> serde_json::Value {
    let model = match window {
        Some(w) if w >= ONE_M_WINDOW => format!("{base}[1m]"),
        Some(w) if w < CLAUDE_ASSUMED_WINDOW => {
            model_settings.insert(base.clone(), serde_json::json!({ "autoCompactWindow": w }));
            base
        }
        _ => base,
    };
    let description = match window {
        Some(w) => format!("Via Edgee · {}K context", w / 1000),
        None => "Via Edgee".to_string(),
    };
    serde_json::json!({
        "model": model,
        "label": label,
        "description": description,
    })
}

/// The settings document for `options`, or `None` when there are none.
/// `replace_built_in` hides Claude Code's own rows and makes the first option
/// the session default.
fn picker_settings(
    options: Vec<serde_json::Value>,
    model_settings: serde_json::Map<String, serde_json::Value>,
    replace_built_in: bool,
) -> Option<serde_json::Value> {
    if options.is_empty() {
        return None;
    }
    let default_model = options[0]["model"].clone();
    let mut settings = serde_json::json!({ "modelPicker": { "options": options } });
    if replace_built_in {
        settings["modelPicker"]["replaceBuiltInOptions"] = serde_json::Value::Bool(true);
        settings["model"] = default_model;
    }
    if !model_settings.is_empty() {
        settings["modelSettings"] = serde_json::Value::Object(model_settings);
    }
    Some(settings)
}

fn write_settings_file(settings: &serde_json::Value) -> Result<std::path::PathBuf> {
    let dir = crate::config::config_dir();
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("claude-settings.json");
    super::preview::write_file(&path, serde_json::to_string_pretty(settings)?)?;
    Ok(path)
}

/// The `--mcp-config` content: the session-tracking `edgee` server and the
/// org's `edgee-mcp-gateway`, each when given. `None` when there is neither.
fn mcp_config(
    edgee: Option<serde_json::Value>,
    edgee_mcp_gateway: Option<serde_json::Value>,
) -> Option<serde_json::Value> {
    let mut servers = serde_json::Map::new();
    if let Some(server) = edgee {
        servers.insert("edgee".to_string(), server);
    }
    if let Some(server) = edgee_mcp_gateway {
        servers.insert(super::mcp::EDGEE_MCP_GATEWAY_SERVER_NAME.to_string(), server);
    }
    (!servers.is_empty()).then(|| serde_json::json!({ "mcpServers": servers }))
}

/// Keep the returned path alive until Claude exits. Preview records the config
/// without creating a file or touching credentials from previous launches.
fn configure_mcp(
    cmd: &mut std::process::Command,
    config: Option<serde_json::Value>,
) -> Result<Option<tempfile::TempPath>> {
    let Some(config) = config else {
        return Ok(None);
    };
    let dir = crate::config::config_dir().join("mcp-configs");
    if super::preview::enabled() {
        let path = dir.join("mcp-XXXXXX.json");
        super::preview::note(format!(
            "{} stands for a private file removed when Claude exits.",
            path.display()
        ));
        super::preview::write_file(&path, serde_json::to_string_pretty(&config)?)?;
        cmd.arg(mcp_config_arg(&path));
        return Ok(None);
    }

    let path = write_mcp_config_in(&dir, &config).with_context(|| {
        format!(
            "Cannot prepare Claude MCP config in {}. Check directory permissions.",
            dir.display()
        )
    })?;
    cmd.arg(mcp_config_arg(&path));
    Ok(Some(path))
}

/// Files older than this are leftovers of launches that never cleaned up
/// (killed before Claude exited).
const STALE_MCP_CONFIG_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

fn write_mcp_config_in(dir: &Path, mcp_config: &serde_json::Value) -> Result<tempfile::TempPath> {
    use std::io::Write;

    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)?;
    // Recursive creation accepts a symlink to a directory. Reject it before chmod or cleanup.
    if std::fs::symlink_metadata(dir)?.file_type().is_symlink() {
        anyhow::bail!("refusing to write MCP config: {} is a symlink", dir.display());
    }
    // `create` leaves an existing directory's mode alone.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }

    remove_stale_mcp_configs(dir);
    // Unlike stale files in the private directory, the old shared config
    // may be world-readable. Fail if we cannot remove it.
    if let Some(parent) = dir.parent() {
        let legacy = parent.join("mcp.json");
        match std::fs::remove_file(&legacy) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(e).with_context(|| {
                    format!("Remove the old MCP config at {}", legacy.display())
                });
            }
            _ => {}
        }
    }

    let mut file = tempfile::Builder::new()
        .prefix("mcp-")
        .suffix(".json")
        .tempfile_in(dir)?;
    file.write_all(&serde_json::to_vec_pretty(mcp_config)?)?;
    Ok(file.into_temp_path())
}

/// Removes per-launch config files (`mcp-*.json`) older than
/// [`STALE_MCP_CONFIG_AGE`]. Anything else in `dir`, symlinks included, is left alone.
fn remove_stale_mcp_configs(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let is_config = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with("mcp-") && name.ends_with(".json"));
        if !is_config {
            continue;
        }
        // `DirEntry::metadata` does not follow symlinks.
        let stale = entry
            .metadata()
            .ok()
            .filter(|m| m.is_file())
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > STALE_MCP_CONFIG_AGE);
        if stale {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Writes the Edgee session system prompt to a file in the Edgee config
/// directory, for use with `--append-system-prompt-file`. Returns the path to
/// the written file.
fn write_system_prompt_file(system_prompt: &str) -> Result<std::path::PathBuf> {
    let dir = crate::config::config_dir();
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("system-prompt.txt");
    super::preview::write_file(&path, system_prompt)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_config_files_are_private_unique_and_removed() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("mcp");
        let config = serde_json::json!({ "mcpServers": {} });
        let a = write_mcp_config_in(&dir, &config).unwrap();
        let b = write_mcp_config_in(&dir, &config).unwrap();
        let legacy = root.path().join("mcp.json");
        std::fs::write(&legacy, "{}").unwrap();
        let _c = write_mcp_config_in(&dir, &config).unwrap();
        assert!(!legacy.exists(), "legacy shared mcp.json must be removed");
        assert_ne!(a.as_os_str(), b.as_os_str());
        let contents: serde_json::Value = serde_json::from_slice(&std::fs::read(&a).unwrap()).unwrap();
        assert_eq!(contents, config);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&a), 0o600);
            assert_eq!(mode(&dir), 0o700);
        }
        let path = a.to_path_buf();
        drop(a);
        assert!(!path.exists());
        assert!(b.exists());
    }

    #[cfg(unix)]
    #[test]
    fn mcp_config_dir_symlink_is_refused() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("home");
        std::fs::create_dir(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
        let dir = root.path().join("mcp-configs");
        std::os::unix::fs::symlink(&target, &dir).unwrap();

        let config = serde_json::json!({ "mcpServers": {} });
        assert!(write_mcp_config_in(&dir, &config).is_err());
        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755, "symlink target mode must be untouched");
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0);
    }

    #[test]
    fn stale_sweep_removes_only_old_mcp_config_files() {
        let dir = tempfile::tempdir().unwrap();
        let old = std::time::SystemTime::now() - 2 * STALE_MCP_CONFIG_AGE;
        let touch = |name: &str, modified: std::time::SystemTime| {
            let path = dir.path().join(name);
            std::fs::File::create(&path).unwrap().set_modified(modified).unwrap();
            path
        };
        let stale = touch("mcp-1-2-3.json", old);
        let fresh = touch("mcp-4-5-6.json", std::time::SystemTime::now());
        let foreign = touch(".bashrc", old);
        let old_dir = dir.path().join("mcp-dir.json");
        std::fs::create_dir(&old_dir).unwrap();

        remove_stale_mcp_configs(dir.path());

        assert!(!stale.exists());
        assert!(fresh.exists());
        assert!(foreign.exists(), "non-config files must survive the sweep");
        assert!(old_dir.exists());
    }

    // Claude Code's `--mcp-config <configs...>` and `--allowedTools <tools...>`
    // are variadic: passed as `--flag value`, commander swallows every following
    // non-flag arg. Since the user's own args are appended after these, a space
    // separator eats their prompt (`claude "fix this"` → empty session) or their
    // subcommand (`claude mcp add --transport http …` → the subcommand is eaten
    // and `--transport` errors on the root parser). `=` stops the swallowing.
    #[test]
    fn variadic_injected_flags_use_equals_form() {
        for (prompt, with_mods) in [
            (Some(Path::new("/tmp/system-prompt.txt")), false),
            (None, true),
        ] {
            let mut injected = mcp_injection_args(prompt, with_mods);
            injected.push(mcp_config_arg(Path::new("/tmp/mcp.json")));

            assert!(injected.contains(&OsString::from("--mcp-config=/tmp/mcp.json")));
            assert_eq!(
                injected.contains(&OsString::from(
                    "--append-system-prompt-file=/tmp/system-prompt.txt"
                )),
                prompt.is_some()
            );
            assert!(
                injected
                    .iter()
                    .any(|a| a.to_string_lossy().starts_with("--allowedTools=")),
                "{injected:?}"
            );
            assert!(
                !injected.iter().any(|a| a == "--mcp-config"
                    || a == "--allowedTools"
                    || a == "--append-system-prompt-file"),
                "variadic flags must not be passed as a space-separated pair: {injected:?}"
            );
        }
    }

    fn injected(system_prompt: Option<&Path>, with_mods: bool) -> Vec<String> {
        mcp_injection_args(system_prompt, with_mods)
            .into_iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    // With the mod loaded it reports the session metadata, so the model gets
    // neither the instructions nor a grant for the tools that set it.
    #[test]
    fn mods_replace_the_session_metadata_nudge() {
        let with_mods = injected(None, true);
        assert!(!with_mods
            .iter()
            .any(|a| a.starts_with("--append-system-prompt-file")));
        let allowed = with_mods
            .iter()
            .find(|a| a.starts_with("--allowedTools="))
            .unwrap();
        assert_eq!(
            allowed,
            &format!("--allowedTools={}", super::super::claude_mods::EDGEE_MOD_TOOLS)
        );
        for tool in ["setSessionName", "addSessionPullRequest", "addSessionCommit", "setSessionGitRepo"] {
            assert!(!allowed.contains(tool), "{tool} must not be allowed with the mod");
        }
    }

    // Without the mod (old Claude Code, EDGEE_MODS_DISABLED) the nudge is unchanged.
    #[test]
    fn without_mods_the_session_metadata_nudge_is_kept() {
        let without_mods = injected(Some(Path::new("/p")), false);
        assert!(without_mods.contains(&"--append-system-prompt-file=/p".to_string()));
        assert!(without_mods.contains(&format!("--allowedTools={EDGEE_ALLOWED_TOOLS}")));
    }

    #[test]
    fn annotation_is_off_unless_the_env_then_the_profile_turns_it_on() {
        assert!(!annotate_turns(None, None));
        assert!(annotate_turns(None, Some(true)));
        assert!(annotate_turns(Some(true), Some(false)));
        assert!(!annotate_turns(Some(false), Some(true)));
    }

    #[test]
    fn an_annotated_session_adds_its_header_last() {
        assert_eq!(
            annotated_headers("x-edgee-api-key: k\nx-edgee-session-id: s"),
            "x-edgee-api-key: k\nx-edgee-session-id: s\nx-edgee-annotate: 1"
        );
    }

    fn servers(config: &serde_json::Value) -> Vec<&str> {
        config["mcpServers"].as_object().unwrap().keys().map(String::as_str).collect()
    }

    #[test]
    fn mcp_config_holds_each_enabled_server() {
        let edgee = || Some(super::super::mcp::edgee_http_server("tok", "launch"));
        let gateway = || Some(super::super::mcp::edgee_mcp_gateway_server("https://gw.example/", "ek_123"));

        let both = mcp_config(edgee(), gateway()).unwrap();
        assert_eq!(servers(&both), ["edgee", "edgee-mcp-gateway"]);
        assert_eq!(both["mcpServers"]["edgee-mcp-gateway"]["url"], "https://gw.example/mcp");
        assert_eq!(both["mcpServers"]["edgee-mcp-gateway"]["type"], "http");
        assert_eq!(both["mcpServers"]["edgee-mcp-gateway"]["headers"]["x-edgee-api-key"], "ek_123");

        assert_eq!(servers(&mcp_config(edgee(), None).unwrap()), ["edgee"]);
        assert_eq!(servers(&mcp_config(None, gateway()).unwrap()), ["edgee-mcp-gateway"]);
        assert!(mcp_config(None, None).is_none());
    }

    fn model(json: &str) -> crate::api::GatewayModel {
        serde_json::from_str(json).unwrap()
    }

    fn picker_models(settings: &serde_json::Value) -> Vec<String> {
        settings["modelPicker"]["options"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["model"].as_str().unwrap().to_string())
            .collect()
    }

    fn listing(ids: &[&str], manual: bool) -> util::GatewayModels {
        util::GatewayModels {
            ids: ids.iter().map(|s| s.to_string()).collect(),
            manual,
            fetched: true,
        }
    }

    fn auto(ids: &[&str]) -> util::GatewayModels {
        listing(ids, false)
    }

    fn manual(ids: &[&str]) -> util::GatewayModels {
        listing(ids, true)
    }

    fn curated_catalog() -> [crate::api::GatewayModel; 4] {
        [
            model(r#"{"model_id":"claude-opus-5-5","author_id":"anthropic","display_name":"Opus 5.5","active":true,"providers":{"anthropic":{"context_max_size":1000000},"bedrock":{"context_max_size":200000}}}"#),
            model(r#"{"model_id":"kimi-k3","author_id":"moonshotai","display_name":"Kimi K3","active":true,"providers":{"moonshotai":{"context_max_size":256000}}}"#),
            model(r#"{"model_id":"glm-5","author_id":"zai","display_name":"GLM 5","active":true,"providers":{"zai":{"context_max_size":128000}}}"#),
            model(r#"{"model_id":"tiny","author_id":"x","active":true,"providers":{"x":{"context_max_size":32000}}}"#),
        ]
    }

    #[test]
    fn automatic_picker_leads_with_auto_only_when_the_gateway_serves_it() {
        let mut catalog = curated_catalog().to_vec();
        catalog.push(model(
            r#"{"model_id":"auto","author_id":"edgee","display_name":"Auto","active":true,"providers":{}}"#,
        ));
        let served = auto(&["zai/glm-5", "edgee/auto", "moonshotai/kimi-k3"]);
        let settings = model_picker_settings(&catalog, &served, false).unwrap();
        assert_eq!(
            picker_models(&settings),
            ["edgee/auto", "moonshotai/kimi-k3", "zai/glm-5"]
        );
        assert_eq!(settings["modelPicker"]["options"][0]["label"], "Auto");

        // No Smart strategy → gateway omits Auto → no row.
        let served = auto(&["zai/glm-5"]);
        let settings = model_picker_settings(&catalog, &served, false).unwrap();
        assert_eq!(picker_models(&settings), ["zai/glm-5"]);

        // Listing not fetched → can't tell a strategy is assigned → no row.
        let unfetched = util::GatewayModels { ids: vec![], manual: false, fetched: false };
        let settings = model_picker_settings(&catalog, &unfetched, false).unwrap();
        assert!(!picker_models(&settings).contains(&"edgee/auto".to_string()));
    }

    #[test]
    fn curated_picker_keeps_the_admin_order() {
        let served = manual(&["zai/glm-5", "moonshotai/kimi-k3", "anthropic/claude-opus-5-5"]);
        let settings = model_picker_settings(&curated_catalog(), &served, false).unwrap();
        assert_eq!(
            picker_models(&settings),
            ["zai/glm-5", "moonshotai/kimi-k3", "anthropic/claude-opus-5-5[1m]"]
        );
        assert_eq!(settings["modelSettings"]["zai/glm-5"]["autoCompactWindow"], 128000);
        assert_eq!(settings["modelPicker"]["options"][1]["label"], "Kimi K3");
    }

    #[test]
    fn curated_picker_replaces_built_in_rows_and_defaults_to_the_first() {
        // Even with a Claude login: the admin's list is exactly what's shown.
        let served = manual(&["moonshotai/kimi-k3", "anthropic/claude-opus-5-5"]);
        for no_claude in [false, true] {
            let settings = model_picker_settings(&curated_catalog(), &served, no_claude).unwrap();
            assert_eq!(settings["modelPicker"]["replaceBuiltInOptions"], true);
            assert_eq!(settings["model"], "moonshotai/kimi-k3");
        }
        let no_login = model_picker_settings(&curated_catalog(), &served, true).unwrap();
        assert_eq!(
            picker_models(&no_login),
            ["moonshotai/kimi-k3", "anthropic/claude-opus-5-5[1m]"]
        );
    }

    #[test]
    fn curated_picker_keeps_provider_pinned_ids() {
        let served = manual(&["anthropic/claude-opus-5-5:bedrock", "moonshotai/kimi-k3:groq"]);
        let settings = model_picker_settings(&curated_catalog(), &served, false).unwrap();
        // Never stripped to the bare Claude id: that would leave the pinned route.
        assert_eq!(
            picker_models(&settings),
            ["anthropic/claude-opus-5-5:bedrock", "moonshotai/kimi-k3:groq"]
        );
        let rows = &settings["modelPicker"]["options"];
        // The pinned provider's own window (200K on bedrock, not 1M).
        assert_eq!(rows[0]["label"], "Opus 5.5 (bedrock)");
        assert_eq!(rows[0]["description"], "Via Edgee · 200K context");
        // No window for that provider → the model's.
        assert_eq!(rows[1]["description"], "Via Edgee · 256K context");
        assert_eq!(settings["model"], "anthropic/claude-opus-5-5:bedrock");
    }

    #[test]
    fn curated_picker_lists_unknown_ids_and_drops_small_windows() {
        let served = manual(&["anthropic/internal-review", "x/tiny", "moonshotai/kimi-k3"]);
        let settings = model_picker_settings(&curated_catalog(), &served, false).unwrap();
        assert_eq!(picker_models(&settings), ["anthropic/internal-review", "moonshotai/kimi-k3"]);
        let unknown = &settings["modelPicker"]["options"][0];
        assert_eq!(unknown["label"], "anthropic/internal-review");
        assert_eq!(unknown["description"], "Via Edgee");
        assert!(model_picker_settings(&curated_catalog(), &manual(&[]), false).is_none());
    }

    #[test]
    fn an_automatic_listing_keeps_the_catalog_picker() {
        // Not manual → alphabetical catalog rows narrowed to the listing, built-in
        // rows kept with a Claude login; the listing's order is ignored.
        let served = auto(&["zai/glm-5", "moonshotai/kimi-k3", "acme/new-model"]);
        let settings = model_picker_settings(&curated_catalog(), &served, false).unwrap();
        assert_eq!(picker_models(&settings), ["moonshotai/kimi-k3", "zai/glm-5"]);
        assert!(settings["modelPicker"].get("replaceBuiltInOptions").is_none());
        assert!(settings.get("model").is_none());
    }

    #[test]
    fn empty_curated_picker_blocks_launch_regardless_of_login() {
        let catalog = curated_catalog();
        for skip_login in [false, true] {
            for served in [manual(&[]), manual(&["x/tiny"])] {
                let err = picker_arg_for_listing(&catalog, &served, skip_login).unwrap_err();
                assert!(err.to_string().contains("curated Claude Code list"));
            }
            assert!(picker_arg_for_listing(&catalog, &auto(&[]), skip_login)
                .unwrap()
                .is_none());
        }
    }

    #[test]
    fn model_picker_lists_org_models_except_inactive_and_app_only() {
        let available = [
            model(r#"{"model_id":"claude-opus-5-5","author_id":"anthropic","active":true,"providers":{"anthropic":{"context_max_size":200000}}}"#),
            model(r#"{"model_id":"kimi-k3","author_id":"moonshotai","display_name":"Kimi K3","active":true,"providers":{"moonshotai":{"context_max_size":256000}}}"#),
            model(r#"{"model_id":"composer-2","author_id":"cursor","active":true,"providers":{"cursor":{"context_max_size":256000}}}"#),
            model(r#"{"model_id":"old","author_id":"acme","active":false,"providers":{"acme":{"context_max_size":256000}}}"#),
        ];
        let settings = model_picker_settings(&available, &util::GatewayModels::default(), false).unwrap();
        assert_eq!(
            picker_models(&settings),
            ["anthropic/claude-opus-5-5", "moonshotai/kimi-k3"]
        );
        let row = &settings["modelPicker"]["options"][1];
        assert_eq!(row["label"], "Kimi K3");
        assert_eq!(row["description"], "Via Edgee · 256K context");
        assert!(settings.get("modelSettings").is_none());
    }

    #[test]
    fn an_empty_answered_listing_adds_nothing() {
        // BYOK only with no covering credential: the gateway serves nothing, so the
        // picker must not fall back to the whole catalog.
        assert!(model_picker_settings(&curated_catalog(), &auto(&[]), false).is_none());
    }

    #[test]
    fn non_text_models_are_left_out() {
        let available = [
            model(r#"{"model_id":"kimi-k3","author_id":"moonshotai","active":true,"providers":{"moonshotai":{"context_max_size":256000}}}"#),
            model(r#"{"model_id":"text-embedding-3-large","author_id":"openai","active":true,"output_modalities":["embedding"],"providers":{"openai":{"context_max_size":256000}}}"#),
        ];
        let settings =
            model_picker_settings(&available, &util::GatewayModels::default(), true).unwrap();
        assert_eq!(picker_models(&settings), ["moonshotai/kimi-k3"]);
    }

    #[test]
    fn model_picker_is_narrowed_to_the_key_listing() {
        let available = [
            model(r#"{"model_id":"a","author_id":"x","active":true,"providers":{"x":{}}}"#),
            model(r#"{"model_id":"b","author_id":"x","active":true,"providers":{"x":{}}}"#),
        ];
        let settings = model_picker_settings(&available, &auto(&["x/b"]), false).unwrap();
        assert_eq!(picker_models(&settings), ["x/b"]);
    }

    #[test]
    fn model_picker_corrects_context_windows() {
        let available = [
            model(r#"{"model_id":"big","author_id":"x","active":true,"providers":{"x":{"context_max_size":1048576}}}"#),
            model(r#"{"model_id":"small","author_id":"x","active":true,"providers":{"x":{"context_max_size":128000}}}"#),
            model(r#"{"model_id":"tiny","author_id":"x","active":true,"providers":{"x":{"context_max_size":32000}}}"#),
        ];
        let settings = model_picker_settings(&available, &util::GatewayModels::default(), false).unwrap();
        assert_eq!(picker_models(&settings), ["x/big[1m]", "x/small"]);
        assert_eq!(settings["modelSettings"]["x/small"]["autoCompactWindow"], 128000);
    }

    #[test]
    fn model_picker_is_omitted_when_nothing_to_add() {
        assert!(model_picker_settings(&[], &util::GatewayModels::default(), false).is_none());
    }

    #[test]
    fn model_picker_replaces_built_in_rows_without_a_claude_login() {
        let available = [
            model(r#"{"model_id":"claude-opus-5-5","author_id":"anthropic","active":true,"providers":{"anthropic":{"context_max_size":200000}}}"#),
            model(r#"{"model_id":"kimi-k3","author_id":"moonshotai","display_name":"Kimi K3","active":true,"providers":{"moonshotai":{"context_max_size":256000}}}"#),
        ];
        let settings = model_picker_settings(&available, &util::GatewayModels::default(), true).unwrap();
        assert_eq!(
            picker_models(&settings),
            ["anthropic/claude-opus-5-5", "moonshotai/kimi-k3"]
        );
        assert_eq!(settings["modelPicker"]["replaceBuiltInOptions"], true);
        assert_eq!(settings["model"], "anthropic/claude-opus-5-5");

        let with_login = model_picker_settings(&available, &util::GatewayModels::default(), false).unwrap();
        assert!(with_login["modelPicker"].get("replaceBuiltInOptions").is_none());
        assert!(with_login.get("model").is_none());
    }

    #[test]
    fn user_settings_flag_is_detected_before_separator_only() {
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(user_passes_settings(&args(&["--settings", "x.json"])));
        assert!(user_passes_settings(&args(&["--settings=x.json"])));
        assert!(!user_passes_settings(&args(&["-p", "hi"])));
        assert!(!user_passes_settings(&args(&["--", "--settings"])));
    }

    // Regression test: the system prompt used to be injected inline via
    // `--append-system-prompt <multi-line text>`. On Windows, when `claude`
    // resolves to an npm `claude.cmd` shim instead of a native `.exe`,
    // std::process::Command refuses any argument containing `\r`/`\n` for a
    // batch-file program with "batch file arguments are invalid". Passing the
    // prompt via a file path (which is always a single line) avoids that class
    // of bug entirely, regardless of what the prompt text contains.
    #[test]
    fn no_injected_arg_contains_a_newline() {
        let mut injected = mcp_injection_args(Some(Path::new("/tmp/system-prompt.txt")), false);
        injected.push(mcp_config_arg(Path::new("/tmp/mcp.json")));

        for arg in &injected {
            let text = arg.to_string_lossy();
            assert!(
                !text.contains('\n') && !text.contains('\r'),
                "arg must not contain a newline: {text:?}"
            );
        }
    }
}
