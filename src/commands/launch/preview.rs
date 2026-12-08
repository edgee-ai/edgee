//! `edgee launch --print-config <target>`: print the config a launch would inject
//! into the agent (program, args, env, generated files, relay wiring), then exit
//! without starting it.
//!
//! The preview runs each target's normal setup so the output matches a real
//! launch, with every side effect outside this process switched off:
//!
//! - no login, org pick, key creation or onboarding prompt: a missing
//!   prerequisite is an error that says which launch to run first;
//! - no write to the credentials file ([`crate::config::write_file`]);
//! - no launch session registered: [`SESSION_ID`] stands in for it;
//! - files the launch would write go through [`write_file`], which records them
//!   for the printout instead;
//! - relay targets bind no port, start no proxy and trust no CA.
//!
//! Secrets known to the active profile (user token, agent keys) are masked in
//! everything printed unless `--show-secrets` is given.

use std::ffi::OsStr;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use console::style;

/// Stand-in for the launch session id. A nil UUID, so code that parses or
/// embeds a session id keeps working; printed as `<session-id>`.
pub const SESSION_ID: &str = "00000000-0000-0000-0000-000000000000";

/// Stand-in for the relay proxy port, printed as `<port>`.
pub const RELAY_PORT: u16 = 65535;

static ENABLED: AtomicBool = AtomicBool::new(false);
static SHOW_SECRETS: AtomicBool = AtomicBool::new(false);
static COPY: AtomicBool = AtomicBool::new(false);
static STATE: Mutex<State> = Mutex::new(State {
    target: String::new(),
    files: Vec::new(),
    notes: Vec::new(),
});

struct State {
    target: String,
    files: Vec<(PathBuf, String)>,
    notes: Vec<String>,
}

fn state() -> std::sync::MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Turns preview mode on for the rest of the process.
pub fn enable(target: &str, show_secrets: bool, copy: bool) {
    state().target = target.to_string();
    SHOW_SECRETS.store(show_secrets, Ordering::Relaxed);
    COPY.store(copy, Ordering::Relaxed);
    ENABLED.store(true, Ordering::Relaxed);
}

/// Whether this process is previewing a launch instead of running it.
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Records a line for the printout's "Notes" section: something the launch
/// would do that is not visible in the command itself.
pub fn note(message: impl Into<String>) {
    if enabled() {
        state().notes.push(message.into());
    }
}

/// `std::fs::write`, except in preview mode, where the file is recorded for the
/// printout and nothing touches the disk.
pub fn write_file(path: impl AsRef<Path>, contents: impl AsRef<[u8]>) -> std::io::Result<()> {
    let path = path.as_ref();
    if !enabled() {
        return std::fs::write(path, contents);
    }
    let text = String::from_utf8_lossy(contents.as_ref()).into_owned();
    let mut state = state();
    match state.files.iter_mut().find(|(p, _)| p == path) {
        Some(slot) => slot.1 = text,
        None => state.files.push((path.to_path_buf(), text)),
    }
    Ok(())
}

/// Prints the command a tokio launch would spawn, then exits.
pub fn emit_tokio(cmd: &tokio::process::Command) -> ! {
    emit(cmd.as_std())
}

/// Prints the command a launch would spawn, with its env and recorded files and
/// notes, then exits with status 0.
pub fn emit(cmd: &std::process::Command) -> ! {
    let scrub = Scrubber::new(SHOW_SECRETS.load(Ordering::Relaxed));
    let state = state();
    let mut out = String::new();
    render(&mut out, &state, cmd, &scrub);
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(out.as_bytes());
    let _ = stdout.flush();
    drop(stdout);
    if COPY.load(Ordering::Relaxed) {
        match copy_to_clipboard(&console::strip_ansi_codes(&out)) {
            Ok(tool) => eprintln!("{}", style(format!("Copied to the clipboard ({tool}).")).dim()),
            Err(error) => {
                eprintln!("{} {error:#}", style("error:").red().bold());
                std::process::exit(1)
            }
        }
    }
    std::process::exit(0)
}

