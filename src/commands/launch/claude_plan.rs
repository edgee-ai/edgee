//! The Claude subscription behind a member's Claude Code login, for the console's
//! plan-usage page.
//!
//! At `edgee launch claude` on a plan connection, this reads the access token Claude Code
//! stored, asks Anthropic's OAuth profile endpoint which plan the login is on, and reports
//! only the plan fields to Edgee: no token, no name, no email. Anthropic does not document
//! the endpoint (Claude Code's own `/status` reads it), so everything here is best-effort and
//! silent: any failure means no report this launch, never a delay or a message. Opt out with
//! `EDGEE_NO_CLAUDE_PLAN=1`.
//!
//! The token is only ever read. Refreshing it would rotate the refresh token Claude Code
//! holds and could sign the user out, so an expired token is skipped and the next launch,
//! after Claude Code refreshed it, tries again.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

const PROFILE_URL: &str = "https://api.anthropic.com/api/oauth/profile";
const OAUTH_BETA: &str = "oauth-2025-04-20";
const KEYCHAIN_SERVICE: &str = "Claude Code-credentials";
/// A token this close to expiry may lapse in flight: treat it as expired.
const EXPIRY_MARGIN_MS: u64 = 60_000;
const PROFILE_TIMEOUT: Duration = Duration::from_secs(5);
/// Fields longer than this are not Anthropic identifiers; the API refuses them too.
const MAX_FIELD_LEN: usize = 128;

/// What Edgee stores per member. Anthropic's own strings, verbatim.
#[derive(Debug, Default, Clone, PartialEq, Serialize)]
pub struct ClaudePlan {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anthropic_organization_id: Option<String>,
    pub organization_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_limit_tier: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seat_tier: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub billing_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subscription_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub has_extra_usage_enabled: Option<bool>,
}

/// Starts the report in the background. The launch never waits on it: the task runs on
/// another runtime worker while Claude Code holds the terminal.
pub fn spawn_report(user_token: String, org_id: String) {
    if std::env::var_os("EDGEE_NO_CLAUDE_PLAN").is_some_and(|v| !v.is_empty() && v != "0") {
        return;
    }
    tokio::spawn(async move {
        let _ = report(&user_token, &org_id).await;
    });
}

async fn report(user_token: &str, org_id: &str) -> Option<()> {
    let token = read_access_token().await?;
    let plan = fetch_plan(&token).await?;
    crate::api::ApiClient::new(user_token)
        .ok()?
        .report_claude_plan(org_id, &plan)
        .await
        .ok()
}

async fn fetch_plan(access_token: &str) -> Option<ClaudePlan> {
    let response = reqwest::Client::builder()
        .timeout(PROFILE_TIMEOUT)
        .build()
        .ok()?
        .get(PROFILE_URL)
        .bearer_auth(access_token)
        .header("anthropic-beta", OAUTH_BETA)
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    plan_from_profile(&response.json().await.ok()?)
}

/// Picks the plan fields out of the profile response. Only `organization_type` is required:
/// the response carries many experimental fields, and their absence must not drop the rest.
pub(crate) fn plan_from_profile(profile: &serde_json::Value) -> Option<ClaudePlan> {
    let organization = profile.get("organization")?;
    let text = |key: &str| {
        organization
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| valid_field(value))
            .map(str::to_owned)
    };
    Some(ClaudePlan {
        anthropic_organization_id: text("uuid"),
        organization_type: text("organization_type")?,
        rate_limit_tier: text("rate_limit_tier"),
        seat_tier: text("seat_tier"),
        billing_type: text("billing_type"),
        subscription_status: text("subscription_status"),
        has_extra_usage_enabled: organization
            .get("has_extra_usage_enabled")
            .and_then(serde_json::Value::as_bool),
    })
}

/// Mirrors the API's check, so a value it would refuse is dropped here instead of failing
/// the whole report.
fn valid_field(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_FIELD_LEN
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-.:".contains(c))
}

#[derive(Deserialize)]
struct StoredCredentials {
    #[serde(rename = "claudeAiOauth")]
    oauth: Option<StoredOAuth>,
}

#[derive(Deserialize)]
struct StoredOAuth {
    #[serde(rename = "accessToken")]
    access_token: Option<String>,
    /// Unix milliseconds.
    #[serde(rename = "expiresAt")]
    expires_at: Option<u64>,
}

