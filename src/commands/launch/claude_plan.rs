//! The Claude subscription behind a member's Claude Code login, for the console's
//! plan-usage page.
//!
//! Claude Code keeps the plan of its login in `oauthAccount` of its config file
//! (`~/.claude.json`, or `$CLAUDE_CONFIG_DIR/.claude.json`). At `edgee launch claude` on a
//! plan connection, this reads that file and reports the plan fields, plus the rest of
//! `oauthAccount` minus the person's email and name, to the member's Edgee organization.
//! It never holds a token, and no request goes to Anthropic. The file's shape is Claude Code's
//! own and can change, so everything here is best-effort and silent: a missing or unreadable
//! field means no report, never a delay or a message. Opt out with `EDGEE_NO_CLAUDE_PLAN=1`.

use std::path::PathBuf;

use serde::Serialize;

/// `oauthAccount` keys that identify the person rather than the plan: never sent.
const PERSONAL_FIELDS: [&str; 3] = ["emailAddress", "fullName", "displayName"];

/// Fields longer than this are not Claude identifiers; the API refuses them too.
const MAX_FIELD_LEN: usize = 128;

/// What Edgee stores per member. Claude Code's own strings, verbatim.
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
    pub has_extra_usage_enabled: Option<bool>,
    /// Claude Code's `oauthAccount` without [`PERSONAL_FIELDS`], for fields the typed ones
    /// do not cover yet.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oauth_account: Option<serde_json::Value>,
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
    // The file also holds per-project history and can be large: read it off the launch path.
    let raw = tokio::fs::read_to_string(config_path()?).await.ok()?;
    let plan = plan_from_config(&serde_json::from_str(&raw).ok()?)?;
    crate::api::ApiClient::new(user_token)
        .ok()?
        .report_claude_plan(org_id, &plan)
        .await
        .ok()
}

fn config_path() -> Option<PathBuf> {
    let dir = std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|v| !v.is_empty())
        .or_else(|| ["HOME", "USERPROFILE"].into_iter().filter_map(std::env::var_os).find(|v| !v.is_empty()))?;
    Some(PathBuf::from(dir).join(".claude.json"))
}

/// Picks the plan fields out of `oauthAccount`. Only `organizationType` is required, so a
/// field Claude Code renames or drops loses that field alone.
pub(crate) fn plan_from_config(config: &serde_json::Value) -> Option<ClaudePlan> {
    let account = config.get("oauthAccount")?;
    let text = |key: &str| {
        account
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| valid_field(value))
            .map(str::to_owned)
    };
    Some(ClaudePlan {
        anthropic_organization_id: text("organizationUuid"),
        organization_type: text("organizationType")?,
        // A seat's own tier, where the organization sets one, outranks the organization's.
        rate_limit_tier: text("userRateLimitTier").or_else(|| text("organizationRateLimitTier")),
        seat_tier: text("seatTier"),
        billing_type: text("billingType"),
        has_extra_usage_enabled: account
            .get("hasExtraUsageEnabled")
            .and_then(serde_json::Value::as_bool),
        oauth_account: account.as_object().map(|fields| {
            let mut fields = fields.clone();
            for key in PERSONAL_FIELDS {
                fields.remove(key);
            }
            serde_json::Value::Object(fields)
        }),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_reads_typed_fields_and_keeps_the_account_without_personal_fields() {
        let config = serde_json::json!({
            "numStartups": 12,
            "oauthAccount": {
                "accountUuid": "8f89fc9d-0c30-494b-8515-52ff19e39fdb",
                "emailAddress": "someone@example.com",
                "fullName": "Someone",
                "displayName": "Some",
                "organizationName": "someone@example.com's Organization",
                "organizationUuid": "138b2c2e-8da8-4fe5-8e14-ad8c6fb2bd0f",
                "organizationType": "claude_max",
                "organizationRateLimitTier": "default_claude_max_5x",
                "userRateLimitTier": null,
                "seatTier": null,
                "billingType": "stripe_subscription",
                "hasExtraUsageEnabled": true,
            },
        });
        let plan = plan_from_config(&config).unwrap();
        let sent = plan.oauth_account.as_ref().unwrap();
        assert_eq!(sent["organizationRateLimitTier"], "default_claude_max_5x");
        assert_eq!(sent["accountUuid"], "8f89fc9d-0c30-494b-8515-52ff19e39fdb");
        for key in PERSONAL_FIELDS {
            assert!(sent.get(key).is_none(), "{key} was sent");
        }
        assert_eq!(
            ClaudePlan {
                oauth_account: None,
                ..plan.clone()
            },
            ClaudePlan {
                anthropic_organization_id: Some("138b2c2e-8da8-4fe5-8e14-ad8c6fb2bd0f".into()),
                organization_type: "claude_max".into(),
                rate_limit_tier: Some("default_claude_max_5x".into()),
                seat_tier: None,
                billing_type: Some("stripe_subscription".into()),
                has_extra_usage_enabled: Some(true),
                oauth_account: None,
            }
        );
        // The rest of the config (project history, settings) is never sent.
        assert!(!serde_json::to_string(&plan).unwrap().contains("numStartups"));
    }

    #[test]
    fn seat_tier_outranks_organization_tier() {
        let config = serde_json::json!({
            "oauthAccount": {
                "organizationType": "claude_team",
                "organizationRateLimitTier": "default_claude_team",
                "userRateLimitTier": "default_claude_team_premium",
                "seatTier": "team_premium",
            },
        });
        let plan = plan_from_config(&config).unwrap();
        assert_eq!(plan.rate_limit_tier.as_deref(), Some("default_claude_team_premium"));
        assert_eq!(plan.seat_tier.as_deref(), Some("team_premium"));
    }

    #[test]
    fn plan_needs_a_login_with_an_organization_type() {
        // An API-key user has no `oauthAccount`.
        assert!(plan_from_config(&serde_json::json!({ "numStartups": 3 })).is_none());
        assert!(plan_from_config(&serde_json::json!({ "oauthAccount": { "seatTier": "x" } })).is_none());
        // A value the API would refuse is dropped, not sent.
        let config = serde_json::json!({
            "oauthAccount": { "organizationType": "claude_team", "seatTier": "not a <tier>" },
        });
        assert_eq!(plan_from_config(&config).unwrap().seat_tier, None);
    }
}
