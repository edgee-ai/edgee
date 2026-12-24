use anyhow::{Context, Result};
use etcetera::AppStrategy as _;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Serialize, Deserialize, Default, Clone)]
pub struct ProviderConfig {
    pub api_key: String,
    pub api_key_id: Option<String>,
    pub connection: Option<String>, // "plan" | "api"
}

const CURRENT_VERSION: u32 = 4;

/// Per-profile credentials (formerly the flat `Credentials` struct).
#[derive(Debug, Serialize, Deserialize, Default, Clone)]
pub struct Profile {
    pub user_token: Option<String>,
    pub email: Option<String>,
    pub user_id: Option<String>,
    pub org_slug: Option<String>,
    pub org_id: Option<String>,
    /// Override for EDGEE_CONSOLE_URL (e.g. http://localhost:3000)
    pub console_url: Option<String>,
    /// Override for EDGEE_CONSOLE_API_URL (e.g. http://localhost:4000)
    pub console_api_url: Option<String>,
    /// Override for EDGEE_API_URL / gateway (e.g. http://localhost:5000)
    pub gateway_url: Option<String>,
    /// Override for EDGEE_MCP_URL (e.g. http://localhost:6000)
    pub mcp_url: Option<String>,
    /// Whether to enable Edgee MCP integration (GitHub repo detection, session naming, PR tracking).
    /// When false, no MCP config or system prompt is injected into the coding assistant.
    pub enable_mcp: Option<bool>,
    /// Whether launches annotate their turns: Claude Code's Edgee mod, and for every agent a page
    /// the launch serves in the browser, ask how hard each turn was, its kind of work and the
    /// reaction to it. Off when unset; `annotate = true` turns it on, and `EDGEE_ANNOTATE`
    /// overrides it.
    pub annotate: Option<bool>,
    /// Passphrase for this profile's E2EE debug-log encryption. Overridden by
    /// `EDGEE_DEBUG_LOG_E2EE_PASSPHRASE`
    pub debug_log_e2ee_passphrase: Option<String>,
    pub claude: Option<ProviderConfig>,
    pub claude_desktop: Option<ProviderConfig>,
    pub codebuddy: Option<ProviderConfig>,
    pub codex: Option<ProviderConfig>,
    pub codex_desktop: Option<ProviderConfig>,
    pub opencode: Option<ProviderConfig>,
    pub crush: Option<ProviderConfig>,
    pub pi: Option<ProviderConfig>,
    pub deepseek: Option<ProviderConfig>,
    pub kimi: Option<ProviderConfig>,
    pub kilo: Option<ProviderConfig>,
    pub antigravity: Option<ProviderConfig>,
    pub copilot: Option<ProviderConfig>,
    pub cursor: Option<ProviderConfig>,
}

impl Profile {
    /// The provider config for a canonical provider key (`claude`,
    /// `claude_desktop`, `codebuddy`, `codex`, `codex_desktop`, `opencode`,
    /// `crush`, `pi`, `deepseek`, `kimi`, `kilo`, `antigravity`, `copilot`, `cursor`), if present.
    pub fn provider(&self, key: &str) -> Option<&ProviderConfig> {
        match key {
            "claude" => self.claude.as_ref(),
            "claude_desktop" => self.claude_desktop.as_ref(),
            "codebuddy" => self.codebuddy.as_ref(),
            "codex" => self.codex.as_ref(),
            "codex_desktop" => self.codex_desktop.as_ref(),
            "opencode" => self.opencode.as_ref(),
            "crush" => self.crush.as_ref(),
            "pi" => self.pi.as_ref(),
            "deepseek" => self.deepseek.as_ref(),
            "kimi" => self.kimi.as_ref(),
            "kilo" => self.kilo.as_ref(),
            "antigravity" => self.antigravity.as_ref(),
            "copilot" => self.copilot.as_ref(),
            "cursor" => self.cursor.as_ref(),
            _ => None,
        }
    }

    /// The non-empty API key for a provider, if configured.
    pub fn provider_api_key(&self, key: &str) -> Option<&str> {
        self.provider(key)
            .map(|p| p.api_key.as_str())
            .filter(|k| !k.is_empty())
    }

    /// Whether the provider has a non-empty API key.
    pub fn provider_configured(&self, key: &str) -> bool {
        self.provider_api_key(key).is_some()
    }

