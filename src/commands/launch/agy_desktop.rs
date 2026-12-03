//! `edgee launch agy-desktop`: the Antigravity desktop app on the user's Google plan.
//!
//! The app's model calls come from its bundled `language_server`, the same Go
//! Code Assist client as the `agy` CLI. Electron spawns it with its own environment
//! merged with the login shell's, which keeps `HTTPS_PROXY` and `SSL_CERT_DIR`, so the
//! `relay agy` wiring reaches it unchanged and nothing in the app is patched.
//! Verified with Antigravity 2.37.0 on Linux: control-plane calls passed through, and
//! `v1internal:streamGenerateContent` was rerouted to the gateway and streamed back.

use std::path::PathBuf;

use anyhow::Result;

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
    // Resolve before login so unsupported platforms and missing installs fail early.
    binary()?;
    crate::commands::relay::run_for_agent_with_args("agy-desktop", &opts.args, reroute).await
}
