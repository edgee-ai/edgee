//! Shared Edgee MCP wiring for CLI agents: the server entry and the
//! session-tracking instructions.

use std::borrow::Cow;
use std::future::Future;
use std::time::Duration;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};

use crate::commands::auth::login;
use crate::config::Credentials;

/// User authentication and launch routing context.
pub(super) fn edgee_http_headers(token: &str, launch_id: &str) -> std::collections::HashMap<String, String> {
    std::collections::HashMap::from([
        ("Authorization".to_string(), format!("Bearer {token}")),
        ("X-Edgee-Launch-Id".to_string(), launch_id.to_string()),
    ])
}

/// Where the annotation page saves this launch's answers.
#[cfg(all(feature = "reflex", unix))]
pub(super) fn page_api(token: &str, launch_id: &str) -> reflex_proxy::page::Api {
    reflex_proxy::page::Api {
        url: crate::config::mcp_base_url(),
        headers: edgee_http_headers(token, launch_id),
        session_id: launch_id.to_string(),
    }
}

/// Edgee HTTP server entry with explicit launch context.
pub(super) fn edgee_http_server(token: &str, launch_id: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "http",
        "url": crate::config::mcp_base_url(),
        "headers": edgee_http_headers(token, launch_id)
    })
}

/// Name of the gateway's org MCP tools server, registered next to `edgee`.
pub(super) const EDGEE_MCP_GATEWAY_SERVER_NAME: &str = "edgee-mcp-gateway";

/// An unverified launch hint only. The gateway authenticates the JWT and
/// decides whether the caller can use private tools.
#[derive(PartialEq, Eq)]
enum KeyOwner {
    Legacy,
    Current,
    Foreign,
}

fn key_owner(key: &str, user_id: Option<&str>) -> Option<KeyOwner> {
    let jwt = key.strip_prefix("sk-edgee-")?;
    let (header, rest) = jwt.split_once('.')?;
    let (payload, signature) = rest.split_once('.')?;
    if header.is_empty() || signature.is_empty() || signature.contains('.') {
        return None;
    }
    let bytes = URL_SAFE_NO_PAD.decode(payload).ok()?;
    let claims: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let subject = claims.as_object()?.get("sub").and_then(|v| v.as_str());
    Some(match subject {
        None => KeyOwner::Legacy,
        Some(sub) if sub.trim().is_empty() => KeyOwner::Legacy,
        Some(sub) if user_id.is_some_and(|id| !id.is_empty() && id != sub) => KeyOwner::Foreign,
        Some(_) => KeyOwner::Current,
    })
}

/// Keep the model credential separate: get-or-create can return a different
/// key. Only cache a reissue of the exact key still in the active profile.
fn cache_reissue(
    profile: &mut Credentials,
    launch: &Credentials,
    provider: &str,
    id: &str,
    key: &str,
) -> bool {
    if profile.user_token != launch.user_token || profile.org_id != launch.org_id {
        return false;
    }
    let Ok(Some(current)) = login::provider_config_mut(profile, provider) else {
        return false;
    };
    if id.is_empty()
        || current.api_key_id.as_deref() != Some(id)
        || launch.provider_api_key(provider) != Some(current.api_key.as_str())
    {
        return false;
    }
    key.clone_into(&mut current.api_key);
    true
}

async fn select_gateway_key<'a>(
    enabled: bool,
    preview: bool,
    cached: &'a str,
    user_id: Option<&str>,
    refresh: impl Future<Output = Option<String>>,
) -> Option<Cow<'a, str>> {
    if !enabled {
        return None;
    }
    match key_owner(cached, user_id) {
        Some(KeyOwner::Foreign) => return None,
        Some(KeyOwner::Legacy) if !preview => {
            if let Some(key) = refresh.await {
                return Some(Cow::Owned(key));
            }
        }
        _ => {}
    }
    // On a failed refresh the old JWT still works for shared tools.
    Some(Cow::Borrowed(cached))
}

/// Select the MCP credential without changing the model key used by this launch.
/// Only legacy keys need a refresh, and preview never makes a request.
pub(super) async fn gateway_key<'a>(
    org: Option<&crate::api::Organization>,
    creds: &'a Credentials,
    provider: &str,
) -> Option<Cow<'a, str>> {
    select_gateway_key(
        super::edgee_mcp_gateway_enabled_with_org(org),
        super::preview::enabled(),
        creds.provider_api_key(provider)?,
        creds.user_id.as_deref(),
        refresh_gateway_key(creds, provider),
    )
    .await
}