    /// Drop every provider config. Provider API keys are minted per-organization,
    /// so they must be cleared when the active org changes — otherwise the relay
    /// keeps routing on the previous org's key until it happens to hit a 404.
    pub fn clear_provider_keys(&mut self) {
        self.claude = None;
        self.claude_desktop = None;
        self.codebuddy = None;
        self.codex = None;
        self.codex_desktop = None;
        self.opencode = None;
        self.crush = None;
        self.pi = None;
        self.deepseek = None;
        self.kilo = None;
        self.antigravity = None;
        self.copilot = None;
        self.cursor = None;
    }
}

/// Type alias so existing call sites that use `Credentials` compile unchanged.
pub type Credentials = Profile;

/// Top-level structure of the credentials.toml file (v4).
#[derive(Debug, Serialize, Deserialize, Default, Clone)]
pub struct CredentialsFile {
    pub version: Option<u32>,
    pub active_profile: Option<String>,
    pub profiles: std::collections::BTreeMap<String, Profile>,
}

// ---------------------------------------------------------------------------
// Process-level active profile (set once in main(), read everywhere else).
// ---------------------------------------------------------------------------

static ACTIVE_PROFILE: std::sync::OnceLock<String> = std::sync::OnceLock::new();

pub fn set_active_profile(name: String) {
    let _ = ACTIVE_PROFILE.set(name);
}

pub fn active_profile_name() -> String {
    ACTIVE_PROFILE
        .get()
        .cloned()
        .unwrap_or_else(|| "default".to_string())
}

// ---------------------------------------------------------------------------
// File paths
// ---------------------------------------------------------------------------

/// Returns the project-local credentials path if `.edgee/credentials.toml` exists
/// in the current working directory.
pub fn local_credentials_path() -> Option<PathBuf> {
    let path = std::env::current_dir()
        .ok()?
        .join(".edgee")
        .join("credentials.toml");
    if path.is_file() {
        Some(path)
    } else {
        None
    }
}

/// Project-local Edgee config directory (`.edgee` under the cwd) when that credentials file exists.
pub fn local_config_dir() -> Option<PathBuf> {
    local_credentials_path().and_then(|p| p.parent().map(Path::to_path_buf))
}

fn app_strategy() -> impl etcetera::AppStrategy {
    etcetera::choose_app_strategy(etcetera::AppStrategyArgs {
        top_level_domain: "ai".to_string(),
        author: "edgee".to_string(),
        app_name: "edgee".to_string(),
    })
    .expect("could not determine home directory")
}

/// Global Edgee config directory (platform-appropriate via etcetera).
/// Linux/macOS: `~/.config/edgee`  |  Windows: `%APPDATA%\Roaming\edgee\edgee`
pub fn global_config_dir() -> PathBuf {
    app_strategy().config_dir()
}

/// Global Edgee data directory (platform-appropriate via etcetera).
/// Linux/macOS: `~/.local/share/edgee`  |  Windows: `%APPDATA%\Roaming\edgee\edgee`
pub fn global_data_dir() -> PathBuf {
    app_strategy().data_dir()
}

/// Directory holding the local MITM CA used by `edgee relay`.
/// Linux/macOS: `~/.local/share/edgee/ca` (contains `edgee-ca.pem` + `edgee-ca.key`).
pub fn relay_ca_dir() -> PathBuf {
    global_data_dir().join("ca")
}

/// Global credentials file path (`~/.config/edgee/credentials.toml`, etc.).
pub fn global_credentials_path() -> PathBuf {
    global_config_dir().join("credentials.toml")
}

/// Effective credentials file: project-local if present, otherwise global.
pub fn credentials_path() -> PathBuf {
    local_credentials_path().unwrap_or_else(global_credentials_path)
}

/// Effective Edgee config directory (same scope as [`credentials_path`]).
pub fn config_dir() -> PathBuf {
    local_config_dir().unwrap_or_else(global_config_dir)
}

// ---------------------------------------------------------------------------
// Legacy v1 struct (for migration only)
// ---------------------------------------------------------------------------
#[derive(Debug, Deserialize, Default)]
struct CredentialsV1 {
    pub api_key: Option<String>,
    pub claude_connection: Option<String>,
    pub org_slug: Option<String>,
}

