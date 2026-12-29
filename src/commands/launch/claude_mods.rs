//! Claude Code mods bundled with the CLI.
//!
//! A mod is a Claude Code plugin whose behaviour lives in a TypeScript module
//! (`hooks/hooks.json` → `modules`) that runs inside the session. Their sources
//! live in `mods/` at the repository root and are compiled into the binary, so
//! a launch always ships the version this CLI was tested against.
//!
//! Same rule as org plugin delivery: Edgee writes into a directory it owns
//! (`~/.edgee/mods/<name>`) and points Claude Code at it with `--plugin-dir`.
//! Nothing is written into the user's own `~/.claude`.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// The first Claude Code release that loads mods.
const MIN_CLAUDE_VERSION: (u64, u64, u64) = (2, 1, 287);

struct Mod {
    name: &'static str,
    /// Paths relative to the mod's directory, and their contents.
    files: &'static [(&'static str, &'static str)],
}

/// `/edgee`: pick the model serving the session through the session
/// reroute tools of the Edgee MCP server, and a pane of the session's requests.
/// It also reports the session's name, repo, commits and pull requests, so
/// launch no longer asks the model to (see `claude::launch`).
/// Needs the Edgee MCP server and `EDGEE_SESSION_ID`.
const EDGEE_MOD: Mod = Mod {
    name: "edgee",
    files: &[
        (
            ".claude-plugin/plugin.json",
            include_str!("../../../mods/edgee/.claude-plugin/plugin.json"),
        ),
        (
            "hooks/hooks.json",
            include_str!("../../../mods/edgee/hooks/hooks.json"),
        ),
        (
            "hooks/edgee.ts",
            include_str!("../../../mods/edgee/hooks/edgee.ts"),
        ),
        (
            "hooks/session-metadata.ts",
            include_str!("../../../mods/edgee/hooks/session-metadata.ts"),
        ),
        (
            "hooks/metadata.ts",
            include_str!("../../../mods/edgee/hooks/metadata.ts"),
        ),
        (
            "types/index.d.ts",
            include_str!("../../../mods/edgee/types/index.d.ts"),
        ),
    ],
};

/// `/reflex`: Reflex picks the Claude model and effort of each turn, on this machine. Loaded by
/// `edgee reflex claude` only: it needs Reflex's daemon (`EDGEE_REFLEX_DAEMON`), not the gateway.
#[cfg(all(feature = "reflex", unix))]
const REFLEX_MOD: Mod = Mod {
    name: "reflex",
    files: &[
        (
            ".claude-plugin/plugin.json",
            include_str!("../../../mods/reflex/.claude-plugin/plugin.json"),
        ),
        (
            "hooks/hooks.json",
            include_str!("../../../mods/reflex/hooks/hooks.json"),
        ),
        (
            "hooks/reflex.ts",
            include_str!("../../../mods/reflex/hooks/reflex.ts"),
        ),
        (
            "hooks/policy.ts",
            include_str!("../../../mods/reflex/hooks/policy.ts"),
        ),
        (
            "hooks/savings.ts",
            include_str!("../../../mods/reflex/hooks/savings.ts"),
        ),
        (
            "types/index.d.ts",
            include_str!("../../../mods/reflex/types/index.d.ts"),
        ),
    ],
};

/// The tools `edgee` calls on the Edgee MCP server, pre-allowed so the
/// pane's first pick, or an annotation answer, does not stop on a permission prompt.
pub(super) const EDGEE_MOD_TOOLS: &str =
    "mcp__edgee__listSessionModels,mcp__edgee__setSessionReroute,mcp__edgee__clearSessionReroute,mcp__edgee__listSessionTurns,mcp__edgee__annotateTurn";

/// Writes the bundled mods and returns their directories for `--plugin-dir`.
///
/// Best-effort, like org plugin delivery: an opted-out user
/// (`EDGEE_MODS_DISABLED`), a Claude Code too old to load mods, or a write
/// failure yields no directory, and Claude starts without the mods.
pub(super) fn prepare(claude: &OsStr) -> Vec<PathBuf> {
    if crate::config::mods_disabled_env_override() == Some(true) {
        return Vec::new();
    }
    // An unreadable version stays silent: it is not worth a warning on every launch.
    let Some(version) = claude_version(claude) else {
        return Vec::new();
    };
    if version < MIN_CLAUDE_VERSION {
        let (major, minor, patch) = MIN_CLAUDE_VERSION;
        let (found_major, found_minor, found_patch) = version;
        eprintln!(
            "{} needs Claude Code {major}.{minor}.{patch}+ (found {found_major}.{found_minor}.{found_patch}). Run `claude update` to enable it.",
            console::style("Edgee mod not loaded:").yellow()
        );
        return Vec::new();
    }
    let Some(root) = crate::config::edgee_home().map(|home| home.join("mods")) else {
        return Vec::new();
    };
    if super::preview::enabled() {
        super::preview::note("A live launch installs the bundled Edgee mod for Claude Code.");
        return vec![root.join(EDGEE_MOD.name)];
    }
    match write_mod(&root, &EDGEE_MOD) {
        Ok(dir) => vec![dir],
        Err(e) => {
            eprintln!(
                "{} {e:#}",
                console::style("Edgee mods not loaded:").yellow()
            );
            Vec::new()
        }
    }
}

