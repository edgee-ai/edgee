use std::io::Write;

use anyhow::{Context, Result};

setup_command! {}

pub async fn run(_: Options) -> Result<()> {
    let socket = crate::reflex::daemon::socket()?;
    let page = reflex_proxy::daemon::page_url(&socket).await.context(
        "Cannot reach Reflex. Start an annotated session first, e.g. `EDGEE_ANNOTATE=1 edgee launch claude`",
    )?;
    let url = page.context(
        "Reflex is not serving a private annotation page. Run `edgee reflex stop`, then relaunch your annotated agent",
    )?;
    // The browser launcher's arguments can be visible to other users. Pass only a
    // filename, replacing it atomically in the daemon's private directory.
    let dir = crate::reflex::daemon::dir()?;
    let path = dir.join("annotate.html");
    let mut redirect = tempfile::NamedTempFile::new_in(&dir)?;
    write!(
        redirect,
        r#"<!doctype html><meta http-equiv="refresh" content="0;url={url}">"#
    )?;
    redirect.persist(&path)?;
    open::that(path).context(
        "Could not open the browser. Check your default browser and run `edgee annotate` again",
    )
}
