use anyhow::Result;

use super::util;
use crate::commands::util::plugins;

#[derive(Debug, clap::Parser)]
#[command(disable_help_flag = true)]
pub struct Options {
    /// Extra args passed through to the codebuddy CLI
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub args: Vec<String>,
}

pub async fn run(opts: Options, reroute: &super::reroute::Reroute) -> Result<()> {
    let mut creds = crate::config::read()?;

    // Step 1: ensure we are authenticated
    if creds.user_token.as_deref().unwrap_or("").is_empty() {
        crate::commands::auth::login::perform_login().await?;
    }

    // Step 1b: ensure an org is selected (handles partial state after aborted login)
    crate::commands::auth::login::ensure_org_selected().await?;

    // Step 2: ensure we have a live api_key for CodeBuddy. Re-provisions if the
    // cached key was deleted in the console; re-runs onboarding for a fresh key.
    let reprovisioned = crate::commands::auth::login::ensure_valid_provider_key("codebuddy")
        .await?
        .created;
    if reprovisioned {
        crate::commands::auth::login::ensure_onboarded("codebuddy").await?;
    }
    creds = crate::config::read()?;

    // Step 3: ensure we have a connection choice (default to "plan" for codebuddy)
    if creds
        .codebuddy
        .as_ref()
        .and_then(|c| c.connection.as_deref())
        .is_none()
    {
        let provider = creds.codebuddy.get_or_insert_with(Default::default);
        provider.connection = Some("plan".to_string());
        crate::config::write(&creds)?;
    }

    // Step 4: launch codebuddy with the correct env vars
    let codebuddy = creds.codebuddy.as_ref().unwrap();
    let api_key = &codebuddy.api_key;
    let gateway_url = super::resolve_gateway_base_url(&creds).await;
    let session_id = reroute.create_session(&creds, "codebuddy").await?;
    


    let repo_entry = crate::git::detect_origin()
        .map(|url| format!("\nx-edgee-repo: {url}"))
        .unwrap_or_default();
    let debug_log_header = util::resolve_debug_log_keypair()?
        .map(|keypair| {
            let headers = keypair.header_values();
            format!("\nx-edgee-debug-pubkey: {}\nx-edgee-debug-salt: {}", headers.pubkey, headers.salt)
        })
        .unwrap_or_default();
    // Through the local proxy when the developer annotates or the organization runs Reflex.
    let reflex = super::org_reflex::OrgProxy::start(&creds, "codebuddy", &gateway_url, "CodeBuddy", &session_id).await;
    let base_url = format!("{}/v1", reflex.base_url());
    let mut cmd = std::process::Command::new(util::resolve_binary("codebuddy"));
    cmd.env("EDGEE_SESSION_ID", &session_id);
    cmd.env("EDGEE_ORG_SLUG", creds.org_slug.as_deref().unwrap_or_default());
    cmd.env("CODEBUDDY_BASE_URL", &base_url);
    cmd.env(
        "CODEBUDDY_CUSTOM_HEADERS",
        format!(
            "x-edgee-api-key: {api_key}\nx-edgee-session-id: {session_id}{repo_entry}{debug_log_header}"
        ),
    );
    // Org plugins. CodeBuddy documents CODEBUDDY_PLUGIN_DIRS as the env-var form
    // of `--plugin-dir` and reads Claude Code's bundle format, so it receives the
    // byte-identical tree — nothing is written into the user's ~/.codebuddy.
    let plugins = plugins::sync_for_target(&creds, plugins::Target::Codebuddy).await;
    if !plugins.plugin_dirs.is_empty() {
        // Colon-separated, per CodeBuddy's own documentation.
        let dirs = plugins
            .plugin_dirs
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(":");
        cmd.env("CODEBUDDY_PLUGIN_DIRS", dirs);
    }
    plugins::report_launch(&plugins);

    cmd.args(&opts.args);

    if super::preview::enabled() {
        super::preview::emit(&cmd);
    }

    let status = cmd.status().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            anyhow::anyhow!(
                "CodeBuddy is not installed. Install it from https://cnb.cool/codebuddy/codebuddy-code"
            )
        } else {
            anyhow::anyhow!(e)
        }
    })?;

    super::print_session_stats(&creds, &session_id, "CodeBuddy").await;

    // `process::exit` runs no destructor: stop the Reflex proxy first.
    drop(reflex);
    if let Some(code) = status.code() {
        std::process::exit(code);
    }

    Ok(())
}
