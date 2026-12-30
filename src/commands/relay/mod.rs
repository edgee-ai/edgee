//! `edgee relay` — a local MITM proxy that logs LLM API traffic and reroutes
//! inference requests through the Edgee gateway.
//!
//! Only CONNECT tunnels to known LLM hosts are MITM-decrypted (with a locally-
//! generated CA) so HTTPS headers and bodies are visible; every other host is
//! blind-tunneled and never decrypted. On the decrypted hosts, requests to
//! inference paths (`/v1/messages`, `/v1/responses`, `/v1/chat/completions`) are
//! rewritten to the Edgee gateway (with `x-edgee-*` auth injected); other paths
//! are forwarded to their original upstream. All decrypted traffic is logged.

mod handler;

use std::ffi::OsString;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use console::style;
use http::uri::{Authority, Scheme};
use http::Uri;
use hudsucker::certificate_authority::RcgenAuthority;
use hudsucker::rustls::crypto::aws_lc_rs;
use hudsucker::Proxy;

use handler::{GatewayTarget, RelayHandler, Sink};

use crate::commands::launch::preview;

/// Canonical relay targets (same public names as `edgee launch`). See
/// `src/commands/launch/README.md` for naming rules.
const TARGETS: &[&str] =
    &["claude", "claude-desktop", "codex", "copilot-desktop", "copilot-xcode", "intellij", "phpstorm", "android-studio", "pi", "omp", "copilot-cli", "copilot-vscode", "cursor", "opencode", "agy", "agy-desktop"];

/// Map a user-supplied agent name (including legacy aliases) to a canonical
/// launch/relay target. Returns `None` for unknown names.
fn canonicalize_target(agent: &str) -> Option<&'static str> {
    match agent {
        "claude" => Some("claude"),
        // Claude Desktop — its own surface of Claude, relayed like the GUI editors.
        "claude-desktop" | "claude_desktop" => Some("claude-desktop"),
        "codex" => Some("codex"),
        "cursor" => Some("cursor"),
        // OpenCode — relayed without replacing the provider selected in the
        // user's config, so subscription-backed credentials remain in use.
        "opencode" => Some("opencode"),
        // GitHub Copilot CLI — relayed (not env-injected) so it keeps using the
        // user's real GitHub OAuth session; see `is_copilot_cli`.
        "copilot-cli" => Some("copilot-cli"),
        "copilot-desktop" => Some("copilot-desktop"),
        // GitHub Copilot in Xcode's coding assistant (Xcode 27.3+).
        "copilot-xcode" | "xcode-copilot" => Some("copilot-xcode"),
        "intellij" => Some("intellij"),
        "phpstorm" => Some("phpstorm"),
        "android-studio" => Some("android-studio"),
        "pi" => Some("pi"),
        "omp" => Some("omp"),
        // Antigravity CLI on the user's own Google account (Code Assist). Its
        // `edgee launch agy` sibling runs agy on the Edgee key instead.
        "agy" => Some("agy"),
        // Antigravity desktop app: its bundled language server is the same Go
        // client as agy, so it relays the same way.
        "agy-desktop" => Some("agy-desktop"),
        // GitHub Copilot in VS Code — canonical name is `copilot-vscode`.
        "copilot-vscode" | "vscode-copilot" | "vscode" | "code" => Some("copilot-vscode"),
        _ => None,
    }
}

/// True for the GitHub Copilot (VS Code) relay target (launches the `code` binary).
fn is_copilot_vscode(agent: &str) -> bool {
    agent == "copilot-vscode"
}

/// True for JetBrains IDEs hosting the GitHub Copilot plugin.
fn is_jetbrains(agent: &str) -> bool {
    matches!(agent, "intellij" | "phpstorm" | "android-studio")
}

/// True for the standalone GitHub Copilot app.
fn is_copilot_desktop(agent: &str) -> bool {
    agent == "copilot-desktop"
}

/// True for Xcode, whose coding assistant spawns a bundled Copilot CLI.
fn is_copilot_xcode(agent: &str) -> bool {
    agent == "copilot-xcode"
}

/// Native macOS apps that run a bundled Copilot CLI as a child process. They are
/// launched from their app bundle and live exactly as long as the relay.
fn is_copilot_app(agent: &str) -> bool {
    is_copilot_desktop(agent) || is_copilot_xcode(agent)
}

/// True for the Copilot CLI, launched directly without a GUI window.
fn is_copilot_cli(agent: &str) -> bool {
    agent == "copilot-cli"
}

/// Copilot surfaces whose network stack needs the dedicated CA in the macOS
/// system keychain. The desktop app runs a bundled Copilot CLI, so both CLI
/// launch targets share the same trust lifecycle as Copilot in VS Code.
fn uses_trusted_copilot_ca(agent: &str) -> bool {
    is_copilot_vscode(agent) || is_copilot_cli(agent) || is_copilot_app(agent)
}

/// True for provider CLIs running with their existing provider configuration in
/// generic passthrough mode and may use GitHub Copilot, so the relay must also
/// intercept the Copilot-only hosts.
fn is_provider_cli(agent: &str) -> bool {
    matches!(agent, "opencode" | "pi" | "omp")
}

fn uses_pi_edgee(agent: &str) -> bool {
    matches!(agent, "pi" | "omp")
}

/// Whether this relay target can produce GitHub Copilot traffic. Provider CLIs are
/// included because Copilot may be selected in the user's existing config.
fn intercepts_copilot_hosts(agent: &str) -> bool {
    is_copilot_cli(agent) || is_copilot_app(agent) || is_jetbrains(agent) || is_copilot_vscode(agent) || is_provider_cli(agent)
}

/// True for the Cursor relay target (launches the `cursor` binary).
fn is_cursor(agent: &str) -> bool {
    agent == "cursor"
}

/// True for the Claude Desktop relay target (launches the Claude app bundle).
fn is_claude_desktop(agent: &str) -> bool {
    agent == "claude-desktop"
}

fn is_agy(agent: &str) -> bool {
    agent == "agy"
}

fn is_agy_desktop(agent: &str) -> bool {
    agent == "agy-desktop"
}

/// Either Antigravity surface: both reach Code Assist from the same Go language
/// server, so they share hosts, CA and key.
fn is_antigravity(agent: &str) -> bool {
    is_agy(agent) || is_agy_desktop(agent)
}

/// Hosts this relay MITMs on top of the always-on inference hosts.
fn extra_intercept_hosts(agent: &str) -> &'static [&'static str] {
    if intercepts_copilot_hosts(agent) {
        handler::COPILOT_ONLY_HOSTS
    } else if is_antigravity(agent) {
        handler::CODE_ASSIST_HOSTS
    } else {
        &[]
    }
}

fn intercepted_hosts(agent: &str) -> Vec<&'static str> {
    let mut hosts = handler::INFERENCE_HOSTS.to_vec();
    hosts.extend(extra_intercept_hosts(agent));
    hosts
}

/// True for GUI editors relayed as passthrough providers (VS Code Copilot,
/// Cursor). These launch their own binary, leave the terminal free (so we
/// announce per-request), and the gateway forwards to the editor's own backend
/// rather than routing through an Edgee provider pipeline.
fn is_gui_editor(agent: &str) -> bool {
    is_copilot_vscode(agent) || is_jetbrains(agent) || is_cursor(agent)
}

/// Whether requests retain the agent's existing provider credentials and must
/// be forwarded to their original upstream by the gateway.
fn uses_upstream_credentials(agent: &str) -> bool {
    is_gui_editor(agent) || is_copilot_cli(agent) || is_copilot_app(agent) || is_provider_cli(agent) || is_antigravity(agent)
}

/// Display name of the GUI editor behind a relay target, for user-facing messages.
/// Only meaningful for [`is_gui_editor`] targets.
fn editor_app_name(agent: &str) -> &'static str {
    if is_cursor(agent) {
        "Cursor"
    } else if agent == "intellij" {
        "IntelliJ IDEA"
    } else if agent == "phpstorm" {
        "PHPStorm"
    } else if agent == "android-studio" {
        "Android Studio"
    } else {
        "VS Code"
    }
}

/// The agent's name on the annotation page.
fn annotated_name(agent: &str) -> &str {
    if is_gui_editor(agent) {
        editor_app_name(agent)
    } else if is_claude_desktop(agent) {
        "Claude"
    } else if is_copilot_app(agent) || is_copilot_cli(agent) {
        "Copilot"
    } else if is_antigravity(agent) {
        "Antigravity"
    } else {
        agent
    }
}

/// How to put Cursor's `cursor` CLI on `PATH` from inside the editor. macOS-only:
/// the other platforms' packages ship the CLI on `PATH`, so the hint would be dead
/// code there.
#[cfg(target_os = "macos")]
const CURSOR_PATH_HINT: &[&str] = &[
    "Not working? `cursor` may not be on your PATH: open the Command Palette",
    "(Cmd+Shift+P) and run \"Install 'cursor' command\".",
];

/// How to put VS Code's `code` CLI on `PATH` from inside the editor. macOS-only,
/// for the same reason as [`CURSOR_PATH_HINT`].
#[cfg(target_os = "macos")]
const VSCODE_PATH_HINT: &[&str] = &[
    "Not working? `code` may not be on your PATH: open the Command Palette",
    "(Cmd+Shift+P), type \"shell command\", and run",
    "\"Shell Command: Install 'code' command in PATH\".",
];

