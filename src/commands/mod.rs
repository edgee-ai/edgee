#[macro_use]
mod macros;

pub mod claude_settings;
pub(crate) mod util;

setup_commands! {
    /// Install shell aliases for Edgee launch commands
    Alias(alias),
    /// Authenticate with Edgee
    Auth(auth),
    /// Launch an AI tool routed through Edgee
    Launch(launch),
    [cfg(all(feature = "reflex", unix))]
    /// Open the shared annotation page in your browser
    Annotate(annotate),
    /// Print what Edgee injects into a harness, without launching it
    PrintConfig(print_config),
    /// Show and install the plugins your organization has assigned to you
    Plugins(plugins),
    /// Configure compression settings for a coding-agent key
    Settings(settings),
    /// Show stored session stats
    #[command(visible_alias = "report")]
    Stats(stats),
    /// Render the Edgee statusline and manage the Copilot CLI integration
    Statusline(statusline),
    /// Relay LLM API traffic through the Edgee gateway via a local MITM proxy
    #[command(hide = true)]
    Relay(relay),
    /// Reset Edgee credentials and connection mode
    Reset(reset),
    [cfg(all(feature = "reflex", unix))]
    /// Install and test Reflex, Edgee's turn classifier, on this machine
    Reflex(reflex),
    [cfg(feature = "self-update")]
    /// Update Edgee
    #[command(visible_alias = "self-update")]
    Update(update),

}
