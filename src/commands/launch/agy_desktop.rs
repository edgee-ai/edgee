//! Launch Antigravity in enterprise gateway mode; `edgee relay agy-desktop`
//! remains the separate path for a Google-plan session.

use std::path::PathBuf;

use anyhow::{Context, Result};

#[derive(Debug, clap::Parser)]
#[command(disable_help_flag = true)]
pub struct Options {
    /// Arguments forwarded to the Antigravity app
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub args: Vec<String>,
}

pub(crate) fn binary() -> Result<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        // [INFERENCE] Electron names the bundle executable after the product.
        let mut candidates = vec![PathBuf::from(
            "/Applications/Antigravity.app/Contents/MacOS/Antigravity",
        )];
        if let Some(home) = std::env::var_os("HOME") {
            candidates.push(
                PathBuf::from(home).join("Applications/Antigravity.app/Contents/MacOS/Antigravity"),
            );
        }
        candidates.into_iter().find(|path| path.is_file()).ok_or_else(|| {
            anyhow::anyhow!("Antigravity not found. Install it from https://antigravity.google in /Applications or ~/Applications.")
        })
    }
    #[cfg(target_os = "linux")]
    {
        super::util::find_binary("antigravity").ok_or_else(|| {
            anyhow::anyhow!("Antigravity not found on PATH. Install it from https://antigravity.google, or link the `antigravity` binary from its folder into a directory on PATH.")
        })
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    anyhow::bail!("`edgee launch agy-desktop` runs on macOS and Linux only. Use `edgee launch agy` for the CLI on your Edgee key.")
}

pub async fn run(opts: Options, reroute: &super::reroute::Reroute) -> Result<()> {
    super::agy::launch_desktop(binary()?, opts.args, reroute).await
}

pub(super) async fn run_app(
    cmd: std::process::Command,
    creds: &crate::config::Profile,
    session_id: &str,
    reflex: super::org_reflex::OrgProxy,
) -> Result<()> {
    if super::preview::enabled() {
        super::preview::note("Edgee MCP tools are not registered for the desktop app.");
        super::preview::emit(&cmd);
    }
    eprintln!("Launching Antigravity with Edgee models on your Edgee key. For your Google plan, use `edgee relay agy-desktop`.");
    let mut child = tokio::process::Command::from(cmd)
        .kill_on_drop(true)
        .spawn()
        .context("Starting Antigravity; check that the desktop app is installed")?;
    let started = std::time::Instant::now();
    let status = tokio::select! {
        status = child.wait() => status.context("Waiting for Antigravity")?,
        _ = tokio::signal::ctrl_c() => {
            child.kill().await.context("Closing Antigravity")?;
            // `process::exit` runs no destructor: stop the Reflex proxy first.
            drop(reflex);
            std::process::exit(130);
        }
    };
    anyhow::ensure!(
        !status.success() || started.elapsed() >= std::time::Duration::from_millis(1500),
        "Antigravity exited immediately. Quit any existing instance completely, then rerun `edgee launch agy-desktop`."
    );
    super::print_session_stats(creds, session_id, "Antigravity desktop").await;
    drop(reflex);
    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }
    Ok(())
}