/// Clipboard commands to try, in order, for this platform.
fn clipboard_tools() -> &'static [(&'static str, &'static [&'static str])] {
    if cfg!(target_os = "macos") {
        &[("pbcopy", &[])]
    } else if cfg!(windows) {
        &[("clip", &[])]
    } else {
        &[
            ("wl-copy", &[]),
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
        ]
    }
}

/// Pipes `text` into the first clipboard tool that runs. Returns its name.
fn copy_to_clipboard(text: &str) -> anyhow::Result<&'static str> {
    use std::process::{Command, Stdio};

    for (tool, args) in clipboard_tools() {
        let Ok(mut child) = Command::new(tool)
            .args(*args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            continue;
        };
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(text.as_bytes())?;
        }
        if child.wait()?.success() {
            return Ok(tool);
        }
    }
    let names: Vec<&str> = clipboard_tools().iter().map(|(tool, _)| *tool).collect();
    anyhow::bail!(
        "Could not copy to the clipboard: none of {} worked. Install one, or pipe the output instead.",
        names.join(", ")
    )
}

fn render(out: &mut String, state: &State, cmd: &std::process::Command, scrub: &Scrubber) {
    use std::fmt::Write as _;

    let heading = |out: &mut String, title: &str| {
        let _ = writeln!(out, "\n{}", style(title).bold());
    };

    let _ = writeln!(
        out,
        "{}",
        style(format!("Edgee launch config for {}", state.target)).bold()
    );
    let _ = writeln!(
        out,
        "{}",
        style("Preview only: nothing was started or written.").dim()
    );

    heading(out, "Command");
    let mut line = quote(&scrub.os(cmd.get_program()));
    for arg in cmd.get_args() {
        line.push(' ');
        line.push_str(&quote(&scrub.os(arg)));
    }
    let _ = writeln!(out, "  {line}");

    let mut set = Vec::new();
    let mut unset = Vec::new();
    for (key, value) in cmd.get_envs() {
        let key = key.to_string_lossy().into_owned();
        match value {
            Some(value) => set.push((key, scrub.os(value))),
            None => unset.push(key),
        }
    }
    if !set.is_empty() {
        heading(out, "Environment");
        for (key, value) in &set {
            let mut lines = value.lines();
            let _ = writeln!(out, "  {key}={}", lines.next().unwrap_or_default());
            for rest in lines {
                let _ = writeln!(out, "    {rest}");
            }
        }
    }
    if !unset.is_empty() {
        heading(out, "Removed from the environment");
        for key in &unset {
            let _ = writeln!(out, "  {key}");
        }
    }

    for (path, contents) in &state.files {
        heading(out, &format!("File {}", scrub.text(&path.to_string_lossy())));
        for line in scrub.text(contents).lines() {
            let _ = writeln!(out, "  {line}");
        }
    }

    if !state.notes.is_empty() {
        heading(out, "Notes");
        for note in &state.notes {
            let _ = writeln!(out, "  - {}", scrub.text(note));
        }
    }
}

/// Quotes an argument for display when the shell would split or expand it.
fn quote(arg: &str) -> String {
    let plain = !arg.is_empty()
        && arg.chars().all(|c| {
            c.is_ascii_alphanumeric() || "-_=./,:@+%<>".contains(c)
        });
    if plain {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', r"'\''"))
    }
}

/// Replaces secrets and preview stand-ins in printed text.
struct Scrubber {
    replacements: Vec<(String, String)>,
}

