//! `edgee-reflex-runtime`: Reflex Code's daemon built for a GPU the Edgee CLI's own build leaves
//! out (an NVIDIA one, with the `cuda` feature). The CLI installs it with `edgee reflex pull`
//! and starts it in place of its own daemon; nobody needs to run it by hand.

use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "edgee-reflex-runtime",
    version,
    about = "Reflex Code's daemon, for the Edgee CLI to start"
)]
struct Options {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Serve a model on this runtime's GPU, as the CLI's daemon does
    Daemon {
        /// The folder of the daemon's socket and lock
        #[arg(long)]
        dir: PathBuf,
        /// The model bundle to serve
        #[arg(long)]
        bundle: PathBuf,
        /// EDGEE_REFLEX_DEVICE as the CLI read it
        #[arg(long, default_value = "auto")]
        setting: String,
        /// The CLI version it serves for
        #[arg(long)]
        edgee: String,
    },
    /// Answer a bundle's reference messages on this runtime's GPU and print how it did (JSON)
    Check {
        #[arg(long)]
        bundle: PathBuf,
    },
    /// Say whether this runtime has a GPU it can use (JSON)
    Probe,
}

fn main() -> Result<()> {
    match Options::parse().command {
        Command::Daemon {
            dir,
            bundle,
            setting,
            edgee,
        } => daemon(dir, bundle, setting, edgee),
        Command::Check { bundle } => {
            println!("{}", serde_json::to_string(&check(&bundle))?);
            Ok(())
        }
        Command::Probe => {
            println!("{}", serde_json::to_string(&probe())?);
            Ok(())
        }
    }
}

#[cfg(unix)]
fn daemon(dir: PathBuf, bundle: PathBuf, setting: String, edgee: String) -> Result<()> {
    use reflex_runtime::daemon::{run, Options};
    let device = gpu()?;
    let dtype = reflex_model::session_dtype(&device);
    let options = Options {
        dir,
        bundle,
        device,
        dtype,
        setting,
        edgee,
        idle: std::time::Duration::from_secs(15 * 60),
    };
    tokio::runtime::Runtime::new()?.block_on(run(options))
}

#[cfg(not(unix))]
fn daemon(_: PathBuf, _: PathBuf, _: String, _: String) -> Result<()> {
    anyhow::bail!("Reflex's daemon runs on Linux and macOS only")
}

/// The GPU this runtime was built for. Unlike the CLI, it never falls back to the CPU: the CLI
/// runs the CPU itself, and a runtime with no GPU should fail so the CLI can say why.
fn gpu() -> Result<reflex_model::Device> {
    #[cfg(feature = "cuda")]
    {
        use anyhow::Context;
        reflex_model::Device::new_cuda(0).context("No NVIDIA GPU this runtime can use")
    }
    #[cfg(all(feature = "metal", not(feature = "cuda")))]
    {
        use anyhow::Context;
        reflex_model::Device::new_metal(0).context("No Metal GPU this runtime can use")
    }
    #[cfg(not(any(feature = "cuda", feature = "metal")))]
    {
        anyhow::bail!("This runtime was built without a GPU backend")
    }
}

fn backend() -> &'static str {
    if cfg!(feature = "cuda") {
        "cuda"
    } else if cfg!(feature = "metal") {
        "metal"
    } else {
        "none"
    }
}

fn probe() -> reflex_runtime::Probe {
    match gpu() {
        Ok(device) => reflex_runtime::Probe {
            backend: backend().into(),
            ok: true,
            device: reflex_model::device_name(&device).into(),
            error: None,
        },
        Err(e) => reflex_runtime::Probe {
            backend: backend().into(),
            ok: false,
            device: String::new(),
            error: Some(format!("{e:#}")),
        },
    }
}

fn check(bundle: &std::path::Path) -> reflex_runtime::CheckReport {
    let device = match gpu() {
        Ok(device) => device,
        Err(e) => {
            return reflex_runtime::CheckReport {
                device: String::new(),
                dtype: String::new(),
                evaluation: None,
                error: Some(format!("{e:#}")),
            }
        }
    };
    let dtype = reflex_model::session_dtype(&device);
    let outcome = reflex_model::reference::Reference::read(bundle).and_then(|reference| {
        let model = reflex_model::Bundle::load(bundle, &device, dtype)?;
        reflex_model::reference::evaluate(&model, &reference.all(), dtype)
    });
    let (evaluation, error) = match outcome {
        Ok(e) => (Some(e), None),
        Err(e) => (None, Some(format!("{e:#}"))),
    };
    reflex_runtime::CheckReport {
        device: reflex_model::device_name(&device).into(),
        dtype: reflex_runtime::dtype_name(dtype).into(),
        evaluation,
        error,
    }
}