// ---------------------------------------------------------------------------
// Migration
// ---------------------------------------------------------------------------

fn migrate(content: &str) -> Result<(CredentialsFile, bool)> {
    #[derive(Deserialize, Default)]
    struct VersionProbe {
        version: Option<u32>,
    }
    let probe: VersionProbe = toml::from_str(content).unwrap_or_default();

    match probe.version {
        None | Some(1) => {
            // v1: flat file with api_key / claude_connection / org_slug
            let v1: CredentialsV1 = toml::from_str(content).unwrap_or_default();
            let profile = Profile {
                org_slug: v1.org_slug,
                claude: v1
                    .api_key
                    .filter(|k| !k.is_empty())
                    .map(|key| ProviderConfig {
                        api_key: key,
                        connection: v1.claude_connection,
                        ..Default::default()
                    }),
                ..Default::default()
            };
            Ok((wrap_profile(profile), true))
        }
        Some(2) => {
            // v2: Credentials-shaped struct (provider blocks with email/user_id inside)
            let creds: Profile = toml::from_str(content)?;
            Ok((wrap_profile(creds), true))
        }
        Some(3) => {
            // v3: flat Credentials struct with top-level user_token, email, etc.
            let creds: Profile = toml::from_str(content)?;
            Ok((wrap_profile(creds), true))
        }
        Some(v) if v == CURRENT_VERSION => {
            let file: CredentialsFile = toml::from_str(content)?;
            Ok((file, false))
        }
        Some(v) => anyhow::bail!("Unsupported credentials version {v}; please upgrade the CLI"),
    }
}

/// Wrap a single `Profile` into a `CredentialsFile` under the "default" slot.
fn wrap_profile(profile: Profile) -> CredentialsFile {
    let mut profiles = std::collections::BTreeMap::new();
    profiles.insert("default".to_string(), profile);
    CredentialsFile {
        version: Some(CURRENT_VERSION),
        active_profile: Some("default".to_string()),
        profiles,
    }
}

// ---------------------------------------------------------------------------
// Public I/O API
// ---------------------------------------------------------------------------

/// Read the full credentials file.
pub fn read_file() -> Result<CredentialsFile> {
    let path = credentials_path();
    if !path.exists() {
        return Ok(CredentialsFile::default());
    }
    let content = fs::read_to_string(&path)?;
    let (file, migrated) = migrate(&content)?;
    if migrated {
        write_file(&file)?;
    }
    Ok(file)
}

/// Write the full credentials file atomically.
///
/// A no-op under `edgee print-config`, which must leave no trace.
pub fn write_file(file: &CredentialsFile) -> Result<()> {
    if crate::commands::launch::preview::enabled() {
        return Ok(());
    }
    let mut file = file.clone();
    file.version = Some(CURRENT_VERSION);
    let path = credentials_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("could not create {}", parent.display()))?;
    }
    let content = toml::to_string_pretty(&file)?;
    let tmp_path = path.with_extension("tmp");
    fs::write(&tmp_path, &content)
        .with_context(|| format!("could not write {}", tmp_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))
            .with_context(|| format!("could not set permissions on {}", tmp_path.display()))?;
    }
    fs::rename(&tmp_path, &path).with_context(|| format!("could not write {}", path.display()))?;
    Ok(())
}

/// Read credentials for the active profile.
pub fn read() -> Result<Credentials> {
    let file = read_file()?;
    Ok(file
        .profiles
        .get(&active_profile_name())
        .cloned()
        .unwrap_or_default())
}

/// Write credentials into the active profile slot.
pub fn write(creds: &Credentials) -> Result<()> {
    let mut file = read_file().unwrap_or_default();
    file.profiles.insert(active_profile_name(), creds.clone());
    write_file(&file)
}

// ---------------------------------------------------------------------------
// URL helpers — precedence: env var > active profile > hardcoded default
// ---------------------------------------------------------------------------
/// Append opaque path segments without interpreting slashes or URL delimiters.
pub fn url_with_path(base: &str, segments: &[&str]) -> Result<reqwest::Url> {
    let mut url = reqwest::Url::parse(base)?;
    url.path_segments_mut()
        .map_err(|_| anyhow::anyhow!("Invalid URL base"))?
        .pop_if_empty()
        .extend(segments.iter().copied());
    Ok(url)
}

