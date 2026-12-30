use anyhow::{Context, Result};

setup_command! {}

pub async fn run(_: Options) -> Result<()> {
    let socket = crate::reflex::daemon::socket()?;
    let status = reflex_proxy::daemon::status(&socket).await.context(
        "Cannot reach Reflex. Start an annotated session first, e.g. `EDGEE_ANNOTATE=1 edgee launch claude`",
    )?;
    let url = status.page.context(
        "Reflex is not serving the annotation page. Run `edgee reflex stop`, then relaunch your annotated agent",
    )?;
    println!("{url}");
    open::that(&url).context("Could not open the browser. Open the URL above manually")
}