async fn refresh_gateway_key(creds: &Credentials, provider: &str) -> Option<String> {
    let client = crate::api::ApiClient::new(creds.user_token.as_deref()?).ok()?;
    let assistant = login::coding_assistant_name(provider).ok()?;
    let item = tokio::time::timeout(
        Duration::from_secs(5),
        client.get_or_create_key(creds.org_id.as_deref()?, assistant),
    )
    .await
    .ok()?
    .ok()?;
    let key = item.key?;
    if key_owner(&key, creds.user_id.as_deref()) != Some(KeyOwner::Current) {
        return None;
    }
    if let Ok(mut file) = crate::config::read_file() {
        let profile = file.profiles.get_mut(&crate::config::active_profile_name());
        if profile.is_some_and(|p| cache_reissue(p, creds, provider, &item.id, &key)) {
            let _ = crate::config::write_file(&file);
        }
    }
    Some(key)
}

pub(super) const GATEWAY_KEY_HEADER: &str = "x-edgee-api-key";

/// The gateway's `/mcp` endpoint, serving the org's MCP tools to the agent.
pub(super) fn edgee_mcp_gateway_url(gateway_url: &str) -> String {
    format!("{}/mcp", gateway_url.trim_end_matches('/'))
}

/// `edgee-mcp-gateway` HTTP server entry for JSON MCP configs.
pub(super) fn edgee_mcp_gateway_server(gateway_url: &str, api_key: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "http",
        "url": edgee_mcp_gateway_url(gateway_url),
        "headers": { (GATEWAY_KEY_HEADER): api_key }
    })
}

/// Told to a member who opted into Edgee MCP when injection is off anyway.
/// Without this the integration would just silently vanish, which reads as a
/// bug rather than a deliberate setting. Names the actual source, so a
/// forgotten export doesn't look like an org decision.
pub(super) fn print_injection_skipped() {
    let reason = if crate::config::mcp_injection_disabled_env_override() == Some(true) {
        "EDGEE_MCP_INJECTION_DISABLED is set"
    } else {
        "Edgee MCP is turned off for your organization"
    };
    println!("{}", console::style(format!("  {reason}, skipping.")).dim());
}

/// Explicit launch-alias page, before the native identity is known.
pub(super) fn session_url(
    creds: &crate::config::Credentials,
    session_id: &str,
) -> anyhow::Result<String> {
    crate::config::console_launch_session_url(creds.org_slug.as_deref(), session_id)
}

