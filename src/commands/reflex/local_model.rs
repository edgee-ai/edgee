//! Offline selection, first install and partial repair for local Reflex servers.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};

use super::{installed_files, listed_files, look, stage, stage_files, Remote};
use crate::reflex::{self, Manifest};

// A run name alone doesn't identify the default model. A custom manifest may
// even have been edited in place without updating files.json.
fn check_destination(dir: &Path, remote: &Remote) -> Result<()> {
    let manifest = dir.join("reflex.json");
    ensure!(
        !dir.is_symlink()
            && listed_files(dir).as_ref() == Some(&remote.files)
            && (!manifest.try_exists()?
                || remote.files.get("reflex.json").is_some_and(|entry| {
                    fs::read(&manifest)
                        .is_ok_and(|bytes| format!("{:x}", Sha256::digest(bytes)) == entry.sha256)
                })),
        "Move {} aside or use --model with a compatible bundle. Cannot safely replace this folder.",
        dir.display()
    );
    Ok(())
}

async fn repair(
    models: &Path,
    dir: &Path,
    remote: &Remote,
    compatible: fn(&Manifest) -> bool,
) -> Result<()> {
    check_destination(dir, remote)?;
    let mut missing = remote.files.clone();
    missing.retain(|name, entry| !entry.installed_at(&dir.join(name)));
    ensure!(
        !missing.is_empty(),
        "Cannot repair this model automatically. Use --model with a compatible Reflex Code bundle."
    );
    eprintln!("  Repairing the local Reflex Code installation…");
    let staging = stage_files(&remote.source, &missing, models)
        .await
        .context(
            "Could not repair Reflex Code. Check your connection and free disk space, then retry.",
        )?;
    if missing.contains_key("reflex.json") {
        let manifest = Manifest::read(staging.path())?;
        ensure!(
            manifest.run == remote.manifest.run && compatible(&manifest),
            "The downloaded model is incompatible. Use --model with a compatible Reflex Code bundle."
        );
    }

    // Recheck the destination and skip files another process repaired while we downloaded.
    check_destination(dir, remote)?;
    for (name, entry) in missing {
        let target = dir.join(&name);
        if !entry.installed_at(&target) {
            fs::rename(staging.path().join(name), target)?;
        }
    }
    Ok(())
}

pub(super) async fn model_dir(
    explicit: Option<PathBuf>,
    models: &Path,
    source: &str,
    compatible: fn(&Manifest) -> bool,
) -> Result<PathBuf> {
    if let Some(dir) = explicit {
        return Ok(dir);
    }
    let installed = reflex::installed_in(models)?
        .into_iter()
        .filter(|(dir, _)| {
            Manifest::read(dir).is_ok_and(|m| compatible(&m))
                && installed_files(dir).is_some_and(|files| {
                    [
                        "model.safetensors",
                        "head.safetensors",
                        "tokenizer.json",
                        "config.json",
                    ]
                    .iter()
                    .all(|name| files.contains_key(*name))
                })
        })
        .max_by_key(|(_, modified)| *modified);
    if let Some((dir, _)) = installed {
        return Ok(dir);
    }

    let remote = look(source).await.context(
        "Could not check the default model. Connect to Hugging Face or use --model with a local bundle.",
    )?;
    let dir = models.join(&remote.manifest.run);
    if dir.try_exists()? {
        repair(models, &dir, &remote, compatible).await?;
        return Ok(dir);
    }
    eprintln!("  No compatible model found. Downloading Reflex Code from Hugging Face (~1.21 GB)…");
    let (staging, manifest) = stage(&remote.source, &remote.files, models).await.context(
        "Could not install Reflex Code. Check your connection and free disk space, then retry.",
    )?;
    ensure!(
        manifest.run == remote.manifest.run && compatible(&manifest),
        "The downloaded model is incompatible. Use --model with a compatible Reflex Code bundle."
    );
    fs::rename(staging.path(), &dir)?;
    Ok(dir)
}

pub(super) fn check_command(dir: &Path) -> String {
    let path = dir.to_string_lossy().replace('\'', r"'\''");
    format!("edgee reflex check --model '{path}'")
}