pub fn console_base_url() -> String {
    if let Ok(v) = std::env::var("EDGEE_CONSOLE_URL") {
        return v;
    }
    read()
        .ok()
        .and_then(|p| p.console_url)
        .unwrap_or_else(|| "https://www.edgee.ai".to_string())
}

/// Agent-facing native session page.
pub fn console_session_url(org_slug: Option<&str>, session_id: &str) -> Result<String> {
    let slug = org_slug.filter(|slug| !slug.is_empty()).unwrap_or("me");
    Ok(url_with_path(&console_base_url(), &["~", slug, "sessions", session_id])?.into())
}

/// Unambiguous launch alias used before a native session identity is available.
pub fn console_launch_session_url(org_slug: Option<&str>, launch_id: &str) -> Result<String> {
    let slug = org_slug.filter(|slug| !slug.is_empty()).unwrap_or("me");
    Ok(url_with_path(
        &console_base_url(),
        &["~", slug, "launch-sessions", launch_id],
    )?
    .into())
}

pub fn console_api_base_url() -> String {
    if let Ok(v) = std::env::var("EDGEE_CONSOLE_API_URL") {
        return v;
    }
    read()
        .ok()
        .and_then(|p| p.console_api_url)
        .unwrap_or_else(|| "https://api.edgee.app".to_string())
}

/// Built-in fallback gateway used when neither a local override nor an
/// org-configured gateway URL is available.
pub const DEFAULT_GATEWAY_URL: &str = "https://api.edgee.ai";

/// The `EDGEE_API_URL` env-var gateway override, if set and non-empty. This is
/// the explicit escape hatch (e.g. pointing at `http://localhost:5000` for local
/// debugging) and outranks everything, including the org's console-configured
/// gateway; see `commands::launch::resolve_gateway_base_url`.
pub fn gateway_url_env_override() -> Option<String> {
    std::env::var("EDGEE_API_URL")
        .ok()
        .filter(|s| !s.is_empty())
}

/// The active profile's persisted `gateway_url`, if set and non-empty. A local
/// user preference: the launch path layers it above the org's console-configured
/// gateway and below the `EDGEE_API_URL` env override; see
/// `commands::launch::resolve_gateway_base_url`.
pub fn gateway_url_profile_override() -> Option<String> {
    read()
        .ok()
        .and_then(|p| p.gateway_url)
        .filter(|s| !s.is_empty())
}

/// Parses a boolean flag from an env-var value. Returns `None` for anything
/// unrecognized (including an empty value) so a stray or malformed export is
/// ignored rather than silently read as one of the two states.
pub(crate) fn parse_bool_flag(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// The `EDGEE_MCP_INJECTION_DISABLED` env-var override, if set and parseable.
///
/// The explicit escape hatch for Edgee MCP injection, outranking the org's
/// console-configured `mcp_injection_disabled`: `1`/`true`/`yes`/`on` forces
/// injection off, `0`/`false`/`no`/`off` forces it back on even when the org
/// turned it off. See `commands::launch::mcp_injection_disabled_with_org`.
pub fn mcp_injection_disabled_env_override() -> Option<bool> {
    parse_bool_flag(&std::env::var("EDGEE_MCP_INJECTION_DISABLED").ok()?)
}

/// Local kill switch for org plugin delivery (`EDGEE_PLUGINS_DISABLED=1`).
///
/// There is deliberately no profile-level equivalent: an `enforced` plugin is
/// org policy, and a member opting out locally would defeat it. This exists for
/// debugging and for CI, where materializing org config is just noise.
pub fn plugins_disabled_env_override() -> Option<bool> {
    parse_bool_flag(&std::env::var("EDGEE_PLUGINS_DISABLED").ok()?)
}

/// The `EDGEE_MCP_TOOLS_DISABLED` env-var override, if set and parseable.
///
/// Local kill switch for the gateway's `edgee-mcp-gateway` MCP server: `1`/`true`/
/// `yes`/`on` keeps it out of the launch even when the org has tools
/// available. See `commands::launch::edgee_mcp_gateway_enabled_with_org`.
pub fn mcp_tools_disabled_env_override() -> Option<bool> {
    parse_bool_flag(&std::env::var("EDGEE_MCP_TOOLS_DISABLED").ok()?)
}

/// Local kill switch for the Claude Code mods the CLI bundles
/// (`EDGEE_MODS_DISABLED=1`). See `commands::launch::claude_mods`.
pub fn mods_disabled_env_override() -> Option<bool> {
    parse_bool_flag(&std::env::var("EDGEE_MODS_DISABLED").ok()?)
}

/// The `EDGEE_ANNOTATE` env-var override of the profile's `annotate`, if set and parseable.
/// See `commands::launch::claude`.
pub fn annotate_env_override() -> Option<bool> {
    parse_bool_flag(&std::env::var("EDGEE_ANNOTATE").ok()?)
}

/// The `EDGEE_SKIP_AGENT_LOGIN` env-var override, if set and parseable.
///
/// `1`/`true`/`yes`/`on` runs Claude Code and Codex on the Edgee key alone: they
/// never ask for their own login, and the user's own subscription is not used.
/// `0`/`false`/`no`/`off` forces the normal login flow even when an org admin
/// marked the member "Edgee only" for that agent in the console. See
/// `commands::launch::skip_agent_login_with_org`.
pub fn skip_agent_login_env_override() -> Option<bool> {
    parse_bool_flag(&std::env::var("EDGEE_SKIP_AGENT_LOGIN").ok()?)
}

/// Edgee's home-anchored directory (`~/.edgee`), already the home of the
/// `edgee launch` PATH shims.
///
/// Deliberately **not** [`config_dir`]: that prefers a project-local `./.edgee/`
/// when one exists, which would put materialized plugin files inside the user's
/// git working tree. Plugin delivery must never write into a repo.
pub fn edgee_home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|h| !h.is_empty())
        .map(|h| PathBuf::from(h).join(".edgee"))
}

