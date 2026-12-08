//! `edgee launch <target>` — public entry points for coding agents and apps.
//!
//! Naming rules for targets (CLI vs apps, suffixes, provider keys vs transport)
//! live in [`README.md`](README.md) in this directory. Read that before adding
//! a new agent.

pub mod agy;
pub mod agy_desktop;
pub mod claude;
pub mod claude_desktop;
pub(crate) mod claude_plan;
mod claude_mods;
pub mod codebuddy;
mod mcp;
pub mod codex;
mod codex_catalog;
mod codex_config;
mod preflight;
pub(crate) mod preview;
pub mod codex_desktop;
pub mod copilot_cli;
pub mod copilot_desktop;
pub mod copilot_xcode;
pub mod android_studio;
pub mod intellij;
pub mod phpstorm;
pub mod crush;
pub mod cursor;
pub mod copilot_vscode;
pub mod deepseek;
pub mod kimi;
pub mod kilo;
pub mod opencode;
pub mod omp;
pub mod pi;
pub(crate) mod reroute;
pub(crate) mod util;

use anyhow::Result;
use console::style;

use super::util::session_log;

#[derive(Debug, clap::Subcommand)]
enum Command {
    /// Claude Code CLI
    #[command(next_help_heading = "CLI agents")]
    Claude(claude::Options),
    /// Codex CLI
    Codex(codex::Options),
    /// OpenCode CLI
    #[command(name = "opencode")]
    OpenCode(opencode::Options),
    /// CodeBuddy CLI
    #[command(name = "codebuddy")]
    CodeBuddy(codebuddy::Options),
    /// Crush CLI
    Crush(crush::Options),
    /// Pi CLI
    Pi(pi::Options),
    /// Oh My Pi CLI
    Omp(omp::Options),
    /// DeepSeek Harness (dsh)
    Deepseek(deepseek::Options),
    /// Kimi Code CLI
    Kimi(kimi::Options),
    /// Kilo Code CLI
    Kilo(kilo::Options),
    /// Antigravity CLI
    Agy(agy::Options),
    /// GitHub Copilot CLI
    #[command(name = "copilot-cli")]
    CopilotCli(copilot_cli::Options),
    /// Cursor IDE
    #[command(next_help_heading = "Apps & editors")]
    Cursor(cursor::Options),
    /// GitHub Copilot in VS Code
    #[command(name = "copilot-vscode", alias = "vscode-copilot")]
    CopilotVscode(copilot_vscode::Options),
    /// GitHub Copilot in IntelliJ IDEA
    #[command(name = "intellij")]
    Intellij(intellij::Options),
    /// GitHub Copilot in PHPStorm
    #[command(name = "phpstorm")]
    Phpstorm(phpstorm::Options),
    /// GitHub Copilot in Android Studio
    #[command(name = "android-studio")]
    AndroidStudio(android_studio::Options),
    /// GitHub Copilot desktop app (macOS)
    #[command(name = "copilot-desktop")]
    CopilotDesktop(copilot_desktop::Options),
    /// Antigravity desktop app (on your Edgee key)
    #[command(name = "agy-desktop")]
    AgyDesktop(agy_desktop::Options),
    /// GitHub Copilot in Xcode (macOS, Xcode 27.3+)
    #[command(name = "copilot-xcode", alias = "xcode-copilot")]
    CopilotXcode(copilot_xcode::Options),
    /// Claude Desktop app
    #[command(name = "claude-desktop")]
    ClaudeDesktop(claude_desktop::Options),
    /// ChatGPT desktop app
    #[command(name = "codex-desktop", visible_aliases = ["chatgpt-desktop", "chatgpt"])]
    CodexDesktop(codex_desktop::Options),
}

#[derive(Debug, clap::Parser)]
pub struct Options {
    /// Print the config this launch would inject into the agent (command, args,
    /// env, generated files), then exit without starting it or changing anything.
    /// Goes before the target: `edgee launch --print-config claude`.
    #[arg(long)]
    print_config: bool,
    /// With --print-config: print API keys and tokens in full instead of masked.
    #[arg(long, requires = "print_config")]
    show_secrets: bool,
    /// With --print-config: also copy the printout to the clipboard.
    #[arg(long, requires = "print_config")]
    copy: bool,
    #[command(flatten)]
    reroute: reroute::Options,
    #[command(subcommand)]
    command: Command,
}