/// macOS installs Cursor / VS Code as app bundles without their CLI on `PATH`
/// (the editors add it themselves from the Command Palette), so `cursor --wait`
/// / `code --wait` fails until the user runs that command. `None` elsewhere —
/// Linux and Windows packages ship the CLI on `PATH` already.
fn macos_cli_path_hint(agent: &str) -> Option<&'static [&'static str]> {
    #[cfg(target_os = "macos")]
    {
        if is_cursor(agent) {
            Some(CURSOR_PATH_HINT)
        } else if is_copilot_vscode(agent) {
            Some(VSCODE_PATH_HINT)
        } else {
            None
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = agent;
        None
    }
}

/// Edgee credentials / console provider key for a **canonical** launch target.
/// Today most targets map 1:1; surfaces of the same product share a key
/// (e.g. `copilot-vscode` → `copilot`).
fn key_provider(target: &str) -> &str {
    match target {
        // Copilot surfaces share one provider key and retain GitHub credentials.
        "copilot-cli" | "copilot-vscode" | "copilot-desktop" | "copilot-xcode" | "intellij" | "phpstorm" | "android-studio" => "copilot",
        "omp" => "pi",
        // Claude Desktop is a dedicated backend agent with its own key/compression
        // (coding_assistant `claude_desktop`), so it maps to its own provider slot
        // rather than sharing the `claude` (Claude Code) key.
        "claude-desktop" => "claude_desktop",
        // Every Antigravity surface (`launch agy` on the Edgee key, `relay agy` and
        // `agy-desktop` on the Google plan) meters under the one Antigravity key.
        "agy" | "agy-desktop" => "antigravity",
        // Future: "claude-vscode" => "claude",
        // Future: "codex-desktop" => "codex",
        other => other,
    }
}

setup_command! {
    #[command(flatten)]
    pub reroute: crate::commands::launch::reroute::Options,
    /// Launch/relay target (claude|claude-desktop|codex|copilot-cli|copilot-desktop|copilot-xcode|intellij|phpstorm|android-studio|copilot-vscode|cursor|opencode|pi|omp|agy|agy-desktop).
    /// Aliases for Copilot-in-VS-Code: vscode-copilot|vscode|code. Launched unless
    /// --no-launch. Omit to run proxy-only with the claude key.
    pub agent: Option<String>,
    /// Don't spawn the agent; just run the proxy (for external clients, e.g. Claude Desktop).
    #[arg(long)]
    pub no_launch: bool,
    /// Port the proxy listens on. Defaults to an OS-assigned available port.
    #[arg(long)]
    pub port: Option<u16>,
    /// Write relayed-traffic logs to this file (appended). If unset, logging is off.
    #[arg(long)]
    pub log_output: Option<PathBuf>,
    /// Remove the target's Edgee relay CA from the system keychain, then exit
    /// (macOS). For example: `relay copilot-cli --untrust`.
    #[arg(long)]
    pub untrust: bool,
    /// Never prompt: fail instead of running interactive login / org selection /
    /// first-run onboarding. For GUI front-ends that drive the relay headlessly.
    #[arg(long)]
    pub non_interactive: bool,
    /// Args forwarded to a spawned CLI agent, after `--` so the relay's own flags
    /// stay reachable (`edgee relay agy -- -c`). `edgee launch <cli-agent>` (e.g.
    /// `copilot-cli`) sets them programmatically.
    #[arg(last = true)]
    pub extra_args: Vec<String>,
}

pub async fn run(opts: Options) -> Result<()> {
    let controls = opts.reroute.resolve().await?;
    run_with_reroute(opts, &controls).await
}

async fn run_with_reroute(
    opts: Options,
    reroute: &crate::commands::launch::reroute::Reroute,
) -> Result<()> {
    let raw = opts.agent.clone().unwrap_or_else(|| "claude".to_string());
    if opts.untrust {
        let agent = canonicalize_target(&raw)
            .ok_or_else(|| anyhow::anyhow!("unknown agent '{raw}' (expected {})", TARGETS.join("|")))?;
        return untrust_ca(agent);
    }
    let agent = canonicalize_target(&raw)
        .ok_or_else(|| anyhow::anyhow!("unknown agent '{raw}' (expected {})", TARGETS.join("|")))?
        .to_string();
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    if is_antigravity(&agent) {
        anyhow::bail!(
            "`edgee relay {agent}` runs on macOS and Linux only. Here, use `edgee launch agy`, which runs agy on your Edgee key."
        );
    }
    if is_cursor(&agent) && !preview::enabled() {
        crate::commands::launch::cursor::restore_for_plan()?;
    }
    // The Edgee provider key backing the gateway reroute. GUI editors (VS Code
    // Copilot, Cursor) map to their own passthrough provider key.
    let provider = key_provider(&agent).to_string();

    // Auth bootstrap — same flow as `edgee launch`. When driven headlessly
    // (`--non-interactive`), never prompt: bail if the prerequisites aren't
    // already in place, and skip first-run onboarding (the key is still minted
    // with default compression).
    let interactive = !opts.non_interactive;
    let mut creds = crate::config::read()?;
    if creds.user_token.as_deref().unwrap_or("").is_empty() {
        if interactive {
            crate::commands::auth::login::perform_login().await?;
        } else {
            anyhow::bail!("Not logged in. Run `edgee auth login` first.");
        }
    }
    if interactive {
        crate::commands::auth::login::ensure_org_selected().await?;
    } else if creds.org_id.as_deref().unwrap_or("").is_empty() {
        anyhow::bail!("No organization selected. Run `edgee auth login` first.");
    }
    let reprovisioned = crate::commands::auth::login::ensure_valid_provider_key(&provider)
        .await?
        .created;
    if reprovisioned && interactive {
        crate::commands::auth::login::ensure_onboarded(&provider).await?;
    }
    // VS Code can host Claude Code alongside Copilot chat. Provision the claude key
    // too so Claude's `/v1/messages` traffic reroutes through the claude pipeline.
    if is_copilot_vscode(&agent) {
        let reprov = crate::commands::auth::login::ensure_valid_provider_key("claude")
            .await?
            .created;
        if reprov && interactive {
            crate::commands::auth::login::ensure_onboarded("claude").await?;
        }
    }
    // Provider CLIs can use Codex's ChatGPT subscription endpoint as well as
    // Copilot. That endpoint requires the Codex pipeline, not passthrough.
    if is_provider_cli(&agent) {
        let reprov = crate::commands::auth::login::ensure_valid_provider_key("codex")
            .await?
            .created;
        if reprov && interactive {
            crate::commands::auth::login::ensure_onboarded("codex").await?;
        }
    }
    creds = crate::config::read()?;

    let api_key = creds
        .provider_api_key(&provider)
        .ok_or_else(|| anyhow::anyhow!("no Edgee API key for '{provider}'; run `edgee auth login`"))?
        .to_string();
    // Only wired for the VS Code relay; None elsewhere so `/v1/messages` keeps using
    // the relay's own key.
    let claude_api_key = if is_copilot_vscode(&agent) {
        creds.provider_api_key("claude").map(str::to_string)
    } else {
        None
    };
    let gateway_url = crate::commands::launch::resolve_gateway_base_url(&creds).await;
    let mut providers = vec![provider.as_str()];
    if is_copilot_vscode(&agent) {
        providers.push("claude");
    }
    if is_provider_cli(&agent) {
        providers.push("codex");
    }
    let session_id = reroute
        .create_session_for_keys(&creds, &provider, &providers).await?;
    let org_slug = creds.org_slug.clone().unwrap_or_default();
    let repo = crate::git::detect_origin();

    // GUI editors, the Copilot CLI, and relayed OpenCode keep using their existing
    // provider credentials. The gateway forwards their rerouted calls to that real
    // backend, so record the original upstream.
    let passthrough_to_upstream = uses_upstream_credentials(&agent);
    let debug_log_headers = crate::commands::launch::util::resolve_debug_log_keypair()?.map(|k| k.header_values());
    // Hold the relay's port before Reflex starts: installing the organization's model can take a
    // while, and the port (fixed by `--port` or a desktop wrapper) must not go to someone else
    // meanwhile. `edgee print-config` binds nothing.
    let bound = if preview::enabled() {
        None
    } else {
        let spec = ca_spec(&agent);
        let (cert_pem, key_pem, cert_path) = ensure_ca_named(spec.file_stem, spec.common_name, spec.permitted_dns)?;
        if spec.system_trust {
            ensure_ca_trusted(&cert_path, spec.common_name)?;
        }
        let ca = build_ca(&cert_pem, &key_pem)?;
        let listener = bind_listener(&agent, opts.port).await?;
        Some((ca, cert_pem, key_pem, cert_path, listener))
    };
    // Rerouted requests go through the local proxy when the developer annotates or the
    // organization runs Reflex for this relay's key; it lives as long as the relay. Ctrl-C while
    // its model installs stops the relay: the partial download is a temporary folder, removed
    // when the install is dropped.
    let org_proxy = crate::commands::launch::org_reflex::OrgProxy::start_with(
        &creds,
        &provider,
        &gateway_url,
        annotated_name(&agent),
        &session_id,
        // Cursor speaks Connect-RPC, not an API the proxy reads turns from.
        is_cursor(&agent).then_some("Reflex cannot read Cursor's requests."),
    );
    let reflex = tokio::select! {
        reflex = org_proxy => reflex,
        _ = tokio::signal::ctrl_c() => std::process::exit(130),
    };
    let mut gateway = build_gateway_target(
        reflex.base_url(),
        api_key,
        session_id.clone(),
        repo,
        passthrough_to_upstream,
        claude_api_key,
        debug_log_headers,
    )?;

    if is_provider_cli(&agent) {
        gateway.codex_api_key = creds.provider_api_key("codex").map(str::to_string);
    }

    if preview::enabled() {
        return preview_relay(&agent, &opts.extra_args, &gateway, &session_id, &org_slug, &creds, &gateway_url).await;
    }

    let (ca, cert_pem, key_pem, cert_path, listener) = bound.context("relay listener not bound")?;
    let addr = listener.local_addr().context("reading relay listen address")?;
    let port = addr.port();

    // Logging is opt-in: enabled only when a log file is given.
    let log_enabled = opts.log_output.is_some();
    let sink = match &opts.log_output {
        Some(path) => {
            let f = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .with_context(|| format!("opening log file {}", path.display()))?;
            Sink::file(f)
        }
        // Placeholder sink; never written to when logging is disabled.
        None => Sink::stdout(),
    };

    // Copilot surfaces and OpenCode (which may use Copilot as its provider) need
    // Copilot's inference host MITM'd, and agy its Code Assist hosts. The GitHub
    // API and Google OAuth remain blind-tunnelled so clients validate the real
    // certificates during authentication and entitlement discovery.
    let handler = RelayHandler::new(
        sink,
        Arc::new(gateway.clone()),
        log_enabled,
        extra_intercept_hosts(&agent),
    );

    let proxy = Proxy::builder()
        .with_listener(listener)
        .with_ca(ca)
        .with_rustls_connector(aws_lc_rs::default_provider())
        .with_http_handler(handler)
        .with_graceful_shutdown(shutdown_signal())
        .build()
        .context("failed to build relay proxy")?;

    print_banner(
        &addr,
        &cert_path,
        opts.log_output.as_deref(),
        &gateway,
        &session_id,
        &org_slug,
    )?;

    // Run proxy-only when no agent is named, or when `--no-launch` is set (e.g.
    // driving an external client like Claude Desktop against a named provider's
    // pipeline). Otherwise launch the agent. Launch uses the canonical `agent`
    // (e.g. `vscode` → `copilot-vscode`), not the raw user input, so GUI-editor
    // detection and binary resolution work.
    if opts.agent.is_none() || opts.no_launch {
        print_external_help(&addr, &cert_path);
        proxy.start().await.context("relay proxy error")?;
    } else if is_gui_editor(&agent) {
        print_gui_editor_hint(&agent);
        let task = tokio::spawn(async move {
            let _ = proxy.start().await;
        });
        // A GUI editor's `--wait` CLI returns when the *window* it opened closes,
        // not when the editor quits. Any other window stays open still carrying this
        // relay's proxy env, so tearing the proxy down here would leave its traffic
        // pointed at a dead port (no direct fallback). Keep serving until Ctrl-C
        // instead — the same lifetime as the proxy-only path above.
        //
        // Ctrl-C is raced against the editor rather than awaited afterwards: the
        // listener has to be registered before the editor can exit, or a signal
        // already delivered is missed and we'd wait for a second press. GUI editors
        // leave the terminal free, so their Ctrl-C really does reach us as SIGINT
        // (TUI agents keep the terminal in raw mode and swallow it themselves).
        let extras = AgentExtras::passthrough(&opts.extra_args);
        let mut interrupt = std::pin::pin!(shutdown_signal());
        let mut editor = std::pin::pin!(run_agent(
            &agent,
            port,
            &cert_path,
            &key_pem,
            &session_id,
            &org_slug,
            &extras,
        ));
        let exited = tokio::select! {
            res = &mut editor => Some(res?),
            _ = &mut interrupt => None,
        };
        match exited {
            // Window closed cleanly — hold the proxy for the windows still open.
            Some(status) if status.success() => {
                print_relay_still_serving(&addr, &agent);
                interrupt.await;
                task.abort();
            }
            // The editor CLI failed (most often: not on PATH). Surface it rather
            // than sitting on a proxy nothing is pointed at.
            Some(status) => {
                task.abort();
                if let Some(code) = status.code() {
                    // `process::exit` runs no destructor: stop the Reflex proxy first.
                    drop(reflex);
                    std::process::exit(code);
                }
            }
            // Ctrl-C during the session — stop everything.
            None => task.abort(),
        }
    } else if is_claude_desktop(&agent) || is_copilot_app(&agent) || is_agy_desktop(&agent) {
        // Desktop apps must close before their proxy stops (they
        // cannot recover once the proxy dies), so — unlike the TUI agents below —
        // we race its exit against Ctrl-C and kill it explicitly.
        if is_claude_desktop(&agent) {
            print_claude_desktop_hint();
        } else if is_copilot_xcode(&agent) {
            println!("Launching Xcode with GitHub Copilot through Edgee. Quit Xcode completely first.");
            println!("Set up Copilot in Xcode > Settings > Intelligence; it keeps your Copilot subscription.");
            println!("Usage is grouped under Copilot. Other coding assistant providers are not routed.");
            println!("Edgee plugin delivery is not supported: Xcode chooses the Copilot CLI's arguments.");
            println!("Keep this command running. Ctrl-C closes Xcode and stops its connection.");
        } else if is_agy_desktop(&agent) {
            println!("Launching Antigravity through Edgee. Quit any existing Antigravity window first.");
            println!("It keeps your Google account; usage is grouped under Antigravity.");
            println!("Keep this command running. Ctrl-C closes the app and stops its connection.");
        } else {
            println!("Launching GitHub Copilot app through Edgee. Quit any existing Copilot app first.");
            println!("Local sessions use your Copilot subscription; remote sessions are not routed.");
            println!("Usage is grouped under Copilot. Edgee plugin delivery is not yet supported for this app.");
            println!("Keep this command running. Ctrl-C closes the app and stops its connection.");
        }
        let mut extras = if is_agy_desktop(&agent) {
            agy_extras(&cert_pem)?
        } else {
            AgentExtras::default()
        };
        extras.args.extend(opts.extra_args.iter().map(OsString::from));
        let mut agent_child = spawn_agent(
            &agent,
            port,
            &cert_path,
            &key_pem,
            &session_id,
            &org_slug,
            &extras,
        )?;
        let task = tokio::spawn(async move {
            let _ = proxy.start().await;
        });
        let started = std::time::Instant::now();
        // Box the wait future so the ctrl_c arm can drop it and reclaim `&mut
        // agent_child` to kill the process.
        let mut wait = Box::pin(agent_child.wait());
        let status = tokio::select! {
            r = &mut wait => r.context("waiting for the agent process")?,
            _ = tokio::signal::ctrl_c() => {
                drop(wait);
                // On macOS the terminal delivers SIGINT to the whole foreground
                // process group, so the child may already be exiting on its own;
                // give it a brief grace period, then force-kill. Without this the
                // spawned app would be left pointing at a now-dead proxy whenever it
                // gets no group signal — a Windows GUI process (no console signal) or
                // `kill -INT <edgee-pid>` — breaking every request until it's quit.
                if tokio::time::timeout(std::time::Duration::from_secs(2), agent_child.wait())
                    .await
                    .is_err()
                {
                    let _ = agent_child.start_kill();
                    let _ = agent_child.wait().await;
                }
                task.abort();
                // `process::exit` runs no destructor: stop the Reflex proxy first.
                drop(reflex);
                std::process::exit(130);
            }
        };
        drop(wait);
        task.abort();
        // Claude Desktop holds a single-instance lock: if an instance was already
        // running, the binary we just spawned hands off to it and exits ~instantly
        // with success — leaving that existing instance running WITHOUT the proxy.
        // Detect the near-instant success exit and tell the user, instead of exiting
        // 0 as if the relay were live.
        if status.success()
            && started.elapsed() < std::time::Duration::from_millis(1500)
        {
            eprintln!(
                "{}",
                style(format!(
                    "App exited immediately; an existing instance may already be running. Quit the app completely, then rerun `edgee {} {agent}`.",
                    if is_agy_desktop(&agent) { "relay" } else { "launch" }
                )).yellow()
            );
            // `process::exit` runs no destructor: stop the Reflex proxy first.
            drop(reflex);
            std::process::exit(1);
        }
        if let Some(code) = status.code() {
            // `process::exit` runs no destructor: stop the Reflex proxy first.
            drop(reflex);
            std::process::exit(code);
        }
    } else {
        // TUI agents (Claude Code, Codex) run in this terminal and handle their own
        // Ctrl-C in raw mode, so we just wait for them to exit — no signal race and
        // no child kill, which would fight the agent's own SIGINT handling.
        //
        // Copilot CLI gets Edgee's MCP server, session instructions and org
        // plugins. Prepared here, not in its launch target, because it needs
        // the session this relay just created.
        let (mut extras, copilot) = if is_copilot_cli(&agent) {
            let (extras, session) =
                crate::commands::launch::copilot_cli::prepare(&session_id, interactive).await?;
            (extras, Some(session))
        } else if is_agy(&agent) {
            (agy_extras(&cert_pem)?, None)
        } else if uses_pi_edgee(&agent) {
            (pi_edgee_extras(&agent, &creds, &session_id, &gateway_url, &opts.extra_args).await?, None)
        } else {
            (AgentExtras::default(), None)
        };
        extras.args.extend(opts.extra_args.iter().map(OsString::from));
        let task = tokio::spawn(async move {
            let _ = proxy.start().await;
        });
        let status = run_agent(
            &agent,
            port,
            &cert_path,
            &key_pem,
            &session_id,
            &org_slug,
            &extras,
        )
        .await?;
        task.abort();
        // Before `exit`, which would skip the destructors cleaning up after it.
        if let Some(copilot) = copilot {
            copilot.finish(&session_id).await;
        }
        if let Some(code) = status.code() {
            // `process::exit` runs no destructor: stop the Reflex proxy first.
            drop(reflex);
            std::process::exit(code);
        }
    }

    Ok(())
}

/// Run the relay for `agent` with default options. Entry point for
/// `edgee launch <agent> --relay`.
pub async fn run_for_agent(
    agent: &str,
    reroute: &crate::commands::launch::reroute::Reroute,
) -> Result<()> {
    run_for_agent_with_args(agent, &[], reroute).await
}

/// Run the relay for `agent`, forwarding `extra_args` to the spawned agent's
/// binary. Used by CLI launch targets that relay (currently `copilot-cli`), so
/// flags the user passes after the target reach the agent unchanged.
pub async fn run_for_agent_with_args(
    agent: &str,
    extra_args: &[String],
    reroute: &crate::commands::launch::reroute::Reroute,
) -> Result<()> {
    run_with_reroute(
        Options {
            reroute: Default::default(),
            agent: Some(agent.to_string()),
            no_launch: false,
            port: None,
            log_output: None,
            untrust: false,
            non_interactive: false,
            extra_args: extra_args.to_vec(),
        },
        reroute,
    )
    .await
}

/// Argv and env for the spawned agent on top of the relay's own proxy and CA
/// wiring. A launch target's injected flags go first, the user's passthrough
/// args last.
#[derive(Debug, Default)]
pub(crate) struct AgentExtras {
    pub args: Vec<OsString>,
    pub env: Vec<(&'static str, OsString)>,
}

impl AgentExtras {
    fn passthrough(user_args: &[String]) -> Self {
        Self {
            args: user_args.iter().map(OsString::from).collect(),
            env: Vec::new(),
        }
    }
}

/// Keep the port reserved from selection through proxy startup.
async fn bind_listener(agent: &str, port: Option<u16>) -> Result<tokio::net::TcpListener> {
    let port = port.unwrap_or(0);
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    tokio::net::TcpListener::bind(addr).await.with_context(|| {
        format!("could not listen on {addr} for `edgee relay {agent}`. If the port is in use, stop the other listener or run `edgee relay {agent} --port 0`.")
    })
}

/// Parse the resolved gateway URL into a reroute target.
fn build_gateway_target(
    url: &str,
    api_key: String,
    session_id: String,
    repo: Option<String>,
    passthrough_to_upstream: bool,
    claude_api_key: Option<String>,
    debug_log_headers: Option<crate::crypto::DebugLogHeaderValues>,
) -> Result<GatewayTarget> {
    let uri: Uri = url.parse().with_context(|| format!("parsing gateway url {url}"))?;
    let scheme = uri.scheme().cloned().unwrap_or(Scheme::HTTPS);
    let authority: Authority = uri
        .authority()
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("gateway url has no host: {url}"))?;
    let base_path = uri.path().trim_end_matches('/').to_string();
    Ok(GatewayTarget {
        scheme,
        authority,
        base_path,
        api_key,
        session_id,
        repo,
        passthrough_to_upstream,
        claude_api_key,
        codex_api_key: None,
        debug_log_headers,
    })
}

/// Common Name of the dedicated, name-constrained CA used only for the
/// `claude-desktop` relay. Kept distinct from the shared `Edgee CA` so
/// [`ensure_ca_trusted`] can add/remove exactly this cert in the keychain, and so
/// it never gets trusted for anything but Anthropic.
const CLAUDE_DESKTOP_CA_CN: &str = "Edgee Claude Desktop CA";
const COPILOT_CA_CN: &str = "Edgee Copilot CA";
const ANTIGRAVITY_CA_CN: &str = "Edgee Antigravity CA";

/// The macOS System keychain — the admin-domain trust store Claude Desktop's
/// Chromium net stack consults.
#[cfg(target_os = "macos")]
const SYSTEM_KEYCHAIN: &str = "/Library/Keychains/System.keychain";

/// Which relay CA an agent uses, and whether it must be trusted system-wide.
struct CaSpec {
    file_stem: &'static str,
    common_name: &'static str,
    permitted_dns: &'static [&'static str],
    /// Trusted in the OS store (macOS keychain), not only per process.
    system_trust: bool,
}