/// Root of the materialized plugin tree for the active profile
/// (`~/.edgee/plugins/<profile>`).
///
/// Profile-scoped because two profiles mean two orgs, and one org's plugins must
/// never be served to another.
pub fn plugins_dir() -> Option<PathBuf> {
    Some(edgee_home()?.join("plugins").join(active_profile_name()))
}

pub fn mcp_base_url() -> String {
    if let Ok(v) = std::env::var("EDGEE_MCP_URL") {
        return v;
    }
    read()
        .ok()
        .and_then(|p| p.mcp_url)
        .unwrap_or_else(|| "https://api.edgee.app/mcp".to_string())
}

/// The active profile's persisted `debug_log_e2ee_passphrase`, if set and
/// non-empty. Precedence for the E2EE debug-log passphrase (highest first):
/// `EDGEE_DEBUG_LOG_E2EE_PASSPHRASE` env var > this profile setting; see
/// `commands::launch::util::resolve_debug_log_keypair`.
pub fn debug_log_e2ee_passphrase_profile_override() -> Option<String> {
    read()
        .ok()
        .and_then(|p| p.debug_log_e2ee_passphrase)
        .filter(|s| !s.is_empty())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    #[test]
    fn url_path_preserves_opaque_session_segments_and_base_prefix() {
        let url = url_with_path(
            "https://console.example/prefix/",
            &["~", "org/team", "sessions", "agent:run/会話?q#fragment%"],
        )
        .unwrap();
        assert_eq!(
            url.as_str(),
            "https://console.example/prefix/~/org%2Fteam/sessions/agent:run%2F%E4%BC%9A%E8%A9%B1%3Fq%23fragment%25"
        );
        assert_eq!(url.query(), None);
        assert_eq!(url.fragment(), None);
    }

    #[test]
    fn launch_aliases_have_distinct_encoded_paths() {
        let url = url_with_path(
            "https://console.example/",
            &["~", "me", "launch-sessions", "launch/run?x#y"],
        )
        .unwrap();
        assert_eq!(
            url.as_str(),
            "https://console.example/~/me/launch-sessions/launch%2Frun%3Fx%23y"
        );
        assert_eq!(url.query(), None);
        assert_eq!(url.fragment(), None);
    }

    use super::*;

    #[test]
    fn deepseek_credentials_round_trip_and_clear() {
        let mut profile = Profile {
            deepseek: Some(ProviderConfig {
                api_key: "test-key".to_string(),
                api_key_id: Some("test-id".to_string()),
                connection: Some("api".to_string()),
            }),
            ..Default::default()
        };
        let encoded = toml::to_string(&profile).unwrap();
        let decoded: Profile = toml::from_str(&encoded).unwrap();
        assert_eq!(decoded.provider_api_key("deepseek"), Some("test-key"));
        assert_eq!(
            decoded.provider("deepseek").unwrap().connection.as_deref(),
            Some("api")
        );
        profile.clear_provider_keys();
        assert!(!profile.provider_configured("deepseek"));
    }

    // Helper: migrate and unwrap, for concise test assertions.
    fn do_migrate(content: &str) -> (CredentialsFile, bool) {
        migrate(content).expect("migration should succeed")
    }

    #[test]
    fn parse_bool_flag_accepts_both_spellings() {
        for truthy in ["1", "true", "TRUE", "Yes", "on", "  true  "] {
            assert_eq!(
                parse_bool_flag(truthy),
                Some(true),
                "{truthy:?} should be true"
            );
        }
        for falsy in ["0", "false", "FALSE", "No", "off", "  false  "] {
            assert_eq!(
                parse_bool_flag(falsy),
                Some(false),
                "{falsy:?} should be false"
            );
        }
    }

    #[test]
    fn parse_bool_flag_ignores_unrecognized_values() {
        // Anything we can't read confidently must fall through to the next
        // source rather than being guessed at — an empty or typo'd export
        // should not silently force MCP injection on or off.
        for unknown in ["", "  ", "maybe", "2", "disabled", "null"] {
            assert_eq!(
                parse_bool_flag(unknown),
                None,
                "{unknown:?} should be ignored"
            );
        }
    }

    #[test]
    fn migrate_v2_to_v4() {
        let v2_config = r#"
version = 2

[claude]
api_key = "sk-edgee-obfuscated-claude-key-xxxxx"
email = "user@example.com"
user_id = "1b1d05f7-0000-0000-0000-000000000000"
connection = "plan"
org_slug = "my-org"

[codex]
api_key = "sk-edgee-obfuscated-codex-key-xxxxx"
email = "user@example.com"
user_id = "1b1d05f7-0000-0000-0000-000000000000"
connection = "plan"
org_slug = "my-org"
"#;

        let (file, migrated) = do_migrate(v2_config);

        assert!(migrated, "v2 config should be marked as migrated");
        assert_eq!(file.version, Some(CURRENT_VERSION));
        assert_eq!(file.active_profile.as_deref(), Some("default"));

        let creds = &file.profiles["default"];

        // v2 has no top-level user_token — it should be None after migration
        assert!(creds.user_token.is_none());

        // Claude provider should be preserved
        let claude = creds.claude.as_ref().expect("claude config should exist");
        assert_eq!(claude.api_key, "sk-edgee-obfuscated-claude-key-xxxxx");
        assert_eq!(claude.connection.as_deref(), Some("plan"));

        // Codex provider should be preserved
        let codex = creds.codex.as_ref().expect("codex config should exist");
        assert_eq!(codex.api_key, "sk-edgee-obfuscated-codex-key-xxxxx");
        assert_eq!(codex.connection.as_deref(), Some("plan"));
    }

    #[test]
    fn migrate_v1_to_v4() {
        let v1_config = r#"
api_key = "sk-edgee-obfuscated-v1-key-xxxxx"
claude_connection = "plan"
org_slug = "my-org"
"#;

        let (file, migrated) = do_migrate(v1_config);

        assert!(migrated, "v1 config should be marked as migrated");
        assert_eq!(file.version, Some(CURRENT_VERSION));

        let creds = &file.profiles["default"];
        assert_eq!(creds.org_slug.as_deref(), Some("my-org"));

        let claude = creds
            .claude
            .as_ref()
            .expect("claude config should exist from v1 api_key");
        assert_eq!(claude.api_key, "sk-edgee-obfuscated-v1-key-xxxxx");
        assert_eq!(claude.connection.as_deref(), Some("plan"));

        assert!(creds.codex.is_none(), "v1 has no codex config");
    }

    #[test]
    fn migrate_v3_to_v4() {
        let v3_config = r#"
version = 3
user_token = "obfuscated-user-token-xxxxx"
email = "user@example.com"
user_id = "1b1d05f7-0000-0000-0000-000000000000"
org_slug = "my-org"
org_id = "9ef51cca-0000-0000-0000-000000000000"

[claude]
api_key = "sk-edgee-obfuscated-claude-key-xxxxx"
api_key_id = "d65711ee-0000-0000-0000-000000000000"
connection = "plan"
"#;

        let (file, migrated) = do_migrate(v3_config);

        assert!(migrated, "v3 config should be marked as migrated");
        assert_eq!(file.version, Some(CURRENT_VERSION));
        assert_eq!(file.active_profile.as_deref(), Some("default"));

        let creds = &file.profiles["default"];
        assert_eq!(
            creds.user_token.as_deref(),
            Some("obfuscated-user-token-xxxxx")
        );
        assert_eq!(creds.email.as_deref(), Some("user@example.com"));
        assert_eq!(creds.org_slug.as_deref(), Some("my-org"));

        let claude = creds.claude.as_ref().expect("claude should exist");
        assert_eq!(claude.api_key, "sk-edgee-obfuscated-claude-key-xxxxx");
    }

    #[test]
    fn parse_v4_current() {
        let v4_config = r#"
version = 4
active_profile = "default"

[profiles.default]
user_token = "obfuscated-user-token-xxxxx"
email = "user@example.com"
user_id = "1b1d05f7-0000-0000-0000-000000000000"
org_slug = "my-org"
org_id = "9ef51cca-0000-0000-0000-000000000000"

[profiles.default.claude]
api_key = "sk-edgee-obfuscated-claude-key-xxxxx"
api_key_id = "d65711ee-0000-0000-0000-000000000000"
connection = "plan"

[profiles.default.codex]
api_key = "sk-edgee-obfuscated-codex-key-xxxxx"
api_key_id = "a1b2c3d4-0000-0000-0000-000000000000"
connection = "plan"

[profiles.work]
user_token = "work-token-xxxxx"
email = "user@work.com"
org_slug = "work-org"
org_id = "aaaabbbb-0000-0000-0000-000000000000"
"#;

        let (file, migrated) = do_migrate(v4_config);

        assert!(!migrated, "v4 config should not need migration");
        assert_eq!(file.version, Some(4));
        assert_eq!(file.active_profile.as_deref(), Some("default"));
        assert_eq!(file.profiles.len(), 2);

        let default = &file.profiles["default"];
        assert_eq!(
            default.user_token.as_deref(),
            Some("obfuscated-user-token-xxxxx")
        );
        assert_eq!(default.org_slug.as_deref(), Some("my-org"));

        let claude = default.claude.as_ref().expect("claude should exist");
        assert_eq!(claude.api_key, "sk-edgee-obfuscated-claude-key-xxxxx");

        let codex = default.codex.as_ref().expect("codex should exist");
        assert_eq!(codex.api_key, "sk-edgee-obfuscated-codex-key-xxxxx");

        let work = &file.profiles["work"];
        assert_eq!(work.email.as_deref(), Some("user@work.com"));
        assert_eq!(work.org_slug.as_deref(), Some("work-org"));
    }

    #[test]
    fn migrate_v2_ignores_unknown_provider_fields() {
        let v2_config = r#"
version = 2

[claude]
api_key = "sk-edgee-obfuscated-key-xxxxx"
email = "user@example.com"
user_id = "1b1d05f7-0000-0000-0000-000000000000"
connection = "plan"
org_slug = "my-org"
"#;

        let (file, migrated) = do_migrate(v2_config);

        assert!(migrated);
        let creds = &file.profiles["default"];
        let claude = creds.claude.as_ref().expect("claude should exist");
        assert_eq!(claude.api_key, "sk-edgee-obfuscated-key-xxxxx");
        assert_eq!(claude.connection.as_deref(), Some("plan"));
        // api_key_id didn't exist in v2, should be None
        assert!(claude.api_key_id.is_none());
    }

    #[test]
    fn migrate_unsupported_version_errors() {
        let future_config = "version = 99\n";
        let result = migrate(future_config);
        assert!(result.is_err());
    }

    #[test]
    fn migrate_empty_config() {
        let (file, migrated) = do_migrate("");
        assert!(migrated);
        let creds = &file.profiles["default"];
        assert!(creds.claude.is_none());
        assert!(creds.codex.is_none());
    }
}