pub async fn run(opts: Options) -> anyhow::Result<()> {
    if opts.reroute.passthrough_mode && matches!(opts.command, Command::Cursor(_)) {
        anyhow::bail!("Direct Cursor launch has no per-launch session ID. Use `edgee relay --passthrough cursor` or turn on Pass-through mode for the organization.");
    }
    preflight::check(&opts.command)?;
    if opts.print_config {
        preview::enable(target_name(&opts.command), opts.show_secrets, opts.copy);
    }
    if opts.reroute.target.is_some() && matches!(opts.command, Command::Cursor(_)) {
        anyhow::bail!(
            "Cursor launch does not attach a session ID. Choose another launch target to use --reroute."
        );
    }
    let reroute = &opts.reroute.resolve().await?;
    match opts.command {
        Command::Claude(o) => claude::run(o, reroute).await,
        Command::CodeBuddy(o) => codebuddy::run(o, reroute).await,
        Command::Codex(o) => codex::run(o, reroute).await,
        Command::OpenCode(o) => opencode::run(o, reroute).await,
        Command::Crush(o) => crush::run(o, reroute).await,
        Command::Pi(o) => pi::run(o, reroute).await,
        Command::Omp(o) => omp::run(o, reroute).await,
        Command::Deepseek(o) => deepseek::run(o, reroute).await,
        Command::Kimi(o) => kimi::run(o, reroute).await,
        Command::Kilo(o) => kilo::run(o, reroute).await,
        Command::Agy(o) => agy::run(o, reroute).await,
        Command::CopilotCli(o) => copilot_cli::run(o, reroute).await,
        Command::Intellij(o) => intellij::run(o, reroute).await,
        Command::Phpstorm(o) => phpstorm::run(o, reroute).await,
        Command::AndroidStudio(o) => android_studio::run(o, reroute).await,
        Command::CopilotDesktop(o) => copilot_desktop::run(o, reroute).await,
        Command::AgyDesktop(o) => agy_desktop::run(o, reroute).await,
        Command::CopilotXcode(o) => copilot_xcode::run(o, reroute).await,
        Command::Cursor(o) => cursor::run(o).await,
        Command::CopilotVscode(o) => copilot_vscode::run(o, reroute).await,
        Command::ClaudeDesktop(o) => claude_desktop::run(o, reroute).await,
        Command::CodexDesktop(o) => codex_desktop::run(o, reroute).await,
    }
}

/// The public `edgee launch` name of a target, as the user types it.
fn target_name(command: &Command) -> &'static str {
    match command {
        Command::Claude(_) => "claude",
        Command::Codex(_) => "codex",
        Command::OpenCode(_) => "opencode",
        Command::CodeBuddy(_) => "codebuddy",
        Command::Crush(_) => "crush",
        Command::Pi(_) => "pi",
        Command::Omp(_) => "omp",
        Command::Deepseek(_) => "deepseek",
        Command::Kimi(_) => "kimi",
        Command::Kilo(_) => "kilo",
        Command::Agy(_) => "agy",
        Command::CopilotCli(_) => "copilot-cli",
        Command::Cursor(_) => "cursor",
        Command::CopilotVscode(_) => "copilot-vscode",
        Command::Intellij(_) => "intellij",
        Command::Phpstorm(_) => "phpstorm",
        Command::AndroidStudio(_) => "android-studio",
        Command::CopilotDesktop(_) => "copilot-desktop",
        Command::AgyDesktop(_) => "agy-desktop",
        Command::CopilotXcode(_) => "copilot-xcode",
        Command::ClaudeDesktop(_) => "claude-desktop",
        Command::CodexDesktop(_) => "codex-desktop",
    }
}