/// Native Copilot clients and GUI front-ends use dedicated, name-constrained
/// CAs because their TLS stacks do not consistently trust NODE_EXTRA_CA_CERTS.
/// Every CA trusted in the OS store is name-constrained, so even while trusted
/// (or if its key leaked) it cannot vouch for any other domain:
///
/// - `claude-desktop`: Chromium reads only the OS store, so its CA is trusted in
///   the macOS system keychain and constrained to `anthropic.com`, its only
///   MITM'd host. Chromium enforces X.509 name constraints on local roots.
/// - Copilot CLI, its desktop wrappers and Copilot in VS Code: constrained to the
///   inference provider domains the relay can intercept.
/// - Antigravity: constrained to Google's Code Assist hosts, so it never vouches
///   for anything else at Google (OAuth above all). Its Go client verifies against
///   the platform store on macOS, hence the keychain; on Linux `SSL_CERT_DIR`
///   scopes it to agy alone.
/// - Everything else: the shared, unconstrained CA, trusted only per process
///   through `NODE_EXTRA_CA_CERTS`, never installed in a system store.
fn ca_spec(agent: &str) -> CaSpec {
    if is_claude_desktop(agent) {
        CaSpec {
            file_stem: "edgee-claude-desktop-ca",
            common_name: CLAUDE_DESKTOP_CA_CN,
            permitted_dns: &["anthropic.com"],
            system_trust: true,
        }
    } else if uses_trusted_copilot_ca(agent) {
        CaSpec {
            file_stem: "edgee-copilot-ca",
            common_name: COPILOT_CA_CN,
            permitted_dns: COPILOT_CA_DNS,
            system_trust: true,
        }
    } else if is_antigravity(agent) {
        CaSpec {
            file_stem: "edgee-antigravity-ca",
            common_name: ANTIGRAVITY_CA_CN,
            permitted_dns: handler::CODE_ASSIST_HOSTS,
            system_trust: true,
        }
    } else {
        CaSpec {
            file_stem: "edgee-ca",
            common_name: "Edgee CA",
            permitted_dns: &[],
            system_trust: false,
        }
    }
}

const COPILOT_CA_DNS: &[&str] = &[
    "anthropic.com",
    "openai.com",
    "chatgpt.com",
    "cursor.sh",
    "githubcopilot.com",
];

