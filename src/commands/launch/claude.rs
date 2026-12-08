use std::ffi::OsString;
use std::path::Path;

use anyhow::Result;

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
    crate::commands::claude_settings::remove_legacy_statusline();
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
    cmd
        .env("ANTHROPIC_BASE_URL", &gateway_url)
        .env(
            "ANTHROPIC_CUSTOM_HEADERS",
            format!(
                "x-edgee-api-key: {api_key}\nx-edgee-session-id: {session_id}{repo_header}{debug_log_header}"
            ),
        );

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
        if let (Some(user_token), Some(org_id)) = (
            creds.user_token.as_deref().filter(|t| !t.is_empty()),
            creds.org_id.as_deref().filter(|id| !id.is_empty()),
        ) {
            super::claude_plan::spawn_report(user_token.to_owned(), org_id.to_owned());
        }
    }

    // Step 4b: list the org's models in Claude Code's `/model` picker.
    // Best-effort: on any failure the picker keeps its built-in rows.
    if let Some(arg) =
        model_picker_settings_arg(&opts.args, &creds, &gateway_url, api_key, skip_login).await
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
    if use_mcp {
        let mcp_config_path = write_mcp_config(&creds, &session_id)?;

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
            &mcp_config_path,
            system_prompt_path.as_deref(),
            !mod_dirs.is_empty(),
        ));
        for dir in &mod_dirs {
            cmd.arg("--plugin-dir").arg(dir);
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

    let status = cmd.status().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            anyhow::anyhow!(
                "Claude Code is not installed. Install it from https://code.claude.com/docs/en/quickstart"
            )
        } else {
            anyhow::anyhow!(e)
        }
    })?;

    super::print_session_stats(&creds, &session_id, "Claude").await;

    if let Some(code) = status.code() {
        std::process::exit(code);
    }

    Ok(())
}

/// Flags that wire the Edgee MCP server into a session.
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
fn mcp_injection_args(
    config_path: &Path,
    system_prompt_path: Option<&Path>,
    with_mods: bool,
) -> Vec<OsString> {
    // Built as OsString rather than formatted: paths need not be UTF-8.
    let mut mcp_config = OsString::from("--mcp-config=");
    mcp_config.push(config_path);
    let mut args = vec![mcp_config];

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
) -> Option<OsString> {
    if user_passes_settings(user_args) {
        return None;
    }
    let token = creds.user_token.as_deref().filter(|t| !t.is_empty())?;
    let org_id = creds.org_id.as_deref().filter(|o| !o.is_empty())?;
    let client = crate::api::ApiClient::new(token).ok()?;
    // Capped well below the clients' own timeouts: this runs before Claude
    // starts, and a slow catalog must not hold up the launch.
    let (available, served) = tokio::time::timeout(
        MODEL_PICKER_FETCH_TIMEOUT,
        async {
            tokio::join!(
                client.list_available_models(org_id),
                util::fetch_gateway_models(gateway_url, api_key),
            )
        },
    )
    .await
    .ok()?;
    let settings = model_picker_settings(&available.ok()?, &served, skip_login)?;
    let path = write_settings_file(&settings).ok()?;
    let mut arg = OsString::from("--settings=");
    arg.push(path);
    Some(arg)
}

const MODEL_PICKER_FETCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

fn user_passes_settings(args: &[String]) -> bool {
    args.iter()
        .take_while(|a| *a != "--")
        .any(|a| a == "--settings" || a.starts_with("--settings="))
}

/// Claude Code's default window for a model it doesn't recognize.
const CLAUDE_ASSUMED_WINDOW: u64 = 200_000;
/// Smallest `autoCompactWindow` Claude Code accepts; a model with a smaller
/// window can't hold a Claude Code session and is left out.
const MIN_PICKER_WINDOW: u64 = 100_000;
/// Window Claude Code assumes for an id carrying the `[1m]` suffix.
const ONE_M_WINDOW: u64 = 1_000_000;