impl Scrubber {
    fn new(show_secrets: bool) -> Self {
        let mut replacements = vec![
            (SESSION_ID.to_string(), "<session-id>".to_string()),
            (
                format!("127.0.0.1:{RELAY_PORT}"),
                "127.0.0.1:<port>".to_string(),
            ),
        ];
        if !show_secrets {
            if let Ok(creds) = crate::config::read() {
                let keys = crate::commands::settings::PROVIDERS
                    .iter()
                    .filter_map(|p| creds.provider_api_key(p));
                for secret in creds.user_token.as_deref().into_iter().chain(keys) {
                    if !secret.is_empty() {
                        replacements.push((secret.to_string(), mask(secret)));
                    }
                }
            }
        }
        // Longest first, so a secret containing another is masked whole.
        replacements.sort_by_key(|(from, _)| std::cmp::Reverse(from.len()));
        replacements.dedup_by(|a, b| a.0 == b.0);
        Self { replacements }
    }

    fn text(&self, text: &str) -> String {
        self.replacements
            .iter()
            .fold(text.to_string(), |acc, (from, to)| acc.replace(from, to))
    }

    fn os(&self, value: &OsStr) -> String {
        self.text(&value.to_string_lossy())
    }
}

/// Keeps enough of a secret to tell keys apart: `sk-edgee…wxyz`.
fn mask(secret: &str) -> String {
    let chars: Vec<char> = secret.chars().collect();
    if chars.len() <= 16 {
        return "<redacted>".to_string();
    }
    let head: String = chars[..8].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}…{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mask_keeps_head_and_tail_of_long_secrets_only() {
        assert_eq!(mask("fake-key-0123456789abcdef"), "fake-key…cdef");
        assert_eq!(mask("short"), "<redacted>");
    }

    #[test]
    fn quote_leaves_plain_args_and_wraps_the_rest() {
        assert_eq!(quote("--proxy-server=http://127.0.0.1:<port>"), "--proxy-server=http://127.0.0.1:<port>");
        assert_eq!(quote("two words"), "'two words'");
        assert_eq!(quote("it's"), r"'it'\''s'");
        assert_eq!(quote(""), "''");
    }

    #[test]
    fn scrubber_replaces_stand_ins_and_longest_secret_first() {
        let scrub = Scrubber {
            replacements: vec![
                ("fake-key-000000000000aaaa".into(), "fake-key…aaaa".into()),
                (SESSION_ID.into(), "<session-id>".into()),
            ],
        };
        assert_eq!(
            scrub.text(&format!("x-edgee-api-key: fake-key-000000000000aaaa\nx-edgee-session-id: {SESSION_ID}")),
            "x-edgee-api-key: fake-key…aaaa\nx-edgee-session-id: <session-id>"
        );
    }

    #[test]
    fn render_lists_command_env_files_and_notes() {
        let mut cmd = std::process::Command::new("claude");
        cmd.arg("--settings=/tmp/x.json")
            .env("ANTHROPIC_BASE_URL", "https://api.edgee.ai")
            .env("ANTHROPIC_CUSTOM_HEADERS", "a: 1\nb: 2")
            .env_remove("ANTHROPIC_API_KEY");
        let state = State {
            target: "claude".into(),
            files: vec![("/tmp/x.json".into(), "{\n  \"model\": \"m\"\n}".into())],
            notes: vec!["a note".into()],
        };
        let mut out = String::new();
        render(&mut out, &state, &cmd, &Scrubber { replacements: Vec::new() });
        let out = console::strip_ansi_codes(&out);
        for expected in [
            "Edgee launch config for claude",
            "  claude --settings=/tmp/x.json",
            "  ANTHROPIC_BASE_URL=https://api.edgee.ai",
            "  ANTHROPIC_CUSTOM_HEADERS=a: 1\n    b: 2",
            "Removed from the environment\n  ANTHROPIC_API_KEY",
            "File /tmp/x.json\n  {\n    \"model\": \"m\"\n  }",
            "Notes\n  - a note",
        ] {
            assert!(out.contains(expected), "missing {expected:?} in:\n{out}");
        }
    }
}