/// `edgee print-config` for a relayed target: prints the command the
/// relay would spawn and how it reroutes traffic, without generating or
/// trusting a CA, binding a port or starting the proxy.
async fn preview_relay(
    agent: &str,
    extra_args: &[String],
    gateway: &GatewayTarget,
    session_id: &str,
    org_slug: &str,
    creds: &crate::config::Credentials,
    base_url: &str,
) -> Result<()> {
    let spec = ca_spec(agent);
    let dir = crate::config::relay_ca_dir();
    let cert_path = dir.join(format!("{}.pem", spec.file_stem));
    let key_path = dir.join(format!("{}.key", spec.file_stem));
    let (cert_pem, key_pem) = match (
        std::fs::read_to_string(&cert_path),
        std::fs::read_to_string(&key_path),
    ) {
        (Ok(cert), Ok(key)) => (cert, key),
        _ => {
            preview::note(format!(
                "The launch first creates the relay CA \"{}\" at {}.",
                spec.common_name,
                cert_path.display()
            ));
            generate_ca(spec.common_name, spec.permitted_dns)?
        }
    };

    let hosts = intercepted_hosts(agent);
    preview::note(format!(
        "Transport: a local relay proxy on 127.0.0.1:{} decrypts HTTPS to {} and blind-tunnels every other host.",
        preview::RELAY_PORT,
        hosts.join(", ")
    ));
    let gateway_url = format!("{}://{}{}", gateway.scheme, gateway.authority, gateway.base_path);
    let mut headers = format!("x-edgee-api-key: {}, x-edgee-session-id: {session_id}", gateway.api_key);
    if let Some(repo) = &gateway.repo {
        headers.push_str(&format!(", x-edgee-repo: {repo}"));
    }
    if gateway.debug_log_headers.is_some() {
        headers.push_str(", x-edgee-debug-pubkey, x-edgee-debug-salt");
    }
    if gateway.passthrough_to_upstream {
        headers.push_str(", x-edgee-upstream-url: <original URL>");
    }
    preview::note(format!(
        "Inference requests on those hosts are sent to {gateway_url} with headers {headers}."
    ));
    if let Some(key) = &gateway.claude_api_key {
        preview::note(format!("Claude Code requests (/v1/messages) use the Claude key {key} instead."));
    }
    if let Some(key) = &gateway.codex_api_key {
        preview::note(format!("ChatGPT subscription requests use the Codex key {key} instead."));
    }
    // Trust in the OS store is a macOS step; elsewhere it is per process only.
    #[cfg(target_os = "macos")]
    if spec.system_trust {
        let trusted = ca_is_trusted(&cert_path, spec.common_name);
        let state = if trusted {
            "already trusted"
        } else {
            "trusted at launch (one-time, admin password required)"
        };
        preview::note(format!(
            "The CA \"{}\" is trusted in the system keychain: {state}.",
            spec.common_name
        ));
    }

    // Same order as the real launch: the target's flags, then the user's.
    let extras = if is_gui_editor(agent) {
        AgentExtras::passthrough(extra_args)
    } else {
        let mut extras = if is_copilot_cli(agent) {
            crate::commands::launch::copilot_cli::prepare(session_id, false).await?.0
        } else if is_agy(agent) || is_agy_desktop(agent) {
            agy_extras(&cert_pem)?
        } else if uses_pi_edgee(agent) {
            pi_edgee_extras(agent, creds, session_id, base_url, extra_args).await?
        } else {
            AgentExtras::default()
        };
        extras.args.extend(extra_args.iter().map(OsString::from));
        extras
    };
    let cmd = build_agent_command(
        agent,
        preview::RELAY_PORT,
        &cert_path,
        &key_pem,
        session_id,
        org_slug,
        &extras,
    )?;
    preview::emit_tokio(&cmd)
}

/// pi-edgee with a relay context, so the agent's relayed models get the Edgee statusline.
async fn pi_edgee_extras(
    agent: &str,
    creds: &crate::config::Credentials,
    session_id: &str,
    gateway_url: &str,
    user_args: &[String],
) -> Result<AgentExtras> {
    let omp = agent == "omp";
    let args = if omp {
        crate::commands::launch::omp::relay_extension_args(user_args).await
    } else {
        crate::commands::launch::pi::relay_extension_args(user_args)
    };
    if args.is_empty() {
        return Ok(AgentExtras::default());
    }
    let context = crate::commands::launch::util::extension::relay_context(
        creds,
        session_id,
        gateway_url,
        omp.then_some("omp"),
        intercepted_hosts(agent),
    )
    .await?;
    Ok(AgentExtras {
        args: args.into_iter().map(OsString::from).collect(),
        env: vec![(
            crate::commands::launch::util::extension::CONTEXT_ENV,
            serde_json::to_string(&context)?.into(),
        )],
    })
}

/// Go ignores `NODE_EXTRA_CA_CERTS`. On Linux the CA goes alone in its own
/// `SSL_CERT_DIR` entry, which Go adds to the system roots; macOS uses the keychain.
fn agy_extras(cert_pem: &str) -> Result<AgentExtras> {
    #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
    let mut extras = AgentExtras::default();
    #[cfg(target_os = "linux")]
    {
        let dir = crate::config::relay_ca_dir().join("antigravity-trust");
        if !preview::enabled() {
            std::fs::create_dir_all(&dir)
                .with_context(|| format!("creating {}", dir.display()))?;
        }
        preview::write_file(dir.join("edgee-antigravity-ca.pem"), cert_pem)
            .with_context(|| format!("writing the Antigravity CA to {}", dir.display()))?;
        let inherited = std::env::var_os("SSL_CERT_DIR").filter(|v| !v.is_empty());
        extras
            .env
            .push(("SSL_CERT_DIR", ssl_cert_dir_with(&dir, inherited)));
    }
    #[cfg(not(target_os = "linux"))]
    let _ = cert_pem;
    Ok(extras)
}

/// `dir` first, then the inherited `SSL_CERT_DIR` or, without one, Go's Linux
/// defaults, which setting the variable would otherwise switch off.
#[cfg(any(target_os = "linux", test))]
fn ssl_cert_dir_with(dir: &Path, inherited: Option<OsString>) -> OsString {
    let mut value = dir.as_os_str().to_os_string();
    value.push(":");
    value.push(inherited.unwrap_or_else(|| "/etc/ssl/certs:/etc/pki/tls/certs".into()));
    value
}

/// Load the persisted CA at `<ca dir>/<file_stem>.{pem,key}`, generating it on
/// first use with the given Common Name and DNS name-constraints (empty = none).
fn ensure_ca_named(
    file_stem: &str,
    common_name: &str,
    permitted_dns: &[&str],
) -> Result<(String, String, PathBuf)> {
    let dir = crate::config::relay_ca_dir();
    let cert_path = dir.join(format!("{file_stem}.pem"));
    let key_path = dir.join(format!("{file_stem}.key"));

    if cert_path.exists() && key_path.exists() {
        // Re-tighten perms on every load: an older CLI may have written the key
        // world-readable (default umask), so heal it even when we don't regenerate.
        restrict_private(&key_path);
        let cert = std::fs::read_to_string(&cert_path)
            .with_context(|| format!("reading CA cert {}", cert_path.display()))?;
        let key = std::fs::read_to_string(&key_path)
            .with_context(|| format!("reading CA key {}", key_path.display()))?;
        return Ok((cert, key, cert_path));
    }

    std::fs::create_dir_all(&dir).with_context(|| format!("creating CA dir {}", dir.display()))?;
    // The dir holds private keys; keep it owner-only.
    restrict_dir(&dir);
    let (cert_pem, key_pem) = generate_ca(common_name, permitted_dns)?;
    std::fs::write(&cert_path, &cert_pem)
        .with_context(|| format!("writing CA cert {}", cert_path.display()))?;
    // Create the key `0600` from the start (never briefly world-readable).
    write_private(&key_path, &key_pem)
        .with_context(|| format!("writing CA key {}", key_path.display()))?;
    Ok((cert_pem, key_pem, cert_path))
}

/// Write `contents` to `path` as an owner-only (`0600`) file, created with those
/// permissions from the outset so the key is never momentarily world-readable.
/// On non-Unix, falls back to a plain write (Windows relies on profile ACLs).
fn write_private(path: &Path, contents: &str) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(contents.as_bytes())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, contents)
    }
}

/// Best-effort tighten an existing private-key file to `0600` (no-op off Unix).
fn restrict_private(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

/// Best-effort tighten the CA directory to `0700` (no-op off Unix).
fn restrict_dir(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

/// Generate a self-signed CA suitable for signing leaf certs at runtime. When
/// `permitted_dns` is non-empty the CA carries an X.509 name-constraints extension
/// limiting the DNS names it may issue certificates for (RFC 5280); a constraint of
/// `anthropic.com` also permits `api.anthropic.com` and other subdomains.
fn generate_ca(common_name: &str, permitted_dns: &[&str]) -> Result<(String, String)> {
    use rcgen::{
        BasicConstraints, CertificateParams, CidrSubnet, DistinguishedName, DnType, GeneralSubtree,
        IsCa, KeyPair, KeyUsagePurpose, NameConstraints,
    };

    let mut params =
        CertificateParams::new(Vec::new()).context("building CA certificate params")?;
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::DigitalSignature,
        KeyUsagePurpose::CrlSign,
    ];
    if !permitted_dns.is_empty() {
        params.name_constraints = Some(NameConstraints {
            permitted_subtrees: permitted_dns
                .iter()
                .map(|d| GeneralSubtree::DnsName(d.to_string()))
                .collect(),
            // Permitting only a dNSName subtree leaves every *other* name form
            // unconstrained (RFC 5280 §4.2.1.10: a form with no subtree present is
            // unrestricted), so a leaf carrying an iPAddress SAN would chain validly
            // and bypass the DNS limit. Exclude the entire IPv4/IPv6 space (an
            // all-zero mask matches every address) so this CA can never vouch for an
            // IP literal — the legit relay leaves only ever use DNS SANs.
            excluded_subtrees: vec![
                GeneralSubtree::IpAddress(CidrSubnet::V4([0, 0, 0, 0], [0, 0, 0, 0])),
                GeneralSubtree::IpAddress(CidrSubnet::V6([0; 16], [0; 16])),
            ],
        });
    }
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, common_name);
    dn.push(DnType::OrganizationName, "Edgee");
    params.distinguished_name = dn;

    let key_pair = KeyPair::generate().context("generating CA key pair")?;
    let cert = params.self_signed(&key_pair).context("self-signing CA")?;
    Ok((cert.pem(), key_pair.serialize_pem()))
}

/// Build a hudsucker authority from PEM material.
fn build_ca(cert_pem: &str, key_pem: &str) -> Result<RcgenAuthority> {
    use rcgen::{Issuer, KeyPair};

    let key_pair = KeyPair::from_pem(key_pem).context("parsing CA key")?;
    let issuer = Issuer::from_ca_cert_pem(cert_pem, key_pair).context("parsing CA cert")?;
    Ok(RcgenAuthority::new(
        issuer,
        1_000,
        aws_lc_rs::default_provider(),
    ))
}

/// Ensure a name-constrained relay CA is trusted in the macOS **System** keychain,
/// installing it **once** if needed. The CA is constrained to the relay's known
/// inference domains.
///
/// Idempotent: if the exact CA (matched by SHA-1, so a regenerated CA is caught) is
/// already trusted, it returns without prompting. Otherwise it purges stale copies
/// with the same Common Name and adds the current CA — one `sudo` prompt, on the first
/// launch only. No-op off macOS.
fn ensure_ca_trusted(ca_path: &Path, common_name: &str) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        if ca_is_trusted(ca_path, common_name) {
            return Ok(());
        }
        // Not trusted (first launch, or the CA was regenerated) → (re)install it.
        remove_trusted_ca(common_name);
        eprintln!(
            "{}",
            style(
                "Trusting the Edgee relay CA in the system keychain \
                 (one-time, admin required)…"
            )
            .dim()
        );
        let status = std::process::Command::new("sudo")
            .args([
                "security",
                "add-trusted-cert",
                "-d",
                "-r",
                "trustRoot",
                // Scope trust to the SSL (TLS server) policy only. Without `-p`,
                // add-trusted-cert blesses the root for *every* policy (S/MIME,
                // code-signing, …), which our DNS-only name constraint doesn't
                // limit — so a stolen key could mint a trusted S/MIME or signing
                // cert. TLS is all Claude Desktop needs.
                "-p",
                "ssl",
                "-k",
                SYSTEM_KEYCHAIN,
            ])
            .arg(ca_path)
            .status()
            .context("running `sudo security add-trusted-cert`")?;
        if !status.success() {
            anyhow::bail!(
                "failed to trust the Edgee relay CA in the system keychain \
                 (the GUI application needs it to accept the relay)."
            );
        }
        // Confirm the cert now trusted is exactly the one we intended to install.
        // Closes the window between the fingerprint check above and `sudo` re-reading
        // the file: if anything swapped it underneath us, fail loudly rather than
        // leave an unexpected root blessed.
        if !ca_is_trusted(ca_path, common_name) {
            anyhow::bail!(
                "the Edgee relay CA did not verify as trusted after install \
                 (the cert file may have changed underneath us). Re-run, or clear the \
                 stale cert with the matching relay `--untrust` command."
            );
        }
        eprintln!(
            "{}",
            style(
                 "Done — future launches won't prompt. Remove with the matching relay \
                 `--untrust` command."
            )
            .dim()
        );
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (ca_path, common_name);
    }
    Ok(())
}