/// One `/model` row per org-enabled model, narrowed to the key's gateway
/// listing (`served`; empty = fetch failed, no narrowing). Claude Code assumes
/// 200K for unknown ids, so 1M+ windows get `[1m]` and sub-200K windows an
/// earlier `autoCompactWindow`.
///
/// `no_claude` (no Claude login, so no subscription behind Claude Code's
/// built-in rows) hides those rows, lists Claude models by their Edgee catalog
/// id, and makes the first row the default so the session doesn't start on a
/// built-in one.
fn model_picker_settings(
    available: &[crate::api::GatewayModel],
    served: &[String],
    no_claude: bool,
) -> Option<serde_json::Value> {
    let mut options = Vec::new();
    let mut model_settings = serde_json::Map::new();
    let mut models: Vec<_> = available
        .iter()
        .filter(|m| m.active && !m.providers.is_empty() && !m.app_subscription_only())
        .filter_map(|m| Some((m.catalog_id()?, m)))
        .filter(|(id, _)| served.is_empty() || served.contains(id))
        .collect();
    models.sort_by(|a, b| a.0.cmp(&b.0));
    for (id, m) in models {
        let window = m.context_limit();
        if window.is_some_and(|w| w < MIN_PICKER_WINDOW) {
            continue;
        }
        // Claude models go by their bare id: the Claude plan upstream rejects
        // `anthropic/…`, and Claude Code recognizes the bare id natively. With no
        // Claude login there is no plan, so they keep the Edgee catalog id.
        let base = if m.author_id == "anthropic" && !no_claude {
            m.model_id.clone()
        } else {
            id.clone()
        };
        let model = match window {
            Some(w) if w >= ONE_M_WINDOW => format!("{base}[1m]"),
            Some(w) if w < CLAUDE_ASSUMED_WINDOW => {
                model_settings.insert(base.clone(), serde_json::json!({ "autoCompactWindow": w }));
                base
            }
            _ => base,
        };
        let label = if m.display_name.is_empty() {
            id.clone()
        } else {
            m.display_name.clone()
        };
        let description = match window {
            Some(w) => format!("Via Edgee · {}K context", w / 1000),
            None => "Via Edgee".to_string(),
        };
        options.push(serde_json::json!({
            "model": model,
            "label": label,
            "description": description,
        }));
    }
    if options.is_empty() {
        return None;
    }
    let default_model = options[0]["model"].clone();
    let mut settings = serde_json::json!({ "modelPicker": { "options": options } });
    if no_claude {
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
    std::fs::write(&path, serde_json::to_string_pretty(settings)?)?;
    Ok(path)
}

/// Writes an MCP config file to the Edgee config directory with the user's auth token.
/// Returns the path to the written file.
fn write_mcp_config(creds: &crate::config::Credentials, launch_id: &str) -> Result<std::path::PathBuf> {
    let token = creds.user_token.as_deref().unwrap_or("");
    let mcp_config = serde_json::json!({
        "mcpServers": { "edgee": super::mcp::edgee_http_server(token, launch_id) }
    });

    let dir = crate::config::config_dir();
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("mcp.json");
    std::fs::write(&path, serde_json::to_string_pretty(&mcp_config)?)?;
    Ok(path)
}

/// Writes the Edgee session system prompt to a file in the Edgee config
/// directory, for use with `--append-system-prompt-file`. Returns the path to
/// the written file.
fn write_system_prompt_file(system_prompt: &str) -> Result<std::path::PathBuf> {
    let dir = crate::config::config_dir();
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("system-prompt.txt");
    std::fs::write(&path, system_prompt)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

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
            let injected = mcp_injection_args(Path::new("/tmp/mcp.json"), prompt, with_mods);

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
        mcp_injection_args(Path::new("/m"), system_prompt, with_mods)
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

    #[test]
    fn model_picker_lists_org_models_except_inactive_and_app_only() {
        let available = [
            model(r#"{"model_id":"claude-opus-5-5","author_id":"anthropic","active":true,"providers":{"anthropic":{"context_max_size":200000}}}"#),
            model(r#"{"model_id":"kimi-k3","author_id":"moonshotai","display_name":"Kimi K3","active":true,"providers":{"moonshotai":{"context_max_size":256000}}}"#),
            model(r#"{"model_id":"composer-2","author_id":"cursor","active":true,"providers":{"cursor":{"context_max_size":256000}}}"#),
            model(r#"{"model_id":"old","author_id":"acme","active":false,"providers":{"acme":{"context_max_size":256000}}}"#),
        ];
        let settings = model_picker_settings(&available, &[], false).unwrap();
        assert_eq!(
            picker_models(&settings),
            ["claude-opus-5-5", "moonshotai/kimi-k3"]
        );
        let row = &settings["modelPicker"]["options"][1];
        assert_eq!(row["label"], "Kimi K3");
        assert_eq!(row["description"], "Via Edgee · 256K context");
        assert!(settings.get("modelSettings").is_none());
    }

    #[test]
    fn model_picker_is_narrowed_to_the_key_listing() {
        let available = [
            model(r#"{"model_id":"a","author_id":"x","active":true,"providers":{"x":{}}}"#),
            model(r#"{"model_id":"b","author_id":"x","active":true,"providers":{"x":{}}}"#),
        ];
        let settings = model_picker_settings(&available, &["x/b".to_string()], false).unwrap();
        assert_eq!(picker_models(&settings), ["x/b"]);
    }

    #[test]
    fn model_picker_corrects_context_windows() {
        let available = [
            model(r#"{"model_id":"big","author_id":"x","active":true,"providers":{"x":{"context_max_size":1048576}}}"#),
            model(r#"{"model_id":"small","author_id":"x","active":true,"providers":{"x":{"context_max_size":128000}}}"#),
            model(r#"{"model_id":"tiny","author_id":"x","active":true,"providers":{"x":{"context_max_size":32000}}}"#),
        ];
        let settings = model_picker_settings(&available, &[], false).unwrap();
        assert_eq!(picker_models(&settings), ["x/big[1m]", "x/small"]);
        assert_eq!(settings["modelSettings"]["x/small"]["autoCompactWindow"], 128000);
    }

    #[test]
    fn model_picker_is_omitted_when_nothing_to_add() {
        assert!(model_picker_settings(&[], &[], false).is_none());
    }

    #[test]
    fn model_picker_replaces_built_in_rows_without_a_claude_login() {
        let available = [
            model(r#"{"model_id":"claude-opus-5-5","author_id":"anthropic","active":true,"providers":{"anthropic":{"context_max_size":200000}}}"#),
            model(r#"{"model_id":"kimi-k3","author_id":"moonshotai","display_name":"Kimi K3","active":true,"providers":{"moonshotai":{"context_max_size":256000}}}"#),
        ];
        let settings = model_picker_settings(&available, &[], true).unwrap();
        assert_eq!(
            picker_models(&settings),
            ["anthropic/claude-opus-5-5", "moonshotai/kimi-k3"]
        );
        assert_eq!(settings["modelPicker"]["replaceBuiltInOptions"], true);
        assert_eq!(settings["model"], "anthropic/claude-opus-5-5");

        let with_login = model_picker_settings(&available, &[], false).unwrap();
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
        let injected = mcp_injection_args(
            Path::new("/tmp/mcp.json"),
            Some(Path::new("/tmp/system-prompt.txt")),
            false,
        );

        for arg in &injected {
            let text = arg.to_string_lossy();
            assert!(
                !text.contains('\n') && !text.contains('\r'),
                "arg must not contain a newline: {text:?}"
            );
        }
    }
}