/// Prints the end-of-session summary — but only when the session has something
/// to show. A launch that exited without sending anything through the gateway
/// (agent started and quit, wrong key, offline) prints nothing at all.
async fn print_session_stats(
    creds: &crate::config::Credentials,
    session_id: &str,
    tool_name: &str,
) {
    let stats = match fetch_stats(creds, session_id).await {
        Ok(Some(stats)) if stats.has_activity() => Some(stats),
        // Session unknown to the gateway, or recorded zero traffic.
        Ok(_) => return,
        // Couldn't find out — still point at the console.
        Err(_) => None,
    };

    let logs_url = match stats.as_ref().map(|stats| stats.session_id.as_str()).filter(|id| !id.is_empty()) {
        Some(native_id) => session_log::logs_url_for_session(creds, native_id),
        None => crate::config::console_launch_session_url(creds.org_slug.as_deref(), session_id),
    };
    let logs_url = match logs_url {
        Ok(url) => url,
        Err(error) => {
            eprintln!("Failed to build session URL: {error}");
            return;
        }
    };

    println!();
    println!(
        "  {} {}",
        style("Session ended.").bold(),
        style(format!("Thanks for using Edgee + {}!", tool_name)).dim()
    );

    let Some(stats) = stats else {
        println!(
            "  {} {}",
            style("View your usage & compression stats at").dim(),
            style(&logs_url).cyan().underlined()
        );
        println!();
        return;
    };

    match session_log::build_session_log_entry(
        session_id,
        tool_name,
        logs_url.clone(),
        stats.clone(),
    ) {
        Ok(entry) => {
            let _ = session_log::store_session_log(&entry);
            session_log::render_session_stats(&entry, None);
        }
        Err(_) => {
            let fallback = session_log::SessionLogEntry {
                session_id: session_id.to_string(),
                tool_name: tool_name.to_string(),
                ended_at: "unknown".to_string(),
                ended_at_unix: 0,
                logs_url,
                stats,
            };
            session_log::render_session_stats(&fallback, None);
        }
    }
}

/// Best-effort fetch of the active organization.
///
/// Returns `None` when there is no token, no selected org, or the API is
/// unreachable. Every caller treats that as "no server-side config" and falls
/// back to local defaults, so a transient failure never breaks a launch.
pub async fn fetch_active_org(
    creds: &crate::config::Credentials,
) -> Option<crate::api::Organization> {
    let token = creds.user_token.as_deref().filter(|t| !t.is_empty())?;
    let org_id = creds.org_id.as_deref().filter(|o| !o.is_empty())?;
    let client = crate::api::ApiClient::new(token).ok()?;
    client.get_organization(org_id).await.ok()
}

/// Whether Edgee MCP injection is off for this launch, with the org already
/// fetched (or `None`).
///
/// Precedence (highest first):
/// 1. `EDGEE_MCP_INJECTION_DISABLED` env var — the explicit, ephemeral escape
///    hatch, and the only way to re-enable injection when the org turned it off.
/// 2. The org's console-configured `mcp_injection_disabled` — an admin decision
///    that binds members, so it deliberately outranks the local profile.
/// 3. Not disabled.
///
/// Note this is the inverse of [`gateway_base_url_with_org`], where the local
/// profile beats the org: the gateway URL is a user's own plumbing, whereas MCP
/// injection is org policy. The member's own `enable_mcp` preference still
/// applies underneath — it can decline injection, but cannot force it on
/// against the org.
pub fn mcp_injection_disabled_with_org(org: Option<&crate::api::Organization>) -> bool {
    if let Some(env_disabled) = crate::config::mcp_injection_disabled_env_override() {
        return env_disabled;
    }

    org.is_some_and(|o| o.mcp_injection_disabled)
}

/// An agent whose own login the console can tell the CLI to skip.
#[derive(Clone, Copy)]
pub enum LoginAgent {
    Claude,
    Codex,
}

/// Whether `agent` runs on the Edgee key alone for this launch, without asking
/// for its own Claude or ChatGPT login, with the org already fetched (or `None`).
///
/// Precedence (highest first):
/// 1. `EDGEE_SKIP_AGENT_LOGIN` env var, for every agent and either way, so a member
///    flagged in the console can still use their own subscription for one launch.
/// 2. The caller's own per-agent flag, set per member by an org admin.
/// 3. Off.
pub fn skip_agent_login_with_org(
    org: Option<&crate::api::Organization>,
    agent: LoginAgent,
) -> bool {
    if let Some(env_skip) = crate::config::skip_agent_login_env_override() {
        return env_skip;
    }

    org.is_some_and(|o| match agent {
        LoginAgent::Claude => o.skip_claude_login,
        LoginAgent::Codex => o.skip_codex_login,
    })
}