/// True when a cert matching `ca_path` (by SHA-1) is already trusted in the System
/// keychain, so subsequent launches can skip the re-install. Matching by fingerprint
/// (not just Common Name) means a regenerated CA correctly reads as "not trusted"
/// and gets refreshed.
#[cfg(target_os = "macos")]
fn ca_is_trusted(ca_path: &Path, common_name: &str) -> bool {
    let Some(disk_sha1) = cert_sha1(ca_path) else {
        return false;
    };
    // `-a` lists *every* cert with this CN, not just the first match, so an
    // accumulated stale duplicate can't hide the current one (or vice-versa).
    let Ok(out) = std::process::Command::new("security")
        .args(["find-certificate", "-a", "-c", common_name, "-Z", SYSTEM_KEYCHAIN])
        .output()
    else {
        return false;
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.trim().strip_prefix("SHA-1 hash: "))
        .any(|h| h.trim().eq_ignore_ascii_case(&disk_sha1))
}

/// True when any cert with the claude-desktop CN is present in the System keychain.
/// Used to tell "nothing to remove" from "removal failed" in the untrust path.
#[cfg(target_os = "macos")]
fn ca_present(common_name: &str) -> bool {
    std::process::Command::new("security")
        .args(["find-certificate", "-a", "-c", common_name, SYSTEM_KEYCHAIN])
        .output()
        .map(|o| o.status.success() && !o.stdout.is_empty())
        .unwrap_or(false)
}

/// SHA-1 fingerprint of the DER certificate in the PEM at `path`, as uppercase hex
/// with no separators — the exact form `security … -Z` prints, so trust-matching
/// needs no external tools. `None` if the file can't be read or holds no cert.
/// (SHA-1 here only mirrors the keychain's own fingerprint index; it is not a
/// collision-adversary boundary.)
#[cfg(target_os = "macos")]
fn cert_sha1(path: &Path) -> Option<String> {
    use sha1::{Digest, Sha1};

    let pem = std::fs::read_to_string(path).ok()?;
    let der = pem_first_block_der(&pem)?;
    let digest = Sha1::digest(&der);
    let mut hex = String::with_capacity(digest.len() * 2);
    for b in digest {
        hex.push_str(&format!("{b:02X}"));
    }
    Some(hex)
}

/// Decode the first PEM block's base64 body to DER. We only ever hash our own
/// freshly generated single-cert CA file, so a minimal BEGIN/END scan suffices.
#[cfg(target_os = "macos")]
fn pem_first_block_der(pem: &str) -> Option<Vec<u8>> {
    use base64::Engine;

    let begin = pem.find("-----BEGIN")?;
    let body_start = pem[begin..].find('\n')? + begin + 1;
    let end = pem[body_start..].find("-----END")? + body_start;
    let body: String = pem[body_start..end].split_whitespace().collect();
    base64::engine::general_purpose::STANDARD.decode(body).ok()
}

/// Remove the claude-desktop CA from the System keychain (best-effort; a missing
/// cert is fine). Targets the dedicated, name-constrained CA by CN. `delete-certificate`
/// removes only one match per call, so loop until none remain — a stale duplicate
/// must never survive as a trusted root. The bounded count guards against an
/// unexpected non-deleting exit spinning forever.
#[cfg(target_os = "macos")]
fn remove_trusted_ca(common_name: &str) {
    for _ in 0..16 {
        if !ca_present(common_name) {
            return;
        }
        let deleted = std::process::Command::new("sudo")
            .args([
                "security",
                "delete-certificate",
                "-c",
                common_name,
                SYSTEM_KEYCHAIN,
            ])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !deleted {
            // sudo denied or errored — stop; the caller re-checks presence and
            // reports accordingly rather than looping on a failing command.
            return;
        }
    }
}

/// Remove the target's trusted relay CA from the macOS System keychain.
/// Reports whether anything was actually removed and fails (non-zero exit) if a
/// cert is still present afterward — for a command whose whole job is revoking a
/// system trust root, a silent success on a denied `sudo` would be dangerous.
fn untrust_ca(agent: &str) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        let common_name = if uses_trusted_copilot_ca(agent) {
            COPILOT_CA_CN
        } else if is_antigravity(agent) {
            ANTIGRAVITY_CA_CN
        } else {
            CLAUDE_DESKTOP_CA_CN
        };
        if !ca_present(common_name) {
            eprintln!(
                "{}",
                style(format!("No {common_name} is trusted — nothing to remove.")).dim()
            );
            return Ok(());
        }
        eprintln!(
            "{}",
            style(format!("Removing {common_name} from the system keychain…")).dim()
        );
        remove_trusted_ca(common_name);
        if ca_present(common_name) {
            anyhow::bail!(
                "failed to remove the Edgee relay CA from the system keychain \
                 (admin authorization is required)."
            );
        }
        eprintln!("{}", style("Removed.").dim());
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = agent;
        eprintln!("Nothing to remove (macOS only).");
    }
    Ok(())
}

fn home_dir() -> Option<PathBuf> {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .ok()
        .map(PathBuf::from)
}

/// Path to Cursor's user `settings.json`, per platform:
///   Linux:   `$XDG_CONFIG_HOME/Cursor/User/settings.json` (else `~/.config/...`)
///   macOS:   `~/Library/Application Support/Cursor/User/settings.json`
///   Windows: `%APPDATA%\Cursor\User\settings.json`
fn cursor_settings_path() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        home_dir().map(|h| h.join("Library/Application Support/Cursor/User/settings.json"))
    }
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join("Cursor/User/settings.json"))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| home_dir().map(|h| h.join(".config")))
            .map(|c| c.join("Cursor/User/settings.json"))
    }
}

/// Ensure Cursor's `settings.json` has `cursor.general.disableHttp2: true` so its
/// AI transport speaks HTTP/1.1 (which the relay can MITM) rather than HTTP/2.
/// Merges the key into any existing settings, preserving other entries, and
/// creates the file if absent. Best-effort: on any failure it prints a hint to
/// set it manually rather than aborting the launch, and it never clobbers a file
/// it can't parse (e.g. one with `//` comments).
fn ensure_cursor_http1() {
    const KEY: &str = "cursor.general.disableHttp2";
    let manual = || {
        eprintln!(
            "{}",
            style(format!(
                "  Could not update Cursor settings automatically — set \
                 \"{KEY}\": true (Settings → Network → HTTP Compatibility Mode → \
                 HTTP/1.1) so relay traffic is intercepted."
            ))
            .dim()
        );
    };

    let Some(path) = cursor_settings_path() else {
        manual();
        return;
    };

    let current = match std::fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(_) => {
            manual();
            return;
        }
    };

    // `None` => already set (nothing to write); `Err` => unparseable, leave as-is.
    let body = match cursor_settings_with_http1(&current) {
        Ok(Some(body)) => body,
        Ok(None) => return,
        Err(()) => {
            manual();
            return;
        }
    };

    let write = || -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&path, &body)
    };
    if write().is_err() {
        manual();
    }
}

/// Merge `cursor.general.disableHttp2: true` into Cursor's `settings.json` body.
/// `current` is the existing file contents (empty string when absent). Returns
/// `Ok(Some(new_body))` to write, `Ok(None)` when it's already set (no write
/// needed), or `Err(())` when `current` isn't a JSON object (don't clobber it).
fn cursor_settings_with_http1(current: &str) -> Result<Option<String>, ()> {
    const KEY: &str = "cursor.general.disableHttp2";
    let mut obj = if current.trim().is_empty() {
        serde_json::Map::new()
    } else {
        match serde_json::from_str::<serde_json::Value>(current) {
            Ok(serde_json::Value::Object(map)) => map,
            _ => return Err(()),
        }
    };
    if obj.get(KEY) == Some(&serde_json::Value::Bool(true)) {
        return Ok(None);
    }
    obj.insert(KEY.to_string(), serde_json::Value::Bool(true));
    let mut body = serde_json::to_string_pretty(&serde_json::Value::Object(obj)).map_err(|_| ())?;
    body.push('\n');
    Ok(Some(body))
}

/// Binary + args to spawn for a non-Claude-Desktop `agent`. GUI editors launch
/// their own binary (VS Code Copilot → `code`, Cursor → `cursor`); `--wait` keeps
/// this process alive (and the proxy with it) until the editor window closes,
/// instead of the launcher forking and returning at once. Everything else (like
/// claude/codex) is a TUI agent: spawn the binary directly, no `--wait`. Copilot
/// CLI's launch target is `copilot-cli` (paired with `copilot-vscode`, see
/// README) but its binary is just `copilot` — the one case where the canonical
/// target name and the binary name diverge.
fn spawn_bin_name_and_args(agent: &str) -> (&str, &'static [&'static str]) {
    if is_copilot_vscode(agent) {
        ("code", &["--wait"])
    } else if is_cursor(agent) {
        ("cursor", &["--wait"])
    } else if is_copilot_cli(agent) {
        ("copilot", &[])
    } else {
        (agent, &[])
    }
}

/// Pi uses Node fetch, while OMP has a provider-aware Bun fetch wrapper.
fn configure_pi_proxy(cmd: &mut tokio::process::Command, agent: &str, proxy_url: &str) {
    if agent == "pi" {
        // Enable env proxy support for Node's native fetch on supported runtimes.
        cmd.env("NODE_USE_ENV_PROXY", "1");
    } else if agent == "omp" {
        // OMP's own proxy variables take precedence over HTTPS_PROXY. Set both
        // scopes so an inherited Copilot override cannot bypass this relay.
        cmd.env("PI_PROXY", proxy_url);
        cmd.env("PI_PROXY_GITHUB_COPILOT", proxy_url);
    }
}

/// Spawn the named agent wired through the proxy and return the live child handle
/// (the caller awaits it, and kills it on Ctrl-C). The proxy injects Edgee auth on
/// reroute, so no base-URL / custom-header env is needed here.
fn spawn_agent(
    agent: &str,
    port: u16,
    ca_path: &Path,
    ca_key_pem: &str,
    session_id: &str,
    org_slug: &str,
    extras: &AgentExtras,
) -> Result<tokio::process::Child> {
    let mut cmd = build_agent_command(
        agent,
        port,
        ca_path,
        ca_key_pem,
        session_id,
        org_slug,
        extras,
    )?;
    cmd.spawn().with_context(|| {
        // A GUI editor most often fails here because its CLI isn't on PATH.
        match macos_cli_path_hint(agent) {
            Some(hint) => format!("failed to launch '{agent}'. {}", hint.join(" ")),
            None => format!("failed to launch '{agent}'"),
        }
    })
}