pub(super) fn session_instructions(session_id: &str, repo: Option<&str>, session_url: &str) -> String {
    let mut prompt = format!(
        r#"You are running inside the Edgee CLI and have access to the Edgee MCP server for tracking session metadata.

Your Edgee launch ID is: {session_id}
Your session page is: {session_url}

Always pass this launch ID as sessionId to the Edgee MCP tools below. Edgee maps it to your current conversation from the requests you have already sent, so a tool call must come after at least one model response in the current conversation, never before it. If a tool returns a session-not-available error, do not retry immediately: call it again at the end of a later response.

You MUST use the following Edgee MCP tools during this session:

1. `setSessionName` — give the session a short descriptive name (3-6 words) summarizing what the user is working on. Call it once you understand the task, which may take more than one exchange, and call it again whenever the task becomes clearer or changes (the real scope shows up after exploring the code, the user pivots, or the user asks for a name). Never send the same name twice: if the proposed name matches the last name you successfully set in this conversation, skip the call. If no earlier successful call is visible, call it once. When a call is needed, make it once, as your last tool call before your final reply — not at the end of every reply. Arguments:
   - sessionId: "{session_id}"
   - name: the descriptive name.

2. `addSessionPullRequest` — call this EVERY TIME you create OR edit a pull request (e.g., via `gh pr create`, `gh pr edit`, or any other tool). Immediately after the PR is created or modified, call this tool with:
   - sessionId: "{session_id}"
   - pullRequest: the full PR URL.
   This is required for every PR you touch during this session, with no exceptions. Always call it on edits too — the PR may not yet be associated with this session, and the API handles duplicates safely, so redundant calls are harmless."#
    );

    if let Some(repo) = repo {
        prompt.push_str(&format!(
            "\n\n3. `setSessionGitRepo` — call this EXACTLY ONCE (the repository does not change), at the end of a response. Arguments:\n   - sessionId: \"{session_id}\"\n   - repo: \"{repo}\"\n   Do not call this tool again during the session."
        ));
    }

    prompt
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jwt(payload: &str) -> String {
        format!("sk-edgee-e30.{}.sig", URL_SAFE_NO_PAD.encode(payload))
    }

    #[tokio::test]
    async fn legacy_keys_refresh_for_gateway_tools_and_fall_back_to_shared_tools() {
        let owner = jwt(r#"{"sub":"member"}"#);
        for payload in [r#"{}"#, r#"{"sub":""}"#, r#"{"sub":" "}"#, r#"{"sub":null}"#] {
            let cached = jwt(payload);
            let key = select_gateway_key(true, false, &cached, Some("member"), async {
                Some(owner.clone())
            })
            .await;
            assert_eq!(key.as_deref(), Some(owner.as_str()));
            let offline = select_gateway_key(true, false, &cached, None, async { None }).await;
            assert_eq!(offline.as_deref(), Some(cached.as_str()));
        }
    }

    #[tokio::test]
    async fn only_eligible_legacy_launches_request_a_key() {
        let legacy = jwt("{}");
        let owner = jwt(r#"{"sub":"member"}"#);
        let foreign = jwt(r#"{"sub":"other"}"#);
        for (enabled, preview, cached, expected) in [
            (false, false, legacy.as_str(), None),
            (true, true, &legacy, Some(legacy.as_str())),
            (true, false, &owner, Some(owner.as_str())),
            (true, false, &foreign, None),
            (true, false, "ek_opaque", Some("ek_opaque")),
            (true, false, "sk-edgee-opaque", Some("sk-edgee-opaque")),
        ] {
            let key = select_gateway_key(enabled, preview, cached, Some("member"), async {
                panic!("unexpected get-or-create")
            })
            .await;
            assert_eq!(key.as_deref(), expected);
        }
    }

    #[test]
    fn reissue_preserves_settings_and_never_switches_the_model_key() {
        let launch = Credentials {
            codex: Some(crate::config::ProviderConfig {
                api_key: jwt("{}"),
                api_key_id: Some("selected".into()),
                connection: Some("api".into()),
            }),
            ..Default::default()
        };
        let mut profile = launch.clone();
        profile.enable_mcp = Some(false);
        let fresh = jwt(r#"{"sub":"member"}"#);
        assert!(!cache_reissue(&mut profile, &launch, "codex", "other", &fresh));
        assert_eq!(profile.provider_api_key("codex"), launch.provider_api_key("codex"));
        assert!(cache_reissue(&mut profile, &launch, "codex", "selected", &fresh));
        let codex = profile.codex.as_ref().unwrap();
        assert_eq!(codex.api_key, fresh);
        assert_eq!(codex.connection.as_deref(), Some("api"));
        assert_eq!(profile.enable_mcp, Some(false));
        assert!(!cache_reissue(&mut profile, &launch, "codex", "selected", "stale"));
    }

    #[test]
    fn session_tools_run_after_the_first_response_not_before() {
        // The API maps the launch ID to the current conversation from usage, which
        // lands a few seconds after each request; naming first would hit the
        // previous conversation after /clear or /new.
        let prompt = session_instructions("launch-1", Some("owner/repo"), "https://console/s");
        assert!(prompt.contains("Never send the same name twice"));
        assert!(prompt.contains("If no earlier successful call is visible, call it once."));
        assert!(prompt.contains("not at the end of every reply"));
        assert!(!prompt.contains("Prefer calling it once"));
        assert!(!prompt.contains("immediately after the user's first message"));
        assert!(!prompt.contains("substitutes"));
        assert!(prompt.contains(r#"sessionId: "launch-1""#));
    }

    #[test]
    fn http_transport_authenticates_and_binds_current_launch() {
        let server = edgee_http_server("user-token", "launch-current");
        let wire = serde_json::to_string(&server).unwrap();
        let config: serde_json::Value = serde_json::from_str(&wire).unwrap();
        assert_eq!(config["headers"]["Authorization"], "Bearer user-token");
        assert_eq!(config["headers"]["X-Edgee-Launch-Id"], "launch-current");
    }
}