/// Gateway base URL precedence, with the org already fetched (or `None`).
///
/// Split out of [`resolve_gateway_base_url`] so a caller that needs other
/// fields off the same org (e.g. `mcp_injection_disabled`) can fetch it once
/// and reuse it here instead of issuing a second request.
pub fn gateway_base_url_with_org(org: Option<&crate::api::Organization>) -> String {
    if let Some(env_url) = crate::config::gateway_url_env_override() {
        return env_url;
    }

    if let Some(profile_url) = crate::config::gateway_url_profile_override() {
        return profile_url;
    }

    if let Some(url) = org
        .and_then(|o| o.gateway_url.as_deref())
        .filter(|s| !s.is_empty())
    {
        return url.to_string();
    }

    crate::config::DEFAULT_GATEWAY_URL.to_string()
}

/// Resolves the gateway base URL for a launch.
///
/// Precedence (highest first):
/// 1. `EDGEE_API_URL` env var — the explicit, ephemeral escape hatch (local
///    debugging, incident response).
/// 2. The active profile's persisted `gateway_url` — the user's local choice.
/// 3. The org's console-configured `gateway_api_url` — server default when the
///    user hasn't set anything locally.
/// 4. The built-in default.
///
/// Local overrides win over the server value; the server only fills in when the
/// user has no local preference. The org fetch is best-effort: any failure
/// falls through to the next source so launch never breaks (offline, no org
/// selected, or no configured gateway). A local override short-circuits before
/// the fetch, so the network is only touched when the org value could matter.
pub async fn resolve_gateway_base_url(creds: &crate::config::Credentials) -> String {
    if crate::config::gateway_url_env_override().is_some()
        || crate::config::gateway_url_profile_override().is_some()
    {
        return gateway_base_url_with_org(None);
    }

    gateway_base_url_with_org(fetch_active_org(creds).await.as_ref())
}