/// The agent's command, wired through the proxy on `port`, ready to spawn.
fn build_agent_command(
    agent: &str,
    port: u16,
    ca_path: &Path,
    ca_key_pem: &str,
    session_id: &str,
    org_slug: &str,
    extras: &AgentExtras,
) -> Result<tokio::process::Command> {
    let proxy_url = format!("http://127.0.0.1:{port}");

    // Claude Desktop is a GUI Electron app with no CLI shim, so we spawn the app
    // bundle's own binary directly (not `open`/a wrapper) — that keeps this process
    // attached until the app quits (holding the proxy open) and lets the proxy env
    // propagate into it. Like Cursor, its Electron net stack won't honor
    // HTTPS_PROXY, so route it explicitly with Chromium's --proxy-server. Its API
    // calls verify against the macOS system trust store (Chromium net ignores
    // NODE_EXTRA_CA_CERTS *and* the --ignore-certificate-errors* switches when
    // passed via argv), so the relay CA must be trusted in the keychain — handled
    // in the System keychain by `ensure_ca_trusted` in `run`.
    let mut cmd = if is_jetbrains(agent) {
        let bin = if agent == "phpstorm" {
            crate::commands::launch::phpstorm::binary()?
        } else if agent == "android-studio" {
            crate::commands::launch::android_studio::binary()?
        } else {
            crate::commands::launch::intellij::binary()?
        };
        let mut c = tokio::process::Command::new(bin);
        c.args(&extras.args).stdin(std::process::Stdio::null());
        c
    } else if is_copilot_app(agent) || is_agy_desktop(agent) {
        let bin = if is_copilot_xcode(agent) {
            crate::commands::launch::copilot_xcode::binary()?
        } else if is_agy_desktop(agent) {
            crate::commands::launch::agy_desktop::binary()?
        } else {
            crate::commands::launch::copilot_desktop::binary()?
        };
        let mut c = tokio::process::Command::new(bin);
        if is_copilot_xcode(agent) {
            // Inherited by Xcode's Copilot CLI child; the relay carries HTTP
            // Responses, not WebSocket upgrades (same as `copilot-cli`).
            c.env("COPILOT_CLI_DISABLE_WEBSOCKET_RESPONSES", "true");
        }
        c.args(&extras.args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        c
    } else if is_claude_desktop(agent) {
        let bin = claude_desktop_binary()?;
        let mut c = tokio::process::Command::new(bin);
        c.arg(format!("--proxy-server={proxy_url}"));
        // Claude Desktop is a Chromium/Electron GUI app; launched from a terminal it
        // spews a firehose of browser-process logs to stdout/stderr. None of it is
        // actionable for the relay session, so silence the child's stdio (a GUI app
        // needs no stdin either). This does NOT touch the relay's own traffic logging,
        // which happens in the proxy, not the child. The `--wait` editors don't need
        // this — their CLI shims stay quiet — and TUI agents must keep inherited stdio.
        c.stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .stdin(std::process::Stdio::null());
        c
    } else {
        let (bin_name, args) = spawn_bin_name_and_args(agent);
        let bin = crate::commands::launch::util::resolve_binary(bin_name);
        let mut c = tokio::process::Command::new(bin);
        c.args(args);
        // Copilot uses Electron's Chromium network service for some requests.
        // That stack ignores NODE_EXTRA_CA_CERTS, so narrowly allow the SPKI of
        // Edgee's relay key instead of disabling certificate validation globally.
        // Hudsucker signs every generated leaf with this same key, making its SPKI
        // visible in the leaf even though the relay does not send the root CA.
        if let Some(arg) = copilot_vscode_spki_arg(agent, ca_key_pem)? {
            c.arg(arg);
        }
        // TUI agents relayed from `edgee launch` (currently only `copilot-cli`)
        // forward the user's flags to the spawned binary. GUI editors never have
        // extra args — their launch targets parse none — so they stay untouched.
        if !is_gui_editor(agent) {
            c.args(&extras.args);
        }
        // Cursor's Electron net module ignores HTTPS_PROXY; --proxy-server routes
        // all HTTPS traffic through the relay so BidiAppend / RunSSE are intercepted.
        // NB: Cursor's AI calls don't use Chromium's net stack — they go through a
        // Node `http2` transport in the `cursor-always-local` extension, which reads
        // NODE_EXTRA_CA_CERTS (set below) but speaks HTTP/2 by default, which the relay
        // can't MITM. `ensure_cursor_http1` writes `cursor.general.disableHttp2` (the
        // Settings → Network → HTTP Compatibility Mode → HTTP/1.1 toggle) so the
        // transport downgrades to HTTP/1.1 and the relay can see it.
        if is_cursor(agent) {
            c.arg(format!("--proxy-server={proxy_url}"));
            if preview::enabled() {
                preview::note("Cursor's settings get \"cursor.general.disableHttp2\": true at launch, so the relay can read its traffic.");
            } else {
                ensure_cursor_http1();
            }
        }
        c
    };
    cmd.env("HTTPS_PROXY", &proxy_url);
    cmd.env("HTTP_PROXY", &proxy_url);
    cmd.env("https_proxy", &proxy_url);
    cmd.env("http_proxy", &proxy_url);
    configure_pi_proxy(&mut cmd, agent, &proxy_url);
    // Exempt loopback from the proxy. The proxy env is inherited by every child
    // process the agent spawns — notably MCP servers, which commonly talk to a
    // local endpoint (`http://127.0.0.1:PORT`). Without a bypass, Node-based MCP
    // transports honor HTTP_PROXY and route those loopback calls back through the
    // relay (which can't forward arbitrary loopback plain-HTTP), so the MCP fails
    // to connect. Chromium's own `--proxy-server` already bypasses loopback; this
    // covers the env-var path the subprocesses use.
    let no_proxy = build_no_proxy();
    cmd.env("NO_PROXY", &no_proxy);
    cmd.env("no_proxy", &no_proxy);
    // Make each agent's TLS stack trust the relay CA without a system-store install:
    //  - Node agents (Claude Code) and VS Code / Copilot / Cursor read NODE_EXTRA_CA_CERTS.
    //  - Codex (Rust) reads CODEX_CA_CERTIFICATE / SSL_CERT_FILE for its own client;
    //    it does NOT read NODE_EXTRA_CA_CERTS.
    cmd.env("NODE_EXTRA_CA_CERTS", ca_path);
    cmd.env("CODEX_CA_CERTIFICATE", ca_path);
    cmd.env("EDGEE_SESSION_ID", session_id);
    cmd.env(
        "EDGEE_ORG_ID",
        crate::config::read()
            .ok()
            .and_then(|creds| creds.org_id)
            .unwrap_or_default(),
    );
    cmd.env("EDGEE_ORG_SLUG", org_slug);
    cmd.env("EDGEE_PROFILE", crate::config::active_profile_name());
    cmd.envs(extras.env.iter().map(|(k, v)| (k, v)));
    Ok(cmd)
}

/// Spawn the agent and wait for it to exit. Used by the GUI-editor and TUI paths,
/// which run the process to completion rather than racing Ctrl-C to kill it (the
/// Claude Desktop path holds the [`Child`](tokio::process::Child) from
/// [`spawn_agent`] directly so it can force-kill on interrupt).
async fn run_agent(
    agent: &str,
    port: u16,
    ca_path: &Path,
    ca_key_pem: &str,
    session_id: &str,
    org_slug: &str,
    extras: &AgentExtras,
) -> Result<std::process::ExitStatus> {
    Ok(spawn_agent(
        agent,
        port,
        ca_path,
        ca_key_pem,
        session_id,
        org_slug,
        extras,
    )?
        .wait()
        .await?)
}

/// Chromium's targeted certificate-error bypass for the persisted Copilot relay
/// key. Unlike `--ignore-certificate-errors`, this leaves normal verification in
/// place for every certificate whose SPKI does not match Edgee's local key.
fn copilot_vscode_spki_arg(agent: &str, ca_key_pem: &str) -> Result<Option<String>> {
    if !is_copilot_vscode(agent) {
        return Ok(None);
    }
    Ok(Some(format!(
        "--ignore-certificate-errors-spki-list={}",
        spki_sha256(ca_key_pem)?
    )))
}

/// Base64-encoded SHA-256 digest of a key's DER SubjectPublicKeyInfo, the format
/// Chromium expects in `--ignore-certificate-errors-spki-list`.
fn spki_sha256(key_pem: &str) -> Result<String> {
    use base64::Engine;
    use rcgen::{KeyPair, PublicKeyData};
    use sha2::{Digest, Sha256};

    let key_pair = KeyPair::from_pem(key_pem).context("parsing CA key for Chromium trust")?;
    let spki = key_pair.subject_public_key_info();
    Ok(base64::engine::general_purpose::STANDARD.encode(Sha256::digest(spki)))
}

/// Resolve the Claude Desktop executable to launch behind the relay. Claude
/// Desktop ships on macOS and Windows; we spawn the app's own binary (not
/// `open`/a shim) so the relay's proxy env and CA trust propagate to it.
pub(crate) fn claude_desktop_binary() -> Result<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let mut candidates = vec![PathBuf::from("/Applications/Claude.app/Contents/MacOS/Claude")];
        if let Some(home) = home_dir() {
            candidates.push(home.join("Applications/Claude.app/Contents/MacOS/Claude"));
        }
        candidates.into_iter().find(|p| p.exists()).ok_or_else(|| {
            anyhow::anyhow!(
                "Claude Desktop not found. Install it from https://claude.ai/download \
                 (looked in /Applications and ~/Applications)."
            )
        })
    }
    #[cfg(target_os = "windows")]
    {
        let mut candidates: Vec<PathBuf> = [
            std::env::var_os("LOCALAPPDATA")
                .map(|a| PathBuf::from(a).join("AnthropicClaude").join("claude.exe")),
            std::env::var_os("PROGRAMFILES")
                .map(|a| PathBuf::from(a).join("Claude").join("claude.exe")),
        ]
        .into_iter()
        .flatten()
        .collect();
        if let Some(msix) = msix_claude_binary() {
            candidates.push(msix);
        }
        candidates.into_iter().find(|p| p.exists()).ok_or_else(|| {
            anyhow::anyhow!(
                "Claude Desktop not found. Install it from https://claude.ai/download."
            )
        })
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        anyhow::bail!("Claude Desktop is not available on this platform (macOS/Windows only).")
    }
}

/// Anthropic also ships Claude Desktop as an MSIX package on Windows
/// (`Get-AppxPackage *Claude*`), installed under `Program Files\WindowsApps`.
/// That directory's ACLs block a non-owning process from listing or globbing
/// it — even the package's own subfolder — so guessing the executable's name
/// or `read_dir`-ing it isn't reliable. Instead, read the package's own
/// `AppxManifest.xml`, which declares the entry-point executable's path
/// relative to the install dir (the same thing Windows itself resolves to
/// launch the app); opening one exact, already-known file is permitted even
/// where listing its parent's contents is not. Returns `None` if no matching
/// package is installed (including on non-MSIX setups, where this is just a
/// silent extra candidate).
#[cfg(target_os = "windows")]
fn msix_claude_binary() -> Option<PathBuf> {
    let output = std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "$pkg = Get-AppxPackage -Name '*Claude*' | Select-Object -First 1; \
             if ($pkg) { \
                 $manifest = [xml](Get-Content -Raw (Join-Path $pkg.InstallLocation 'AppxManifest.xml')); \
                 $exe = $manifest.Package.Applications.Application | Select-Object -First 1 -ExpandProperty Executable; \
                 Join-Path $pkg.InstallLocation $exe \
             }",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let path = String::from_utf8(output.stdout).ok()?.trim().to_string();
    if path.is_empty() {
        return None;
    }
    Some(PathBuf::from(path))
}

/// The proxy-bypass list for relayed agents: loopback (so local MCP servers and
/// other localhost services connect directly) plus any `NO_PROXY`/`no_proxy` the
/// user already had in the environment, deduplicated and order-preserving.
fn build_no_proxy() -> String {
    const LOOPBACK: &[&str] = &["localhost", "127.0.0.1", "::1"];
    let inherited = std::env::var("NO_PROXY")
        .or_else(|_| std::env::var("no_proxy"))
        .unwrap_or_default();

    let mut entries: Vec<String> = LOOPBACK.iter().map(|s| s.to_string()).collect();
    for part in inherited.split(',') {
        let part = part.trim();
        if !part.is_empty() && !entries.iter().any(|e| e.eq_ignore_ascii_case(part)) {
            entries.push(part.to_string());
        }
    }
    entries.join(",")
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}