/// Writes the Reflex mod and returns its directory. Unlike [`prepare`], what stops it is an
/// error: `edgee reflex claude` is nothing without its mod.
#[cfg(all(feature = "reflex", unix))]
pub(crate) fn prepare_reflex(claude: &OsStr) -> Result<PathBuf> {
    let version = claude_version(claude).context(
        "Claude Code is not installed, or `claude --version` failed. Install it from https://code.claude.com/docs/en/quickstart",
    )?;
    if version < MIN_CLAUDE_VERSION {
        let (major, minor, patch) = MIN_CLAUDE_VERSION;
        let (found_major, found_minor, found_patch) = version;
        anyhow::bail!(
            "Reflex needs Claude Code {major}.{minor}.{patch}+ (found {found_major}.{found_minor}.{found_patch}). Run `claude update`."
        );
    }
    let root = crate::config::edgee_home()
        .context("No home directory: set HOME")?
        .join("mods");
    write_mod(&root, &REFLEX_MOD)
}

fn claude_version(claude: &OsStr) -> Option<(u64, u64, u64)> {
    std::process::Command::new(claude)
        .arg("--version")
        .output()
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| parse_version(&String::from_utf8_lossy(&out.stdout)))
}

/// `2.1.287 (Claude Code)` → `(2, 1, 287)`; a pre-release suffix is ignored.
fn parse_version(output: &str) -> Option<(u64, u64, u64)> {
    let mut parts = output.split_whitespace().next()?.split(['.', '-']);
    let mut next = || parts.next()?.parse::<u64>().ok();
    Some((next()?, next()?, next()?))
}

/// Writes `m` under `root/<name>`, touching only files whose contents changed:
/// Claude Code hot-reloads a mod when its folder changes, so rewriting
/// identical files would reload the mod in every session already running.
fn write_mod(root: &Path, m: &Mod) -> Result<PathBuf> {
    let dir = root.join(m.name);
    for (relative, contents) in m.files {
        let path = dir.join(relative);
        if std::fs::read_to_string(&path).is_ok_and(|current| current == *contents) {
            continue;
        }
        let parent = path.parent().context("mod file has no parent directory")?;
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
        // Write then rename, so a concurrent launch never reads half a file.
        let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
        std::fs::write(&tmp, contents).with_context(|| format!("writing {}", tmp.display()))?;
        std::fs::rename(&tmp, &path).with_context(|| format!("writing {}", path.display()))?;
    }
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_claude_code_versions() {
        assert_eq!(parse_version("2.1.287 (Claude Code)\n"), Some((2, 1, 287)));
        assert_eq!(parse_version("2.2.0-beta.1 (Claude Code)"), Some((2, 2, 0)));
        assert_eq!(parse_version("not a version"), None);
        assert_eq!(parse_version(""), None);
    }

    #[test]
    fn mods_need_a_recent_claude_code() {
        let supports = |out: &str| parse_version(out).is_some_and(|v| v >= MIN_CLAUDE_VERSION);
        assert!(supports("2.1.287 (Claude Code)"));
        assert!(supports("2.10.0 (Claude Code)"));
        assert!(supports("3.0.0 (Claude Code)"));
        assert!(!supports("2.1.286 (Claude Code)"));
        assert!(!supports("1.99.999 (Claude Code)"));
    }

    #[test]
    fn writes_the_mod_and_leaves_unchanged_files_alone() {
        let root = tempfile::tempdir().unwrap();
        let dir = write_mod(root.path(), &EDGEE_MOD).unwrap();
        for (relative, contents) in EDGEE_MOD.files {
            assert_eq!(&std::fs::read_to_string(dir.join(relative)).unwrap(), contents);
        }

        // A second launch must not touch the files, or running sessions would hot-reload.
        let module = dir.join("hooks/edgee.ts");
        let before = std::fs::metadata(&module).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        write_mod(root.path(), &EDGEE_MOD).unwrap();
        assert_eq!(std::fs::metadata(&module).unwrap().modified().unwrap(), before);

        // A stale file (an older CLI's mod) is replaced.
        std::fs::write(&module, "stale").unwrap();
        write_mod(root.path(), &EDGEE_MOD).unwrap();
        assert_ne!(std::fs::read_to_string(&module).unwrap(), "stale");
        assert!(!std::fs::read_dir(dir.join("hooks"))
            .unwrap()
            .any(|e| e.unwrap().file_name().to_string_lossy().contains(".tmp-")));
    }

    /// Every module `hooks.json` names, and every file those import, is bundled.
    fn assert_bundles_its_modules(m: &Mod) {
        let file = |path: &str| m.files.iter().find(|(p, _)| *p == path).map(|(_, c)| *c);
        let hooks: serde_json::Value =
            serde_json::from_str(file("hooks/hooks.json").unwrap()).unwrap();
        for module in hooks["modules"].as_array().unwrap() {
            let path = format!(
                "hooks/{}",
                module.as_str().unwrap().trim_start_matches("./")
            );
            let source = file(&path).unwrap_or_else(|| panic!("{path} is not bundled"));
            for import in source.split("from \"./").skip(1) {
                let path = format!("hooks/{}.ts", import.split('"').next().unwrap());
                assert!(file(&path).is_some(), "{path} is not bundled");
            }
        }
    }

    #[test]
    fn the_bundles_list_the_modules_hooks_json_names() {
        assert_bundles_its_modules(&EDGEE_MOD);
        #[cfg(all(feature = "reflex", unix))]
        assert_bundles_its_modules(&REFLEX_MOD);
    }
}