/// `Ok(None)` = nothing to report (no credentials, or the gateway has no such
/// session). `Err` = we couldn't ask.
async fn fetch_stats(
    creds: &crate::config::Credentials,
    session_id: &str,
) -> Result<Option<crate::api::SessionStats>> {
    let Some(token) = creds.user_token.as_deref().filter(|t| !t.is_empty()) else {
        return Ok(None);
    };
    let Some(org_id) = creds.org_id.as_deref().filter(|o| !o.is_empty()) else {
        return Ok(None);
    };
    let client = crate::api::ApiClient::new(token)?;
    client.get_session_stats(org_id, session_id).await
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[tokio::test]
    async fn unsupported_passthrough_direct_launches_fail_before_preflight_or_authentication() {
        for target in ["cursor"] {
            let opts = crate::Options::try_parse_from(["edgee", "launch", "--passthrough", target]).unwrap();
            let crate::commands::Command::Launch(launch) = opts.command else { panic!("wrong command") };
            let error = run(launch).await.unwrap_err().to_string();
            assert!(error.contains(&format!("edgee relay --passthrough {target}")));
        }
    }

    #[test]
    fn passthrough_flags_are_launch_scoped_and_preserve_agent_arguments() {
        let opts = crate::Options::try_parse_from([
            "edgee", "launch", "--passthrough", "--passthrough-duration", "1440",
            "claude", "-p", "hello",
        ]).unwrap();
        let crate::commands::Command::Launch(launch) = opts.command else { panic!("wrong command") };
        assert!(launch.reroute.passthrough_mode);
        assert_eq!(launch.reroute.passthrough_duration, Some(1440));
        let Command::Claude(agent) = launch.command else { panic!("wrong target") };
        assert_eq!(agent.args, ["-p", "hello"]);
        assert_eq!(claude_args(&["edgee", "launch", "claude", "--passthrough", "--passthrough-duration", "17"]),
            ["--passthrough", "--passthrough-duration", "17"]);
    }

    #[test]
    fn passthrough_rejects_invalid_duration_missing_flag_and_reroute_combination() {
        for duration in ["0", "1441", "invalid"] {
            assert!(crate::Options::try_parse_from([
                "edgee", "launch", "--passthrough", "--passthrough-duration", duration, "claude",
            ]).is_err());
        }
        assert!(crate::Options::try_parse_from(["edgee", "launch", "--passthrough-duration", "60", "claude"]).is_err());
        assert!(crate::Options::try_parse_from(["edgee", "launch", "--passthrough", "--reroute", "openai/gpt-5", "claude"]).is_err());
        assert!(crate::Options::try_parse_from(["edgee", "relay", "--passthrough-duration", "60", "claude"]).is_err());
        assert!(crate::Options::try_parse_from(["edgee", "relay", "--passthrough", "--passthrough-duration", "60", "cursor"]).is_ok());
    }

    #[test]
    fn reroute_flags_stay_before_the_target() {
        let opts = crate::Options::try_parse_from([
            "edgee",
            "launch",
            "--reroute",
            "openai/gpt-5",
            "--reroute-from",
            "anthropic/claude-sonnet",
            "--reroute-provider",
            "openai",
            "--reroute-effort",
            "low",
            "--reroute-duration",
            "120",
            "claude",
            "-p",
            "hello",
        ])
        .unwrap();
        let crate::commands::Command::Launch(launch) = opts.command else {
            panic!("wrong command")
        };
        assert_eq!(launch.reroute.target.as_deref(), Some("openai/gpt-5"));
        let Command::Claude(agent) = launch.command else {
            panic!("wrong target")
        };
        assert_eq!(agent.args, ["-p", "hello"]);

        for flag in [
            "--reroute",
            "--reroute-from",
            "--reroute-provider",
            "--reroute-effort",
            "--reroute-duration",
        ] {
            assert_eq!(
                claude_args(&["edgee", "launch", "claude", flag, "value"]),
                [flag, "value"]
            );
        }
    }

    #[test]
    fn reroute_requires_target_and_limits_duration() {
        for flag in [
            "--reroute-from",
            "--reroute-provider",
            "--reroute-effort",
            "--reroute-duration",
        ] {
            assert!(
                crate::Options::try_parse_from(["edgee", "launch", flag, "60", "claude"]).is_err()
            );
        }
        for duration in ["0", "1441", "invalid"] {
            assert!(crate::Options::try_parse_from([
                "edgee",
                "launch",
                "--reroute",
                "openai/gpt-5",
                "--reroute-duration",
                duration,
                "claude",
            ])
            .is_err());
        }
    }

    #[tokio::test]
    async fn cursor_rejects_session_reroute_before_setup() {
        let opts = crate::Options::try_parse_from([
            "edgee",
            "launch",
            "--reroute",
            "openai/gpt-5",
            "cursor",
        ])
        .unwrap();
        let crate::commands::Command::Launch(launch) = opts.command else {
            panic!("wrong command")
        };
        assert!(run(launch)
            .await
            .unwrap_err()
            .to_string()
            .contains("does not attach a session ID"));
    }

    /// Users know the app as ChatGPT, not as Codex.
    #[test]
    fn chatgpt_names_launch_codex_desktop() {
        for name in ["codex-desktop", "chatgpt-desktop", "chatgpt"] {
            let opts = crate::Options::try_parse_from(["edgee", "launch", name]).expect("parses");
            let crate::commands::Command::Launch(launch) = opts.command else {
                panic!("wrong command")
            };
            assert!(
                matches!(launch.command, Command::CodexDesktop(_)),
                "{name}"
            );
        }
    }

    fn claude_args(argv: &[&str]) -> Vec<String> {
        let opts = crate::Options::try_parse_from(argv).expect("parses");
        assert!(
            opts.profile.is_none(),
            "edgee consumed a flag meant for the agent: {argv:?}"
        );
        match opts.command {
            crate::commands::Command::Launch(launch) => match launch.command {
                Command::Claude(c) => c.args,
                other => panic!("wrong target: {other:?}"),
            },
            other => panic!("wrong subcommand: {other:?}"),
        }
    }

    // The invariant: everything after the target name belongs to the agent. An
    // edgee flag that is also live on the target wins against the passthrough
    // when the user puts it first, silently swallowing the agent's own flag of
    // that name — `-p/--profile` did exactly that to Claude Code's `-p/--print`,
    // turning `claude -p "my prompt"` into a switch to a profile named
    // "my prompt". So: keep edgee's flags off the targets, and never `global`.
    //
    // `--relay` is the one exception still declared on a target (claude), which
    // is safe only because Claude Code has no flag of that name. The shims pass
    // `--` before the agent's args, so even that one cannot be shadowed there.
    #[test]
    fn edgee_flags_do_not_shadow_agent_flags() {
        for flag in ["-p", "--profile"] {
            assert_eq!(
                claude_args(&["edgee", "launch", "claude", flag, "my prompt"]),
                [flag, "my prompt"],
            );
        }
    }

    fn kilo_args(argv: &[&str]) -> Vec<String> {
        let opts = crate::Options::try_parse_from(argv).expect("parses");
        assert!(
            opts.profile.is_none(),
            "edgee consumed a flag meant for the agent: {argv:?}"
        );
        match opts.command {
            crate::commands::Command::Launch(launch) => match launch.command {
                Command::Kilo(c) => c.args,
                other => panic!("wrong target: {other:?}"),
            },
            other => panic!("wrong subcommand: {other:?}"),
        }
    }

    fn agy_args(argv: &[&str]) -> Vec<String> {
        let opts = crate::Options::try_parse_from(argv).expect("parses");
        assert!(
            opts.profile.is_none(),
            "edgee consumed a flag meant for the agent: {argv:?}"
        );
        match opts.command {
            crate::commands::Command::Launch(launch) => match launch.command {
                Command::Agy(c) => c.args,
                other => panic!("wrong target: {other:?}"),
            },
            other => panic!("wrong subcommand: {other:?}"),
        }
    }

    // Issue #222: `edgee launch agy -c` used to fail with "unrecognized
    // subcommand". `-c` is agy's `--continue`, and like `-p/--print` and
    // `--model` it must reach agy untouched.
    #[test]
    fn agy_passes_agent_flags_through_verbatim() {
        assert_eq!(agy_args(&["edgee", "launch", "agy", "-c"]), ["-c"]);
        assert_eq!(
            agy_args(&["edgee", "launch", "agy", "--model", "google/gemini-3-pro", "-p", "my prompt"]),
            ["--model", "google/gemini-3-pro", "-p", "my prompt"],
        );
        assert_eq!(agy_args(&["edgee", "launch", "agy", "--", "-c"]), ["-c"]);
    }

    fn pi_args(argv: &[&str]) -> Vec<String> {
        let opts = crate::Options::try_parse_from(argv).expect("parses");
        match opts.command {
            crate::commands::Command::Launch(launch) => match launch.command {
                Command::Pi(c) => c.args,
                other => panic!("wrong target: {other:?}"),
            },
            other => panic!("wrong subcommand: {other:?}"),
        }
    }

    fn omp_args(argv: &[&str]) -> Vec<String> {
        let opts = crate::Options::try_parse_from(argv).expect("parses");
        match opts.command {
            crate::commands::Command::Launch(launch) => match launch.command {
                Command::Omp(c) => c.args,
                other => panic!("wrong target: {other:?}"),
            },
            other => panic!("wrong subcommand: {other:?}"),
        }
    }

    // `kilo` declares no flags of its own, so every flag Kilo Code owns reaches
    // it untouched — including the short ones most likely to collide with a
    // future edgee flag (`-m/--model`, `-c/--continue`, `-s/--session`).
    #[test]
    fn kilo_passes_agent_flags_through_verbatim() {
        assert_eq!(
            kilo_args(&["edgee", "launch", "kilo", "-m", "edgee/openai/gpt-5"]),
            ["-m", "edgee/openai/gpt-5"],
        );
        assert_eq!(kilo_args(&["edgee", "launch", "kilo", "-c"]), ["-c"]);
        for flag in ["-p", "--profile"] {
            assert_eq!(
                kilo_args(&["edgee", "launch", "kilo", flag, "my prompt"]),
                [flag, "my prompt"],
            );
        }
    }

    // The launcher itself adds `-e`/`--skill`; the user's own flags, including
    // Pi's `-e` and `-ne`, must still arrive untouched and in order.
    #[test]
    fn pi_passes_agent_flags_through_verbatim() {
        assert_eq!(
            pi_args(&[
                "edgee", "launch", "pi", "-e", "./ext", "-ne", "-p", "my prompt", "--model", "edgee/x"
            ]),
            ["-e", "./ext", "-ne", "-p", "my prompt", "--model", "edgee/x"]
        );
    }

    #[test]
    fn omp_passes_agent_flags_through_verbatim() {
        assert_eq!(
            omp_args(&["edgee", "launch", "omp", "--model", "openai/gpt-5", "-p"]),
            ["--model", "openai/gpt-5", "-p"]
        );
    }

    // Both at once: edgee's `-p` ahead of the target and the agent's own `-p`
    // after it. This is the combination `global = true` made unrepresentable.
    #[test]
    fn edgee_and_agent_can_both_use_dash_p() {
        let opts = crate::Options::try_parse_from([
            "edgee", "-p", "staging", "launch", "claude", "-p", "my prompt",
        ])
        .expect("parses");
        assert_eq!(opts.profile.as_deref(), Some("staging"));

        match opts.command {
            crate::commands::Command::Launch(launch) => match launch.command {
                Command::Claude(c) => assert_eq!(c.args, ["-p", "my prompt"]),
                other => panic!("wrong target: {other:?}"),
            },
            other => panic!("wrong subcommand: {other:?}"),
        }
    }

    // The `--` the shims emit is consumed by clap, not forwarded to the agent.
    #[test]
    fn shim_separator_is_not_forwarded_to_the_agent() {
        assert_eq!(claude_args(&["edgee", "launch", "claude", "--"]), [] as [String; 0]);
        assert_eq!(
            claude_args(&["edgee", "launch", "claude", "--", "-p", "my prompt"]),
            ["-p", "my prompt"],
        );
    }

    #[test]
    fn intellij_preserves_project_paths_and_flags() {
        for argv in [
            vec!["edgee", "launch", "intellij", "-p", "my project", "--help"],
            vec!["edgee", "launch", "intellij", "--", "-p", "my project", "--help"],
        ] {
            let opts = crate::Options::try_parse_from(argv).expect("parses");
            assert!(opts.profile.is_none());
            match opts.command {
                crate::commands::Command::Launch(launch) => match launch.command {
                    Command::Intellij(c) => assert_eq!(c.args, ["-p", "my project", "--help"]),
                    other => panic!("wrong target: {other:?}"),
                },
                other => panic!("wrong command: {other:?}"),
            }
        }
    }

    #[test]
    fn phpstorm_preserves_project_paths_and_flags() {
        for argv in [
            vec!["edgee", "launch", "phpstorm", "-p", "my project", "--help"],
            vec!["edgee", "launch", "phpstorm", "--", "-p", "my project", "--help"],
        ] {
            let opts = crate::Options::try_parse_from(argv).expect("parses");
            assert!(opts.profile.is_none());
            match opts.command {
                crate::commands::Command::Launch(launch) => match launch.command {
                    Command::Phpstorm(c) => assert_eq!(c.args, ["-p", "my project", "--help"]),
                    other => panic!("wrong target: {other:?}"),
                },
                other => panic!("wrong command: {other:?}"),
            }
        }
    }

    #[test]
    fn android_studio_preserves_project_paths_and_flags() {
        for argv in [
            vec!["edgee", "launch", "android-studio", "-p", "my project", "--help"],
            vec!["edgee", "launch", "android-studio", "--", "-p", "my project", "--help"],
        ] {
            let opts = crate::Options::try_parse_from(argv).expect("parses");
            assert!(opts.profile.is_none());
            match opts.command {
                crate::commands::Command::Launch(launch) => match launch.command {
                    Command::AndroidStudio(c) => assert_eq!(c.args, ["-p", "my project", "--help"]),
                    other => panic!("wrong target: {other:?}"),
                },
                other => panic!("wrong command: {other:?}"),
            }
        }
    }

    #[test]
    fn copilot_desktop_preserves_app_arguments() {
        let opts = crate::Options::try_parse_from([
            "edgee", "launch", "copilot-desktop", "-p", "project", "--help",
        ]).expect("parses");
        assert!(opts.profile.is_none());
        match opts.command {
            crate::commands::Command::Launch(launch) => match launch.command {
                Command::CopilotDesktop(c) => assert_eq!(c.args, ["-p", "project", "--help"]),
                other => panic!("wrong target: {other:?}"),
            },
            other => panic!("wrong command: {other:?}"),
        }
    }

    #[test]
    fn agy_desktop_preserves_app_arguments() {
        let opts = crate::Options::try_parse_from(["edgee", "launch", "agy-desktop", "-p", "x"])
            .expect("parses");
        assert!(opts.profile.is_none());
        match opts.command {
            crate::commands::Command::Launch(launch) => match launch.command {
                Command::AgyDesktop(c) => assert_eq!(c.args, ["-p", "x"]),
                other => panic!("wrong target: {other:?}"),
            },
            other => panic!("wrong command: {other:?}"),
        }
    }

    #[test]
    fn copilot_xcode_preserves_project_arguments() {
        let opts = crate::Options::try_parse_from([
            "edgee", "launch", "copilot-xcode", "MyApp.xcodeproj", "-h",
        ]).expect("parses");
        match opts.command {
            crate::commands::Command::Launch(launch) => match launch.command {
                Command::CopilotXcode(c) => assert_eq!(c.args, ["MyApp.xcodeproj", "-h"]),
                other => panic!("wrong target: {other:?}"),
            },
            other => panic!("wrong command: {other:?}"),
        }
    }

    fn copilot_cli_args(argv: &[&str]) -> Vec<String> {
        let opts = crate::Options::try_parse_from(argv).expect("parses");
        assert!(
            opts.profile.is_none(),
            "edgee consumed a flag meant for the agent: {argv:?}"
        );
        match opts.command {
            crate::commands::Command::Launch(launch) => match launch.command {
                Command::CopilotCli(c) => c.args,
                other => panic!("wrong target: {other:?}"),
            },
            other => panic!("wrong subcommand: {other:?}"),
        }
    }

    // `copilot-cli` relays through the local proxy but the flags after the target
    // still belong to the agent and must reach the `copilot` binary unchanged —
    // like the other TUI targets, no edgee flag (nor `-p/--profile`) may swallow
    // one of theirs.
    #[test]
    fn copilot_cli_passes_agent_flags_through_verbatim() {
        assert_eq!(
            copilot_cli_args(&["edgee", "launch", "copilot-cli", "--yolo"]),
            ["--yolo"],
        );
        assert_eq!(
            copilot_cli_args(&["edgee", "launch", "copilot-cli", "-p", "my prompt"]),
            ["-p", "my prompt"],
        );
        assert_eq!(
            copilot_cli_args(&["edgee", "launch", "copilot-cli", "--", "--yolo"]),
            ["--yolo"],
        );
    }

    #[test]
    fn deepseek_preserves_agent_arguments() {
        for args in [
            vec!["web", "--no-open"],
            vec!["--profile", "custom", "-p", "prompt"],
            vec!["headless", "task", "--help"],
        ] {
            let argv = [vec!["edgee", "launch", "deepseek"], args.clone()].concat();
            let opts = crate::Options::try_parse_from(argv).expect("parses");
            assert!(opts.profile.is_none());
            match opts.command {
                crate::commands::Command::Launch(launch) => match launch.command {
                    Command::Deepseek(c) => assert_eq!(c.args, args),
                    other => panic!("wrong target: {other:?}"),
                },
                other => panic!("wrong command: {other:?}"),
            }
        }
    }

    #[test]
    fn print_config_flags_go_before_the_target() {
        let opts = crate::Options::try_parse_from([
            "edgee", "launch", "--print-config", "--copy", "--show-secrets", "claude", "--copy",
        ])
        .expect("parses");
        let crate::commands::Command::Launch(launch) = opts.command else {
            panic!("wrong command")
        };
        assert!(launch.print_config && launch.copy && launch.show_secrets);
        match launch.command {
            Command::Claude(c) => assert_eq!(c.args, ["--copy"], "after the target, it is claude's"),
            other => panic!("wrong target: {other:?}"),
        }
        for flag in ["--copy", "--show-secrets"] {
            assert!(
                crate::Options::try_parse_from(["edgee", "launch", flag, "claude"]).is_err(),
                "{flag} needs --print-config"
            );
        }
    }

    #[test]
    fn edgee_flags_still_work_ahead_of_the_target() {
        let opts = crate::Options::try_parse_from(["edgee", "-p", "dev", "launch", "claude"])
            .expect("parses");
        assert_eq!(opts.profile.as_deref(), Some("dev"));
    }
}