fn print_banner(
    addr: &SocketAddr,
    cert_path: &Path,
    log_output: Option<&Path>,
    gateway: &GatewayTarget,
    session_id: &str,
    org_slug: &str,
) -> Result<()> {
    println!("{}", style("edgee relay").bold().green());
    println!("  proxy:    http://{addr}");
    println!("  CA cert:  {}", cert_path.display());
    println!(
        "  gateway:  {}://{}  (reroute /v1/messages, /v1/responses, /v1/chat/completions)",
        gateway.scheme, gateway.authority
    );
    println!("  session:  {session_id}");
    println!(
        "  console:  {}",
        crate::config::console_launch_session_url(Some(org_slug), session_id)?
    );
    match log_output {
        Some(p) => println!("  logs:     {}", p.display()),
        None => println!("  logs:     disabled"),
    }
    println!();
    Ok(())
}

/// Hint printed before launching Claude Desktop behind the relay. Unlike the
/// passthrough editors, Claude Desktop is a GUI app we spawn ourselves, so we just
/// tell the user to quit any pre-existing instance first — the proxy env only
/// reaches a freshly spawned process.
///
/// Also states the surface limit: this target routes Claude Code, not the app's own
/// chat. See [`INFERENCE_HOSTS`] — chat POSTs `claude.ai/api/organizations/{org}/
/// chat_conversations/{uuid}/completion`, a host the relay never decrypts, so the
/// silence would otherwise read as "the whole app is covered".
fn print_claude_desktop_hint() {
    println!(
        "{}",
        style("Launching Claude Desktop (the Claude app) behind the relay.").bold()
    );
    println!(
        "  {} {}",
        style("routes:").dim(),
        style("Claude Code").cyan()
    );
    println!(
        "  {}",
        style("Quit any running Claude Desktop first — the proxy env only applies to a").dim()
    );
    println!(
        "  {}",
        style("freshly spawned instance. Its traffic then reroutes through the gateway.").dim()
    );
    println!();
    println!(
        "  {}",
        style("The app's own chat is NOT routed: it talks to claude.ai directly, so those").yellow()
    );
    println!(
        "  {}",
        style("conversations bill your Claude plan and never reach Edgee — they won't").yellow()
    );
    println!(
        "  {}",
        style("appear in your stats. Only Claude Code goes through the gateway.").yellow()
    );
    println!();
}

fn print_gui_editor_hint(agent: &str) {
    let app = editor_app_name(agent);
    if is_jetbrains(agent) {
        println!("Launching {app} with Copilot through Edgee.");
        println!("Quit all {app} windows first so Copilot receives the connection settings.");
        println!("Install and sign in to the GitHub Copilot plugin. Usage is grouped under Copilot.");
        println!("IDE HTTP Proxy settings override the launch environment; use No proxy there to use Edgee.");
        println!("Keep this command running, and quit {app} before stopping it with Ctrl-C.");
        return;
    }
    let (cli, launch, feature) = if is_cursor(agent) {
        ("cursor", "cursor --wait", "Cursor AI")
    } else {
        ("code", "code --wait", "Copilot Chat")
    };
    println!(
        "{}",
        style(format!("Launching {app} ({launch}) behind the relay.")).bold()
    );
    println!(
        "  {}",
        style(format!(
            "Quit any running {app} first: `{cli}` hands the request to the instance"
        ))
        .dim()
    );
    println!(
        "  {}",
        style("already running, which was started without the relay's proxy env — its").dim()
    );
    println!(
        "  {}",
        style(format!(
            "{feature} traffic would bypass the gateway entirely. A freshly spawned"
        ))
        .dim()
    );
    println!("  {}", style("instance reroutes through it.").dim());
    for line in macos_cli_path_hint(agent).unwrap_or_default() {
        println!("  {}", style(line).dim());
    }
    println!();
}

/// Printed when a GUI editor's `--wait` CLI returns (the window it opened closed)
/// while the relay stays up for whatever windows are still open. Says why the
/// proxy is still listening, and what stopping it costs.
fn print_relay_still_serving(addr: &SocketAddr, agent: &str) {
    let app = editor_app_name(agent);
    println!();
    println!(
        "{}",
        style(format!(
            "{app} launcher exited — relay still serving on http://{addr}"
        ))
        .bold()
    );
    println!(
        "  {}",
        style(format!(
            "Any other {app} window is still routed through it. Ctrl-C to stop the"
        ))
        .dim()
    );
    println!(
        "  {}",
        style(format!(
            "relay — {app} windows left open then lose gateway routing."
        ))
        .dim()
    );
    println!();
}

