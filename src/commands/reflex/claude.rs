//! `edgee reflex claude`: Claude Code with Reflex picking the model and effort of each turn, all on
//! this machine.
//!
//! Nothing here calls Edgee: no login, no key, no gateway, no update check. Claude Code signs in and
//! talks to Anthropic as it does on its own. The model comes from Hugging Face the first time, once
//! the developer agrees. Reflex's daemon labels each message on its Unix socket, and the bundled mod
//! (`mods/reflex`) asks it and applies the choice inside Claude Code.

use std::ffi::OsString;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use console::style;

use crate::commands::launch::claude_mods;
use crate::commands::launch::util::resolve_binary;
use crate::reflex::{self, daemon, SessionDevice};

/// The daemon's socket, for the mod.
const DAEMON_VARIABLE: &str = "EDGEE_REFLEX_DAEMON";

/// How long a launch waits for the model to load. The first turn is the one whose model costs
/// nothing to choose, so it is worth a short wait; past it the session starts without.
const READY_WAIT: Duration = Duration::from_secs(20);

pub async fn run(args: Vec<String>) -> Result<()> {
    if SessionDevice::from_env()?.resolve()?.is_none() {
        bail!(
            "Reflex is off ({}=off). Unset it to use `edgee reflex claude`.",
            SessionDevice::VARIABLE
        );
    }
    let claude = resolve_binary("claude");
    let mod_dir = claude_mods::prepare_reflex(&claude)?;
    let bundle = installed_model().await?;

    let lease = uuid::Uuid::new_v4().to_string();
    let joined = daemon::ensure(&bundle, &lease, 0).await?;
    let socket = daemon::socket()?;
    if !joined.status.is_ready() {
        wait_until_ready(&socket).await?;
    }
    if let Some(shared) = &joined.shared {
        eprintln!("  {} {shared}", style("Reflex:").dim());
    }
    eprintln!(
        "  {} picks each turn's model on this machine's {}. Requests go straight to Anthropic. `/reflex` in the session.",
        style("Reflex:").dim(),
        joined.status.device
    );
    let keep_alive = tokio::spawn(daemon::keep_alive(bundle, lease));

    let vars: Vec<OsString> = std::env::vars_os().map(|(name, _)| name).collect();
    let base_url = std::env::var("ANTHROPIC_BASE_URL").ok();
    let mut cmd = Command::new(&claude);
    for name in edgee_variables(&vars, base_url.as_deref()) {
        cmd.env_remove(name);
    }
    cmd.env(DAEMON_VARIABLE, &socket)
        .arg("--plugin-dir")
        .arg(&mod_dir)
        .args(&args);
    let status = cmd.status().context("Starting Claude Code")?;
    keep_alive.abort();
    // As a shell reports it: a signal's number past 128.
    use std::os::unix::process::ExitStatusExt;
    std::process::exit(
        status
            .code()
            .unwrap_or_else(|| 128 + status.signal().unwrap_or(0)),
    );
}

/// The installed model, or the published one, downloaded once the developer agrees.
async fn installed_model() -> Result<PathBuf> {
    if let Ok(bundle) = reflex::default_bundle() {
        return Ok(bundle);
    }
    if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
        bail!("Reflex Code is not installed. Run `edgee reflex pull` first (1.2 GB, from Hugging Face).");
    }
    let download = dialoguer::Confirm::new()
        .with_prompt("Reflex Code runs on this machine. Download it from Hugging Face (1.2 GB)?")
        .default(true)
        .interact()?;
    if !download {
        bail!("Reflex Code is not installed. `edgee reflex pull` installs it.");
    }
    super::install_default().await
}

async fn wait_until_ready(socket: &Path) -> Result<()> {
    eprintln!("  {} loading its model…", style("Reflex:").dim());
    let until = Instant::now() + READY_WAIT;
    while Instant::now() < until {
        if let Ok(status) = reflex_proxy::daemon::status(socket).await {
            if status.is_ready() {
                return Ok(());
            }
            if status.is_failed() {
                bail!(
                    "Reflex's model did not load: {}. Test it with `edgee reflex check`.",
                    status.error.unwrap_or_default()
                );
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    eprintln!(
        "  {} still loading: your first turns keep the session's model.",
        style("Reflex:").dim()
    );
    Ok(())
}

/// The variables among `names` that would send this session to the Edgee gateway: those `edgee
/// launch claude` sets, when this runs inside such a session or the base URL is Edgee's. A base URL
/// of the developer's own (a company proxy) stays, with its headers.
fn edgee_variables(names: &[OsString], base_url: Option<&str>) -> Vec<OsString> {
    let inside_launch = names.iter().any(|name| name == "EDGEE_SESSION_ID");
    let edgee_url = base_url
        .and_then(|url| reqwest::Url::parse(url).ok())
        .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
        .is_some_and(|host| host == "edgee.ai" || host.ends_with(".edgee.ai"));
    names
        .iter()
        .filter(|name| {
            let name = name.to_string_lossy();
            match name.as_ref() {
                "ANTHROPIC_BASE_URL"
                | "ANTHROPIC_CUSTOM_HEADERS"
                | "ANTHROPIC_AUTH_TOKEN"
                | "_CLAUDE_CODE_ASSUME_FIRST_PARTY_BASE_URL" => inside_launch || edgee_url,
                "EDGEE_SESSION_ID"
                | "EDGEE_CLI_PATH"
                | "EDGEE_ORG_ID"
                | "EDGEE_ORG_SLUG"
                | "EDGEE_CONSOLE_API_URL"
                | "EDGEE_REFLEX_SOCKET"
                | "EDGEE_ANNOTATE" => true,
                _ => false,
            }
        })
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn removed(names: &[&str], base_url: Option<&str>) -> Vec<String> {
        let names: Vec<OsString> = names.iter().map(OsString::from).collect();
        edgee_variables(&names, base_url)
            .into_iter()
            .map(|name| name.into_string().unwrap())
            .collect()
    }

    #[test]
    fn a_session_inside_edgee_launch_leaves_the_gateway() {
        let names = [
            "PATH",
            "EDGEE_SESSION_ID",
            "ANTHROPIC_BASE_URL",
            "ANTHROPIC_CUSTOM_HEADERS",
        ];
        // The launch's local proxy: not an Edgee host by name.
        assert_eq!(removed(&names, Some("http://127.0.0.1:5123")), names[1..]);
    }

    #[test]
    fn an_edgee_base_url_goes_and_the_developers_own_stays() {
        let names = ["ANTHROPIC_BASE_URL", "ANTHROPIC_AUTH_TOKEN"];
        assert_eq!(removed(&names, Some("https://api.edgee.ai/v1")), names);
        assert!(removed(&names, Some("https://llm.example.com")).is_empty());
        assert!(removed(&names, Some("https://notedgee.ai")).is_empty());
        assert!(removed(&["ANTHROPIC_API_KEY"], None).is_empty());
    }

    #[test]
    fn claudes_own_flags_reach_claude() {
        use clap::Parser;

        let parsed = crate::Options::try_parse_from([
            "edgee", "reflex", "claude", "-p", "hi", "--help", "--model", "opus",
        ])
        .unwrap();
        let shown = format!("{:?}", parsed.command);
        assert!(
            shown.contains(r#"["-p", "hi", "--help", "--model", "opus"]"#),
            "{shown}"
        );
    }
}