/// Claude Code keeps its login in `<config dir>/.credentials.json` on Linux and Windows, and
/// in the login Keychain on macOS.
async fn read_access_token() -> Option<String> {
    if let Some(path) = credentials_path() {
        if let Ok(raw) = tokio::fs::read_to_string(&path).await {
            return usable_token(&raw, now_ms());
        }
    }
    if cfg!(target_os = "macos") {
        return usable_token(&read_keychain().await?, now_ms());
    }
    None
}

fn credentials_path() -> Option<PathBuf> {
    let dir = match std::env::var_os("CLAUDE_CONFIG_DIR").filter(|v| !v.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => home_dir()?.join(".claude"),
    };
    Some(dir.join(".credentials.json"))
}

fn home_dir() -> Option<PathBuf> {
    ["HOME", "USERPROFILE"]
        .into_iter()
        .filter_map(std::env::var_os)
        .find(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|path| Path::new(path).is_absolute())
}

/// Through `/usr/bin/security`, which Claude Code itself uses to write the item, so reading
/// it raises no Keychain prompt. Bounded: a locked Keychain must not hold the task forever.
async fn read_keychain() -> Option<String> {
    let output = tokio::time::timeout(
        PROFILE_TIMEOUT,
        tokio::process::Command::new("/usr/bin/security")
            .args(["find-generic-password", "-s", KEYCHAIN_SERVICE, "-w"])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

fn usable_token(raw: &str, now_ms: u64) -> Option<String> {
    let oauth = serde_json::from_str::<StoredCredentials>(raw.trim()).ok()?.oauth?;
    let token = oauth.access_token.filter(|token| !token.is_empty())?;
    match oauth.expires_at {
        Some(expires_at) if expires_at <= now_ms.saturating_add(EXPIRY_MARGIN_MS) => None,
        _ => Some(token),
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_keeps_only_plan_fields() {
        let profile = serde_json::json!({
            "account": { "email": "someone@example.com", "full_name": "Someone" },
            "organization": {
                "uuid": "138b2c2e-8da8-4fe5-8e14-ad8c6fb2bd0f",
                "name": "Someone's Organization",
                "organization_type": "claude_max",
                "billing_type": "stripe_subscription",
                "rate_limit_tier": "default_claude_max_5x",
                "seat_tier": null,
                "has_extra_usage_enabled": true,
                "subscription_status": "active",
            },
        });
        let plan = plan_from_profile(&profile).unwrap();
        assert_eq!(
            plan,
            ClaudePlan {
                anthropic_organization_id: Some("138b2c2e-8da8-4fe5-8e14-ad8c6fb2bd0f".into()),
                organization_type: "claude_max".into(),
                rate_limit_tier: Some("default_claude_max_5x".into()),
                seat_tier: None,
                billing_type: Some("stripe_subscription".into()),
                subscription_status: Some("active".into()),
                has_extra_usage_enabled: Some(true),
            }
        );
        let sent = serde_json::to_value(&plan).unwrap();
        assert!(sent.get("seat_tier").is_none());
        assert!(!sent.to_string().contains("example.com"));
    }

    #[test]
    fn plan_needs_an_organization_type() {
        assert!(plan_from_profile(&serde_json::json!({})).is_none());
        assert!(plan_from_profile(&serde_json::json!({ "organization": { "rate_limit_tier": "x" } })).is_none());
        // A value the API would refuse is dropped, not sent.
        let profile = serde_json::json!({
            "organization": { "organization_type": "claude_team", "seat_tier": "not a <tier>" },
        });
        assert_eq!(plan_from_profile(&profile).unwrap().seat_tier, None);
    }

    #[test]
    fn token_is_used_only_before_it_expires() {
        let stored = |expires_at: &str| {
            format!(r#"{{"claudeAiOauth":{{"accessToken":"sk-ant-oat01-x","expiresAt":{expires_at}}}}}"#)
        };
        let now = 1_000_000_000;
        assert_eq!(
            usable_token(&stored(&(now + 3_600_000).to_string()), now).as_deref(),
            Some("sk-ant-oat01-x")
        );
        assert_eq!(usable_token(&stored(&(now + 30_000).to_string()), now), None);
        assert_eq!(usable_token(&stored(&(now - 1).to_string()), now), None);
        assert_eq!(usable_token(&stored("null"), now).as_deref(), Some("sk-ant-oat01-x"));
        assert_eq!(usable_token(r#"{"claudeAiOauth":{"accessToken":""}}"#, now), None);
        assert_eq!(usable_token("{}", now), None);
        assert_eq!(usable_token("not json", now), None);
    }
}