fn print_external_help(addr: &SocketAddr, cert_path: &Path) {
    println!("{}", style("To relay an external process:").bold());
    println!("  export HTTPS_PROXY=http://{addr}");
    println!(
        "  export NODE_EXTRA_CA_CERTS={}   # Node/Claude Code",
        cert_path.display()
    );
    println!("  # GUI apps (Claude Desktop): trust the CA in the system keychain");
    println!();
    println!("{}", style("Ctrl-C to stop.").dim());
    println!();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phpstorm_uses_copilot_subscription_and_editor_lifecycle() {
        assert_eq!(canonicalize_target("phpstorm"), Some("phpstorm"));
        assert_eq!(key_provider("phpstorm"), "copilot");
        assert!(uses_upstream_credentials("phpstorm"));
        assert!(intercepts_copilot_hosts("phpstorm"));
        assert!(is_gui_editor("phpstorm"));
        assert_eq!(editor_app_name("phpstorm"), "PHPStorm");
        assert!(!uses_trusted_copilot_ca("phpstorm"));
    }

    #[test]
    fn android_studio_uses_copilot_subscription_and_editor_lifecycle() {
        assert_eq!(canonicalize_target("android-studio"), Some("android-studio"));
        assert!(TARGETS.contains(&"android-studio"));
        assert_eq!(key_provider("android-studio"), "copilot");
        assert!(uses_upstream_credentials("android-studio"));
        assert!(intercepts_copilot_hosts("android-studio"));
        assert!(is_gui_editor("android-studio"));
        assert!(is_jetbrains("android-studio"));
        assert_eq!(editor_app_name("android-studio"), "Android Studio");
        assert!(!uses_trusted_copilot_ca("android-studio"));
    }

    #[test]
    fn pi_and_omp_receive_runtime_proxy_settings() {
        let proxy = "http://127.0.0.1:41900";
        for (target, vars) in [
            ("pi", vec![("NODE_USE_ENV_PROXY", "1")]),
            ("omp", vec![("PI_PROXY", proxy), ("PI_PROXY_GITHUB_COPILOT", proxy)]),
        ] {
            let mut cmd = tokio::process::Command::new(target);
            configure_pi_proxy(&mut cmd, target, proxy);
            for (name, value) in vars {
                assert!(cmd.as_std().get_envs().any(|(key, val)| key == name && val == Some(std::ffi::OsStr::new(value))));
            }
        }
    }

    #[test]
    fn pi_and_omp_relay_preserve_provider_credentials() {
        for target in ["pi", "omp"] {
            assert_eq!(canonicalize_target(target), Some(target));
            assert_eq!(key_provider(target), "pi");
            assert!(uses_upstream_credentials(target));
            assert!(intercepts_copilot_hosts(target));
            assert!(!is_gui_editor(target));
            assert!(!uses_trusted_copilot_ca(target));
            assert_eq!(spawn_bin_name_and_args(target), (target, &[][..]));
        }
    }

    #[test]
    fn agy_relays_on_the_google_plan_under_the_antigravity_key() {
        assert_eq!(canonicalize_target("agy"), Some("agy"));
        assert_eq!(key_provider("agy"), "antigravity");
        assert!(uses_upstream_credentials("agy"));
        assert_eq!(extra_intercept_hosts("agy"), handler::CODE_ASSIST_HOSTS);
        assert!(!intercepts_copilot_hosts("agy"));
        assert!(!is_gui_editor("agy"));
        assert!(!uses_trusted_copilot_ca("agy"));
        assert_eq!(spawn_bin_name_and_args("agy"), ("agy", &[][..]));
        for target in ["claude", "codex", "copilot-cli", "opencode", "cursor"] {
            assert_ne!(extra_intercept_hosts(target), handler::CODE_ASSIST_HOSTS, "{target}");
        }
    }

    #[test]
    fn agy_desktop_relays_like_agy_but_runs_as_a_desktop_app() {
        assert_eq!(canonicalize_target("agy-desktop"), Some("agy-desktop"));
        assert_eq!(key_provider("agy-desktop"), "antigravity");
        assert!(uses_upstream_credentials("agy-desktop"));
        assert_eq!(extra_intercept_hosts("agy-desktop"), handler::CODE_ASSIST_HOSTS);
        assert!(is_antigravity("agy-desktop"));
        // The desktop lifecycle (kill the app before the proxy), not the TUI one.
        assert!(!is_agy("agy-desktop"));
        assert!(!is_gui_editor("agy-desktop"));
        assert!(!uses_trusted_copilot_ca("agy-desktop"));
    }

    #[test]
    fn agy_trust_dir_goes_first_and_keeps_the_system_dirs() {
        let dir = Path::new("/home/u/.edgee/relay-ca/antigravity-trust");
        assert_eq!(
            ssl_cert_dir_with(dir, None),
            "/home/u/.edgee/relay-ca/antigravity-trust:/etc/ssl/certs:/etc/pki/tls/certs"
        );
        assert_eq!(
            ssl_cert_dir_with(dir, Some("/opt/certs".into())),
            "/home/u/.edgee/relay-ca/antigravity-trust:/opt/certs"
        );
    }

    #[test]
    fn intellij_uses_copilot_subscription_and_editor_lifecycle() {
        assert_eq!(canonicalize_target("intellij"), Some("intellij"));
        assert_eq!(key_provider("intellij"), "copilot");
        assert!(uses_upstream_credentials("intellij"));
        assert!(intercepts_copilot_hosts("intellij"));
        assert!(is_gui_editor("intellij"));
        assert_eq!(editor_app_name("intellij"), "IntelliJ IDEA");
        assert!(!is_copilot_vscode("intellij"));
    }

    #[test]
    fn copilot_desktop_preserves_subscription_and_intercepts_copilot_hosts() {
        assert_eq!(canonicalize_target("copilot-desktop"), Some("copilot-desktop"));
        assert_eq!(key_provider("copilot-desktop"), "copilot");
        assert!(uses_upstream_credentials("copilot-desktop"));
        assert!(intercepts_copilot_hosts("copilot-desktop"));
        assert!(!is_gui_editor("copilot-desktop"));
        assert!(!is_claude_desktop("copilot-desktop"));
    }

    #[test]
    fn copilot_xcode_runs_like_the_copilot_app() {
        assert_eq!(canonicalize_target("copilot-xcode"), Some("copilot-xcode"));
        assert_eq!(canonicalize_target("xcode-copilot"), Some("copilot-xcode"));
        assert!(TARGETS.contains(&"copilot-xcode"));
        assert_eq!(key_provider("copilot-xcode"), "copilot");
        assert!(uses_upstream_credentials("copilot-xcode"));
        assert!(intercepts_copilot_hosts("copilot-xcode"));
        assert!(uses_trusted_copilot_ca("copilot-xcode"));
        assert!(is_copilot_app("copilot-xcode"));
        assert!(!is_gui_editor("copilot-xcode"));
        assert!(!is_copilot_desktop("copilot-xcode"));
    }

    #[test]
    fn parses_default_gateway() {
        let gw =
            build_gateway_target("https://edgee.io", "k".into(), "s".into(), None, false, None, None)
                .unwrap();
        assert_eq!(gw.scheme, Scheme::HTTPS);
        assert_eq!(gw.authority.as_str(), "edgee.io");
        assert_eq!(gw.base_path, "");
    }

    #[test]
    fn parses_local_override() {
        let gw =
            build_gateway_target("http://127.0.0.1:9999", "k".into(), "s".into(), None, false, None, None)
                .unwrap();
        assert_eq!(gw.scheme.as_str(), "http");
        assert_eq!(gw.authority.as_str(), "127.0.0.1:9999");
        assert_eq!(gw.base_path, "");
    }

    #[test]
    fn canonicalize_maps_copilot_vscode_aliases() {
        for a in ["copilot-vscode", "vscode-copilot", "vscode", "code"] {
            assert_eq!(canonicalize_target(a), Some("copilot-vscode"), "{a}");
        }
        // The Copilot CLI is its own canonical target, not a VS Code alias, and
        // bare `copilot` maps to neither.
        assert_eq!(canonicalize_target("copilot-cli"), Some("copilot-cli"));
        assert_eq!(canonicalize_target("copilot"), None);
        assert_eq!(canonicalize_target("claude"), Some("claude"));
        assert_eq!(canonicalize_target("codex"), Some("codex"));
        assert_eq!(canonicalize_target("cursor"), Some("cursor"));
        assert_eq!(canonicalize_target("opencode"), Some("opencode"));
        assert_eq!(canonicalize_target("unknown"), None);
    }

    #[test]
    fn copilot_cli_is_not_copilot_vscode_and_not_a_gui_editor() {
        assert!(is_copilot_cli("copilot-cli"));
        assert!(!is_copilot_cli("copilot-vscode"));
        assert!(!is_copilot_vscode("copilot-cli"));
        assert!(!is_gui_editor("copilot-cli"));
        assert!(uses_trusted_copilot_ca("copilot-cli"));
        assert!(uses_trusted_copilot_ca("copilot-desktop"));
        assert!(uses_trusted_copilot_ca("copilot-vscode"));
        assert!(!uses_trusted_copilot_ca("intellij"));
        // Both Copilot surfaces need the Copilot-only hosts MITM'd.
        assert!(intercepts_copilot_hosts("copilot-cli"));
        assert!(intercepts_copilot_hosts("copilot-vscode"));
        assert!(!intercepts_copilot_hosts("claude"));
        assert!(!intercepts_copilot_hosts("cursor"));
        // OpenCode may use Copilot through its own provider configuration.
        assert!(intercepts_copilot_hosts("opencode"));
    }

    #[test]
    fn opencode_relay_uses_its_own_key_and_binary() {
        assert!(is_provider_cli("opencode"));
        assert!(uses_upstream_credentials("opencode"));
        assert_eq!(key_provider("opencode"), "opencode");
        assert_eq!(spawn_bin_name_and_args("opencode"), ("opencode", &[][..]));
    }

    #[test]
    fn copilot_cli_reroute_uses_copilot_key() {
        assert_eq!(key_provider("copilot-cli"), "copilot");
    }

    #[test]
    fn copilot_cli_spawns_the_copilot_binary_not_its_own_target_name() {
        // Regression: the launch target is `copilot-cli` (paired with
        // `copilot-vscode`), but the installed binary is just `copilot` — spawning
        // "copilot-cli" as a binary name fails with ENOENT.
        assert_eq!(spawn_bin_name_and_args("copilot-cli"), ("copilot", &[][..]));
        // Every other TUI agent still spawns its own name verbatim.
        assert_eq!(spawn_bin_name_and_args("claude"), ("claude", &[][..]));
        assert_eq!(spawn_bin_name_and_args("codex"), ("codex", &[][..]));
    }

    #[tokio::test]
    async fn concurrent_relays_have_isolated_listeners() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let first = bind_listener("claude", None).await.unwrap();
        let second = bind_listener("claude", None).await.unwrap();
        let first_addr = first.local_addr().unwrap();
        let second_addr = second.local_addr().unwrap();
        assert_ne!(first_addr, second_addr);
        assert!(first_addr.ip().is_loopback());
        assert!(second_addr.ip().is_loopback());

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut first_client = tokio::net::TcpStream::connect(first_addr).await.unwrap();
            let mut second_client = tokio::net::TcpStream::connect(second_addr).await.unwrap();
            let (mut first_server, _) = first.accept().await.unwrap();
            let (mut second_server, _) = second.accept().await.unwrap();
            first_server.write_all(b"first").await.unwrap();
            second_server.write_all(b"other").await.unwrap();
            let mut response = [0; 5];
            first_client.read_exact(&mut response).await.unwrap();
            assert_eq!(&response, b"first");
            second_client.read_exact(&mut response).await.unwrap();
            assert_eq!(&response, b"other");
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn explicit_port_stays_reserved_until_listener_drops() {
        let first = bind_listener("claude", Some(0)).await.unwrap();
        let addr = first.local_addr().unwrap();
        let error = bind_listener("codex", Some(addr.port()))
            .await
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::AddrInUse,
        );
        drop(first);
        let next = bind_listener("codex", Some(addr.port()))
            .await
            .unwrap();
        assert_eq!(next.local_addr().unwrap(), addr);
    }

    #[test]
    fn canonicalize_maps_claude_desktop_aliases() {
        for a in ["claude-desktop", "claude_desktop"] {
            assert_eq!(canonicalize_target(a), Some("claude-desktop"), "{a}");
        }
    }

    #[test]
    fn claude_desktop_is_not_a_passthrough_editor() {
        assert!(is_claude_desktop("claude-desktop"));
        // It's a GUI app we launch, but NOT a passthrough editor: it routes
        // through the real Claude provider pipeline, so passthrough stays off.
        assert!(!is_gui_editor("claude-desktop"));
        assert!(!is_claude_desktop("cursor"));
        assert!(!is_claude_desktop("claude"));
    }

    #[test]
    fn claude_desktop_reroute_uses_claude_desktop_key() {
        assert_eq!(key_provider("claude-desktop"), "claude_desktop");
    }

    #[test]
    fn claude_desktop_ca_is_name_constrained() {
        // The claude-desktop CA gets system-keychain trust, so it must be limited to
        // Anthropic. The shared CA must stay unconstrained (it MITMs other providers).
        let (constrained, _) = generate_ca(CLAUDE_DESKTOP_CA_CN, &["anthropic.com"]).unwrap();
        assert!(constrained.contains("BEGIN CERTIFICATE"));
        let (shared, _) = generate_ca("Edgee CA", &[]).unwrap();
        // A name-constrained cert carries the extension, so its DER is meaningfully
        // larger; the unconstrained one omits it. Guards against dropping the arg.
        assert!(
            constrained.len() > shared.len(),
            "constrained CA should carry the name-constraints extension"
        );
    }

    #[test]
    fn copilot_vscode_gets_a_targeted_chromium_spki_allowlist() {
        use base64::Engine;

        let (_, key_pem) = generate_ca(COPILOT_CA_CN, &["githubcopilot.com"]).unwrap();
        let fingerprint = spki_sha256(&key_pem).unwrap();
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(&fingerprint)
            .unwrap();
        assert_eq!(decoded.len(), 32, "SHA-256 digest must be 32 bytes");

        let arg = copilot_vscode_spki_arg("copilot-vscode", &key_pem)
            .unwrap()
            .expect("VS Code should receive the Chromium allowlist");
        assert_eq!(
            arg,
            format!("--ignore-certificate-errors-spki-list={fingerprint}")
        );
        assert!(copilot_vscode_spki_arg("copilot-cli", &key_pem)
            .unwrap()
            .is_none());
        assert!(copilot_vscode_spki_arg("cursor", &key_pem)
            .unwrap()
            .is_none());
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn cert_sha1_parses_pem_to_forty_hex_uppercase() {
        // The in-process fingerprint must match the keychain's `-Z` form: 40
        // uppercase hex chars, no separators. Guards the PEM→DER→SHA-1 path that
        // replaced the external `openssl` call.
        let (pem, _) = generate_ca(CLAUDE_DESKTOP_CA_CN, &["anthropic.com"]).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("ca.pem");
        std::fs::write(&path, &pem).unwrap();
        let sha1 = cert_sha1(&path).expect("fingerprint");
        assert_eq!(sha1.len(), 40, "SHA-1 hex is 40 chars, got {sha1:?}");
        assert!(
            sha1.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_lowercase()),
            "expected uppercase hex, got {sha1:?}"
        );
    }

    #[test]
    fn copilot_vscode_agent_aliases_recognized() {
        for a in ["copilot-vscode", "vscode-copilot", "code", "vscode"] {
            let canon = canonicalize_target(a).unwrap();
            assert!(
                is_copilot_vscode(canon),
                "{a} should canonicalize to copilot-vscode"
            );
        }
        assert!(!is_copilot_vscode("claude"));
        assert!(!is_copilot_vscode("codex"));
        assert!(!is_copilot_vscode("copilot-cli"));
    }

    #[test]
    fn copilot_vscode_reroute_uses_copilot_key() {
        for a in ["copilot-vscode", "vscode-copilot", "code", "vscode"] {
            let canon = canonicalize_target(a).unwrap();
            assert_eq!(key_provider(canon), "copilot");
        }
        // Real providers back their own key.
        assert_eq!(key_provider("claude"), "claude");
        assert_eq!(key_provider("codex"), "codex");
    }

    #[test]
    fn cursor_agent_recognized() {
        assert!(is_cursor("cursor"));
        assert!(!is_cursor("claude"));
        assert!(!is_cursor("code"));
        // Both Copilot-in-VS-Code and Cursor are GUI editors; TUI agents are not.
        assert!(is_gui_editor("cursor"));
        assert!(is_gui_editor("copilot-vscode"));
        assert!(!is_gui_editor("claude"));
        assert!(!is_gui_editor("codex"));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn macos_path_hint_targets_the_right_editor_cli() {
        let cursor = macos_cli_path_hint("cursor").unwrap().join(" ");
        assert!(cursor.contains("Install 'cursor' command"));
        let vscode = macos_cli_path_hint("copilot-vscode").unwrap().join(" ");
        assert!(vscode.contains("Shell Command: Install 'code' command in PATH"));
        // TUI agents resolve their own binary — no editor Command Palette to point at.
        assert!(macos_cli_path_hint("claude").is_none());
        assert!(macos_cli_path_hint("codex").is_none());
    }

    #[test]
    #[cfg(not(target_os = "macos"))]
    fn path_hint_is_macos_only() {
        assert!(macos_cli_path_hint("cursor").is_none());
        assert!(macos_cli_path_hint("copilot-vscode").is_none());
    }

    #[test]
    fn editor_app_names_match_their_target() {
        assert_eq!(editor_app_name("cursor"), "Cursor");
        for a in ["copilot-vscode", "vscode-copilot", "code", "vscode"] {
            let canon = canonicalize_target(a).unwrap();
            assert_eq!(editor_app_name(canon), "VS Code", "{a}");
        }
    }

    #[test]
    fn cursor_reroute_uses_cursor_key() {
        assert_eq!(key_provider("cursor"), "cursor");
    }

    #[test]
    fn rejects_url_without_host() {
        // A path-only URI has no authority → reroute target can't be built.
        assert!(
            build_gateway_target("/no/host", "k".into(), "s".into(), None, false, None, None).is_err()
        );
    }

    #[test]
    fn no_proxy_includes_loopback() {
        let list = build_no_proxy();
        for h in ["localhost", "127.0.0.1", "::1"] {
            assert!(list.split(',').any(|e| e == h), "missing {h} in {list}");
        }
    }

    #[test]
    fn cursor_http1_creates_settings_when_empty() {
        let body = cursor_settings_with_http1("").unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["cursor.general.disableHttp2"], serde_json::json!(true));
        assert!(body.ends_with('\n'));
    }

    #[test]
    fn cursor_http1_merges_and_preserves_existing_keys() {
        let existing = r#"{"editor.fontSize": 14, "cursor.general.disableHttp2": false}"#;
        let body = cursor_settings_with_http1(existing).unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["cursor.general.disableHttp2"], serde_json::json!(true));
        assert_eq!(v["editor.fontSize"], serde_json::json!(14));
    }

    #[test]
    fn cursor_http1_noop_when_already_set() {
        let existing = r#"{"cursor.general.disableHttp2": true}"#;
        assert_eq!(cursor_settings_with_http1(existing), Ok(None));
    }

    #[test]
    fn cursor_http1_refuses_to_clobber_unparseable() {
        // A file with comments (valid JSONC, invalid JSON) must be left untouched.
        let jsonc = "{\n  // proxy tweak\n  \"editor.fontSize\": 14\n}";
        assert_eq!(cursor_settings_with_http1(jsonc), Err(()));
    }
}
