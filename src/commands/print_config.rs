//! `edgee print-config <harness>`: what `edgee launch <harness>` would inject
//! into the agent, printed instead of launched. See `launch/preview.rs`.

use anyhow::Result;

use crate::commands::launch::{self, preview, reroute};

#[derive(Debug, clap::Parser)]
pub struct Options {
    /// Also copy the printout to the clipboard.
    #[arg(long)]
    copy: bool,
    /// The harness, named as for `edgee launch`.
    #[command(subcommand)]
    harness: launch::Command,
}

pub async fn run(opts: Options) -> Result<()> {
    launch::preflight_check(&opts.harness)?;
    preview::enable(launch::target_name(&opts.harness), opts.copy);
    let reroute = reroute::Options::default().resolve().await?;
    launch::dispatch(opts.harness, &reroute).await
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    #[test]
    fn copy_goes_before_the_harness_and_agent_flags_pass_through() {
        let opts =
            crate::Options::try_parse_from(["edgee", "print-config", "--copy", "claude", "--copy"])
                .expect("parses");
        let crate::commands::Command::PrintConfig(print) = opts.command else {
            panic!("wrong command")
        };
        assert!(print.copy);
        match print.harness {
            crate::commands::launch::Command::Claude(c) => assert_eq!(c.args, ["--copy"]),
            other => panic!("wrong harness: {other:?}"),
        }
    }

    #[test]
    fn harnesses_use_their_launch_names_and_aliases() {
        for name in ["claude-desktop", "copilot-vscode", "chatgpt", "intellij"] {
            assert!(
                crate::Options::try_parse_from(["edgee", "print-config", name]).is_ok(),
                "{name}"
            );
        }
        assert!(
            crate::Options::try_parse_from(["edgee", "launch", "--print-config", "claude"])
                .is_err()
        );
    }
}
