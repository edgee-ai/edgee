use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// The console rejected the stored user token (HTTP 401): the login has
/// expired. A distinct type rather than a message, so callers can tell "log in
/// again" apart from a network failure (see `ensure_valid_provider_key`).
/// Survives `.context()`; test for it with [`is_auth_expired`].
#[derive(Debug)]
pub struct AuthExpired;

impl std::fmt::Display for AuthExpired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Authentication expired. Please run `edgee auth login` again.")
    }
}

impl std::error::Error for AuthExpired {}

/// Whether `err`, or any error it wraps, is an [`AuthExpired`].
pub fn is_auth_expired(err: &anyhow::Error) -> bool {
    err.downcast_ref::<AuthExpired>().is_some()
}

pub struct ApiClient {
    http: reqwest::Client,
    base_url: String,
}

/// The organization's Reflex setting, as `GET /v1/organizations/{org}/ai-gateway-settings`
/// gives it.
#[cfg(feature = "reflex")]
#[derive(Debug, Default, Deserialize)]
pub struct OrgReflex {
    /// Reflex Code runs on every session.
    #[serde(default, rename = "reflex_enabled")]
    pub enabled: bool,
    /// Where to install the model from (`hf://owner/repo[@revision]` or an https URL), so it
    /// moves without a CLI release. Absent on an older API.
    #[serde(default, rename = "reflex_model_source")]
    pub model_source: Option<String>,
}

/// A Reflex release Edgee publishes, as `GET /v1/reflex/models` gives it: the files to install,
/// each with its size and SHA-256 and a link that downloads it for a while.
#[cfg(feature = "reflex")]
#[derive(Debug, Deserialize)]
pub struct ReflexRelease {
    pub name: String,
    pub version: String,
    pub run: String,
    pub format: u32,
    pub architecture: String,
    pub files: Vec<ReflexFile>,
}

#[cfg(feature = "reflex")]
#[derive(Debug, Deserialize)]
pub struct ReflexFile {
    pub name: String,
    pub size: u64,
    pub sha256: String,
    /// Absent when only checking which release it is.
    #[serde(default)]
    pub url: String,
}

/// Latest recorded request. Missing routing flags mean unknown, never false.
#[derive(Debug, Deserialize, Serialize)]
pub struct LastRequest {
    pub timestamp: String,
    pub model: String,
    pub original_model: Option<String>,
    pub is_reroute: Option<bool>,
    pub is_fallback: Option<bool>,
    pub is_plan_fallback: Option<bool>,
}

#[derive(Deserialize)]
struct RequestLogsResponse {
    data: Vec<LastRequest>,
}

#[derive(Deserialize)]
struct OwnedRequestKey {
    id: String,
    user_id: Option<String>,
}

fn owned_request_key_ids(keys: Vec<OwnedRequestKey>, user_id: &str) -> Vec<String> {
    keys.into_iter()
        .filter(|key| key.user_id.as_deref() == Some(user_id))
        .map(|key| key.id)
        .collect()
}

/// Go encodes nil slices as `null`, which `#[serde(default)]` alone rejects.
fn null_as_default<'de, D, T>(d: D) -> std::result::Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

/// Usage aggregate from `GET /v1/organizations/{org}/usage` (ClickHouse backed,
/// windowed by `period`) — the same payload the console dashboard renders. Only
/// the fields the CLI/front-ends surface are decoded. Everything defaults so a
/// field the API omits never fails the whole fetch.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OrgUsageSummary {
    pub total_requests: u64,
    pub distinct_sessions: u64,
    pub error_requests: u64,
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub reasoning_output_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    /// Nano-USD (divide by 1e9 for dollars), matching the console's cost fields.
    pub total_cost: u64,
    pub input_cost: u64,
    pub cached_input_cost: u64,
    pub cache_creation_input_cost: u64,
    pub output_cost: u64,
    pub reasoning_output_cost: u64,
    pub avg_duration_ms: Option<f64>,
    /// Legacy input-side savings rollup. Kept for existing JSON readers; the
    /// dashboard's figure is the three per-strategy fields below.
    pub token_cost_savings: u64,
    pub tool_compression_cost_savings: u64,
    pub mcp_surface_cost_savings: u64,
    pub output_cost_savings: u64,
    pub uncompressed_tools_tokens: u64,
    pub compressed_tools_tokens: u64,
}

/// Change vs the previous window of the same length, in percent.
#[derive(Debug, Default, Deserialize, Serialize, Clone)]
#[serde(default)]
pub struct UsageDelta {
    pub total_cost_percent: Option<f64>,
    pub total_requests_percent: Option<f64>,
    pub total_tokens_percent: Option<f64>,
}

/// Routing outcome for the window. `estimated_routing_savings` is signed (a
/// reroute can cost more) and `None` when no request carried a priced estimate.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct FallbackSummary {
    pub routed_requests: u64,
    pub fallback_requests: u64,
    pub reroute_requests: u64,
    pub estimated_routing_savings: Option<i64>,
    pub routing_savings_estimate_count: u64,
}

/// One `stats_by_model` row: usage for one (key, provider, model).
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct UsageByModel {
    pub key_uuid: String,
    pub provider: String,
    pub model: String,
    pub total_requests: u64,
    pub total_tokens: u64,
    pub total_cost: u64,
}

/// The API-key metadata the usage payload carries (`stats_by_api_key`).
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct UsageApiKey {
    pub id: String,
    #[serde(rename = "type")]
    pub key_type: Option<String>,
    pub coding_assistant: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct OrgUsage {
    #[serde(default, deserialize_with = "null_as_default")]
    pub summary: OrgUsageSummary,
    #[serde(default)]
    pub delta: Option<UsageDelta>,
    #[serde(default)]
    pub fallback: Option<FallbackSummary>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub stats_by_model: Vec<UsageByModel>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub stats_by_api_key: Vec<UsageApiKey>,
}

/// One row of `GET /v1/organizations/{org}/sessions`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct ApiSession {
    pub session_id: String,
    pub key_uuid: String,
    pub total_requests: u64,
    pub total_cost: u64,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub total_errors: u64,
    pub last_request: String,
    pub total_tool_compression_cost_savings: u64,
    pub total_mcp_surface_cost_savings: u64,
    pub total_output_cost_savings: u64,
    pub estimated_routing_savings: Option<i64>,
}

#[derive(Deserialize)]
struct SessionsResponse {
    #[serde(default, deserialize_with = "null_as_default")]
    data: Vec<ApiSession>,
}

#[derive(Deserialize)]
struct OnlineSessionsResponse {
    online_sessions: u64,
}

#[derive(Deserialize)]
pub struct Organization {
    pub id: String,
    pub slug: String,
    pub name: String,
    /// The gateway base URL configured for this org in the console (region or
    /// self-hosted). Absent/empty when never set; the launch path then falls
    /// back to a local override or the built-in default.
    #[serde(default, rename = "gateway_api_url")]
    pub gateway_url: Option<String>,
    /// Org-level kill switch for Edgee's MCP auto-injection, set in the console.
    /// When true the launch path must not pass `--mcp-config` or the Edgee
    /// system prompt to the coding agent, and must not prompt for the local
    /// preference. Absent (older API) deserializes to `false` — injection stays
    /// allowed.
    #[serde(default)]
    pub mcp_injection_disabled: bool,
    /// The caller's own per-agent "Edgee only" flags, set per member by an org admin in the
    /// console: that agent (Claude Code, Codex) runs on the Edgee key without its own login.
    /// Absent (older API) deserializes to `false`.
    #[serde(default)]
    pub skip_claude_login: bool,
    #[serde(default)]
    pub skip_codex_login: bool,
    /// Whether the org has MCP tools for its members to reach through the
    /// gateway's `/mcp` endpoint. When true, Claude Code and Codex launches
    /// register the `edgee-mcp-gateway` server. Absent (older API) deserializes to
    /// `false` — nothing is registered.
    #[serde(default)]
    pub mcp_tools_available: bool,
}

#[derive(Deserialize)]
struct ListResponse<T> {
    data: Vec<T>,
}

/// Console API error body: `{ "error": { "message": "...", "params": [...] } }`.
#[derive(Deserialize)]
struct ErrorEnvelope {
    error: Option<ErrorBody>,
}

#[derive(Deserialize)]
struct ErrorBody {
    message: Option<String>,
    #[serde(default)]
    params: Vec<ErrorParam>,
}

#[derive(Deserialize)]
struct ErrorParam {
    message: Option<String>,
}

impl ErrorEnvelope {
    /// Best human-readable message: the specific per-parameter messages when
    /// present (e.g. "Must be one of …"), otherwise the top-level message.
    fn describe(&self) -> Option<String> {
        let error = self.error.as_ref()?;
        let params: Vec<String> = error
            .params
            .iter()
            .filter_map(|p| p.message.clone())
            .collect();
        if !params.is_empty() {
            return Some(params.join("; "));
        }
        error.message.clone().filter(|m| !m.is_empty())
    }
}

#[derive(Deserialize)]
pub struct ApiKeyItem {
    pub id: String,
    pub key: Option<String>,
    /// True only when the get-or-create endpoint minted a new key (omitted/false
    /// when an existing key was returned). Gates first-run onboarding.
    #[serde(default)]
    pub created: bool,
    /// Always present in the server response. A key with no expiry is sent as
    /// the Go zero-value sentinel (`0001-01-01T00:00:00Z`), not omitted.
    #[serde(with = "time::serde::rfc3339")]
    pub expires_at: time::OffsetDateTime,
    /// Current compression config on the key (absent when never configured).
    #[serde(default)]
    pub compression: Option<Compression>,
    /// Effective byok_only (org > squad > key resolved server-side): when true,
    /// the gateway only routes this key through the org's/user's own BYOK
    /// provider keys and rejects requests for models with no matching
    /// credentials. Absent/false means no such restriction.
    #[serde(default)]
    pub byok_only: bool,
}

/// Compression techniques to apply to a coding-agent key. Each flag maps to a
/// composable technique on the gateway; the wizard sets all three explicitly so
/// the user's choice fully determines the key configuration.
///
/// The server models these as nullable bools ("inherit from org/group scope"
/// when null); on read we treat null/missing as `false`, and on write we always
/// send explicit values so the user's choice is authoritative.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default)]
pub struct Compression {
    #[serde(default, deserialize_with = "de_bool_lenient")]
    pub tool_result_trimming: bool,
    #[serde(default, deserialize_with = "de_bool_lenient")]
    pub tool_surface_reduction: bool,
    #[serde(default, deserialize_with = "de_bool_lenient")]
    pub output_brevity: bool,
}

/// One upstream provider's configuration for a catalog model.
///
/// The rate fields are US dollars per million tokens. The server omits a rate
/// when it is zero, so a missing field means free, not unknown.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct GatewayModelProvider {
    /// Maximum context window, in tokens, when the model is served by this
    /// provider. Providers disagree (e.g. Anthropic's 1M vs Cursor's 256k for
    /// the same model), so `GatewayModel::preferred_provider` picks between them.
    #[serde(default)]
    pub context_max_size: u64,
    #[serde(default)]
    pub input_token_cost_per_million: f64,
    #[serde(default)]
    pub output_token_cost_per_million: f64,
    #[serde(default)]
    pub cached_input_token_cost_per_million: f64,
    #[serde(default)]
    pub cache_creation_input_token_cost_per_million: f64,
    /// Long-context premiums, e.g. Claude Haiku 5.5 above 100K prompt tokens.
    #[serde(default)]
    pub pricing_tiers: Vec<GatewayPricingTier>,
}

/// A premium tier billing the whole request once its prompt (input, cache reads
/// and cache writes) exceeds `threshold_tokens`. A zero rate means the
/// provider's base rate applies, as in the gateway's own billing.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct GatewayPricingTier {
    #[serde(default)]
    pub threshold_tokens: u64,
    #[serde(default)]
    pub input_token_cost_per_million: f64,
    #[serde(default)]
    pub output_token_cost_per_million: f64,
    #[serde(default)]
    pub cached_input_token_cost_per_million: f64,
    #[serde(default)]
    pub cache_creation_input_token_cost_per_million: f64,
}

/// Rates that replace the base rates for a request whose prompt exceeds
/// `input_threshold` tokens.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GatewayLongContextCost {
    pub input_threshold: u64,
    pub cost: GatewayModelCost,
}

/// Per-million-token rates for a model, in US dollars.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GatewayModelCost {
    pub input: f64,
    pub output: f64,
    /// Reading an existing prompt-cache entry.
    pub cache_read: f64,
    /// Writing a new prompt-cache entry.
    pub cache_write: f64,
}

/// Catalog providers that are coding-app subscriptions rather than LLM APIs.
/// Reaching them means going through Cursor or GitHub Copilot itself, so they are
/// not valid fallback/reroute upstreams for another agent's traffic.
pub const APP_PROVIDERS: [&str; 2] = ["cursor", "github_copilot"];

/// True for a catalog provider that is a coding-app subscription — see
/// [`APP_PROVIDERS`].
pub fn is_app_provider(provider: &str) -> bool {
    APP_PROVIDERS.contains(&provider)
}

/// A model in the gateway catalog (`GET /v1/models`). Only the fields needed to
/// derive a selectable routing identifier and its context window are
/// deserialized.
#[derive(Debug, Clone, Deserialize)]
pub struct GatewayModel {
    pub model_id: String,
    /// Model author (`anthropic`, `openai`, …). Combined with `model_id` this is
    /// the id the gateway's own `/v1/models` listing exposes; see `catalog_id`.
    #[serde(default)]
    pub author_id: String,
    #[serde(default)]
    pub display_name: String,
    /// Gateway-normalized reasoning effort values accepted for this model.
    /// Empty means the catalog exposes no configurable effort knob.
    #[serde(default)]
    pub reasoning_efforts: Vec<String>,
    /// Input content types accepted by the model.
    #[serde(default)]
    pub input_modalities: Vec<String>,
    /// What the model produces: `["text"]` for chat models, `["embedding"]` or
    /// `["image"]` for models no coding agent can talk to. Empty = text.
    #[serde(default)]
    pub output_modalities: Vec<String>,
    #[serde(default)]
    pub aliases: Vec<String>,
    /// Provider name → that provider's config for this model.
    #[serde(default)]
    pub providers: HashMap<String, GatewayModelProvider>,
    #[serde(default)]
    pub active: bool,
    /// Whether the model is covered by the user's plan for fallback/reroute.
    #[serde(default)]
    pub plan_fallback: bool,
}

impl GatewayModel {
    /// A valid routing identifier the server's `IsValidModel` accepts: prefer the
    /// first alias, otherwise `<provider>/<model_id>` (providers sorted for
    /// determinism). App-subscription providers ([`APP_PROVIDERS`]) are only used
    /// when nothing else serves the model, so a route never points at Cursor or
    /// Copilot when a real API provider is available. Returns `None` for a model
    /// with neither an alias nor a provider.
    pub fn route_identifier(&self) -> Option<String> {
        if let Some(alias) = self.aliases.first() {
            return Some(alias.clone());
        }
        let mut providers: Vec<&String> = self.providers.keys().collect();
        providers.sort_by_key(|p| (is_app_provider(p), p.to_string()));
        providers
            .first()
            .map(|p| format!("{}/{}", p, self.model_id))
    }

    /// True when the model is served *only* through a coding-app subscription
    /// (Cursor, GitHub Copilot) — e.g. `cursor/composer-2`. Such a model is
    /// unreachable as a fallback/reroute target, so agent model lists hide it.
    pub fn app_subscription_only(&self) -> bool {
        !self.providers.is_empty() && self.providers.keys().all(|p| is_app_provider(p))
    }

    /// Whether the model answers in text, so a coding agent can use it: not an
    /// embedding or image-only model.
    pub fn produces_text(&self) -> bool {
        self.output_modalities.is_empty() || self.output_modalities.iter().any(|m| m == "text")
    }

    /// `<author_id>/<model_id>` — the id used by the gateway's OpenAI-style
    /// `/v1/models` listing, so it joins this console catalog entry to the model
    /// ids agent configs are built from. `None` when `author_id` is absent.
    pub fn catalog_id(&self) -> Option<String> {
        if self.author_id.is_empty() {
            return None;
        }
        Some(format!("{}/{}", self.author_id, self.model_id))
    }

    /// The provider entry whose numbers describe this model. Context window and
    /// rates are both read from this single entry so they always describe the
    /// same upstream rather than being mixed across providers.
    ///
    /// Prefers the author's own entry — the native window, most accurate for an
    /// `<author>/<model>` route. Otherwise takes the smallest declared window,
    /// since overstating the window is the harmful direction: an agent that
    /// thinks it has more room than the upstream allows compacts too late and the
    /// request is rejected. Ties break on provider name, because `providers` is a
    /// `HashMap` and an arbitrary winner would make the emitted rates unstable.
    fn preferred_provider(&self) -> Option<&GatewayModelProvider> {
        if let Some(native) = self
            .providers
            .get(&self.author_id)
            .filter(|p| p.context_max_size > 0)
        {
            return Some(native);
        }
        let smallest_window = self
            .providers
            .iter()
            .filter(|(_, p)| p.context_max_size > 0)
            .min_by(|(a_name, a), (b_name, b)| {
                a.context_max_size
                    .cmp(&b.context_max_size)
                    .then_with(|| a_name.cmp(b_name))
            })
            .map(|(_, p)| p);
        if smallest_window.is_some() {
            return smallest_window;
        }
        // No provider declares a window, but its rates may still be known.
        self.providers
            .iter()
            .min_by(|(a_name, _), (b_name, _)| a_name.cmp(b_name))
            .map(|(_, p)| p)
    }

    /// The context window to advertise for this model, in tokens. `None` when no
    /// provider declares one.
    pub fn context_limit(&self) -> Option<u64> {
        self.preferred_provider()
            .map(|p| p.context_max_size)
            .filter(|c| *c > 0)
    }

    /// The per-million-token rates to advertise for this model. `None` only when
    /// the model has no provider entries at all; a model that is genuinely free
    /// yields zeroed rates.
    pub fn cost(&self) -> Option<GatewayModelCost> {
        self.preferred_provider().map(|p| GatewayModelCost {
            input: p.input_token_cost_per_million,
            output: p.output_token_cost_per_million,
            cache_read: p.cached_input_token_cost_per_million,
            cache_write: p.cache_creation_input_token_cost_per_million,
        })
    }

    /// The long-context rates to advertise next to [`Self::cost`], from the same
    /// provider. Agents model a single tier, so with several the lowest
    /// threshold wins: it is exact up to the next threshold, where the gateway
    /// switches again.
    pub fn long_context_cost(&self) -> Option<GatewayLongContextCost> {
        let provider = self.preferred_provider()?;
        let base = self.cost()?;
        let tier = provider
            .pricing_tiers
            .iter()
            .filter(|t| t.threshold_tokens > 0)
            .min_by_key(|t| t.threshold_tokens)?;
        let or_base = |rate: f64, base: f64| if rate > 0.0 { rate } else { base };
        Some(GatewayLongContextCost {
            input_threshold: tier.threshold_tokens,
            cost: GatewayModelCost {
                input: or_base(tier.input_token_cost_per_million, base.input),
                output: or_base(tier.output_token_cost_per_million, base.output),
                cache_read: or_base(tier.cached_input_token_cost_per_million, base.cache_read),
                cache_write: or_base(
                    tier.cache_creation_input_token_cost_per_million,
                    base.cache_write,
                ),
            },
        })
    }
}

/// A key's own compression flags as the server stores them. `None` means
/// "inherit from the org/squad scope", which [`Compression`] flattens to `false`.
///
/// Serialized with explicit `null`s: the update endpoint replaces the whole
/// struct, so omitting a field would not be the same as leaving it untouched.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct KeyCompression {
    pub tool_result_trimming: Option<bool>,
    pub tool_surface_reduction: Option<bool>,
    pub output_brevity: Option<bool>,
}

impl From<Compression> for KeyCompression {
    fn from(c: Compression) -> Self {
        Self {
            tool_result_trimming: Some(c.tool_result_trimming),
            tool_surface_reduction: Some(c.tool_surface_reduction),
            output_brevity: Some(c.output_brevity),
        }
    }
}

/// Compression settings sent to the key-update endpoint. Routing fields are
/// omitted so edits leave the key's server-side routing configuration untouched.
#[derive(Debug, Clone, Serialize)]
pub struct KeySettings {
    pub compression: KeyCompression,
}

/// One row of the key list endpoint. Unlike the by-id endpoint, `compression`
/// here is the key's raw value (nulls intact), not the org/squad-resolved one.
#[derive(Debug, Clone, Deserialize)]
pub struct KeyListItem {
    pub id: String,
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(default)]
    pub coding_assistant: Option<String>,
    #[serde(default)]
    pub active: bool,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub expires_at: Option<time::OffsetDateTime>,
    #[serde(default)]
    pub compression: Option<KeyCompression>,
}

/// A skill: markdown instructions the assistant loads when the task matches.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub struct PluginSkill {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Folded into the rendered description — SKILL.md frontmatter has no field
    /// for it (verified against installed plugins under `~/.claude/plugins`).
    #[serde(default)]
    pub when_to_use: String,
    #[serde(default)]
    pub body: String,
}

/// A subagent: a named system prompt the assistant can delegate to.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub struct PluginSubagent {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub prompt: String,
    #[serde(default, deserialize_with = "de_collection_lenient")]
    pub allowed_tools: Vec<String>,
}

/// A hook: a shell command bound to an assistant lifecycle event.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub struct PluginHook {
    #[serde(default)]
    pub name: String,
    /// Claude Code's event set (`PreToolUse`, `SessionStart`, …). Kept as a
    /// String so a new server-side event never breaks a launch.
    #[serde(default)]
    pub event: String,
    /// Tool-name pattern. The server already blanks this on non-tool events.
    #[serde(default)]
    pub matcher: String,
    #[serde(default)]
    pub command: String,
    /// Seconds. Zero means the assistant's own default, and is omitted on write.
    #[serde(default)]
    pub timeout: u32,
}

/// A remote MCP server the assistant connects to over HTTP.
///
/// There is no stdio counterpart. A stdio server runs as a local child process,
/// so it presupposes a binary on this machine that the plugin never ships; the
/// API refuses to store one.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub struct PluginMcpServer {
    #[serde(default)]
    pub name: String,
    /// Always `http`. Kept so a second transport can appear without a migration.
    #[serde(default)]
    pub transport: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub auth: PluginMcpAuth,
    #[serde(default, deserialize_with = "de_collection_lenient")]
    pub headers: HashMap<String, String>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub struct PluginMcpAuth {
    #[serde(default, rename = "type")]
    pub kind: String,
}

impl PluginMcpServer {
    /// Missing auth preserves legacy header behavior. Explicit none and OAuth
    /// never emit stale headers into assistant configuration.
    pub fn effective_headers(&self) -> Option<&HashMap<String, String>> {
        match self.auth.kind.as_str() {
            "none" | "oauth" => None,
            _ => (!self.headers.is_empty()).then_some(&self.headers),
        }
    }
}

/// How many components of each kind a plugin carries.
///
/// Sent on every plugin payload, including the metadata view that leaves the
/// four component vectors empty — so anything that only counts reads this and
/// never has to know which view it was handed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct PluginComponentCounts {
    #[serde(default)]
    pub skill: usize,
    #[serde(default)]
    pub subagent: usize,
    #[serde(default)]
    pub hook: usize,
    #[serde(default)]
    pub mcp: usize,
}

/// An org plugin (`GET /v1/organizations/{org}/plugins`), already filtered
/// server-side to what targets the caller.
///
/// There is no install state and no per-member opt-in: an assigned plugin lands
/// on the machine at the next launch. `active` is the whole story.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub struct Plugin {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub description: String,

    #[serde(default, deserialize_with = "de_collection_lenient")]
    pub skills: Vec<PluginSkill>,
    #[serde(default, deserialize_with = "de_collection_lenient")]
    pub subagents: Vec<PluginSubagent>,
    #[serde(default, deserialize_with = "de_collection_lenient")]
    pub hooks: Vec<PluginHook>,
    #[serde(default, deserialize_with = "de_collection_lenient")]
    pub mcp_servers: Vec<PluginMcpServer>,

    /// Counts for all four kinds, present even on the metadata view where the
    /// vectors above arrive empty. Read this rather than `.len()` anywhere the
    /// payload may not carry the bodies.
    #[serde(default)]
    pub component_counts: PluginComponentCounts,

    /// Whether this plugin is in force for this user: the org's assignment covers
    /// them, so it lands on this machine at the next launch. **The only field
    /// materialization filters on.**
    ///
    /// There is no opt-in — an assigned plugin arrives. Admins receive the whole
    /// org catalogue, so a false here is how they tell the rows aimed at someone
    /// else from the ones aimed at them.
    #[serde(default, deserialize_with = "de_bool_lenient")]
    pub active: bool,
    /// Server-set on every write. The change signal for the on-disk cache —
    /// `version` is author-controlled and can stay put across a content edit.
    #[serde(default)]
    pub updated_at: String,
    /// Bumped by every server-side mutation. This is what the launch-time sync
    /// compares against the cache to decide whether to re-download the bodies.
    ///
    /// Zero means the server did not send one — a plugin stored before the field
    /// existed. Treat it as "unknown" and always re-fetch, never as a match.
    #[serde(default)]
    pub revision: u64,
}

impl Plugin {
    /// What the console shows as the plugin's title.
    pub fn title(&self) -> &str {
        if self.display_name.is_empty() {
            &self.name
        } else {
            &self.display_name
        }
    }
}

/// Deserializes a nullable/absent bool field as `false` rather than erroring.
fn de_bool_lenient<'de, D>(deserializer: D) -> std::result::Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<bool>::deserialize(deserializer)?.unwrap_or(false))
}

/// Deserializes a nullable/absent collection as empty rather than erroring.
///
/// `#[serde(default)]` alone only covers an *omitted* field; an explicit `null`
/// still fails. The server sends `[]`/`{}` today, but a launch must never break
/// on a shape change — same reasoning as `de_bool_lenient`.
fn de_collection_lenient<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionStats {
    /// Agent-facing ID returned by the API, including when queried by launch alias.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub session_id: String,
    pub total_requests: u64,
    pub total_cost: u64,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub total_cached_input_tokens: u64,
    pub total_cache_creation_input_tokens: u64,
    pub total_reasoning_output_tokens: u64,
    pub total_token_cost_savings: u64,
    pub total_errors: u64,
    pub total_uncompressed_tools_tokens: u64,
    pub total_compressed_tools_tokens: u64,
    pub tool_compression_stats: Option<HashMap<String, ToolCompressionStat>>,
    /// Output brevity (prompt nudging the model toward shorter responses): count of
    /// requests with brevity enabled and the summed assumed output-reduction
    /// fraction. There's no counterfactual for what a response would have been
    /// without the nudge, so this is estimated, not measured — average rate =
    /// `total_brevity_rate / total_brevity_requests`. Absent on session logs
    /// stored before this field was added, hence the lenient default.
    #[serde(default)]
    pub total_brevity_requests: u64,
    #[serde(default)]
    pub total_brevity_rate: f64,
    /// Tool surface reduction (MCP tool catalog consolidated into a single virtual
    /// search tool): tools-block token size before/after. Absent on session logs
    /// stored before this field was added, hence the lenient default.
    #[serde(default)]
    pub total_mcp_surface_tokens_before: u64,
    #[serde(default)]
    pub total_mcp_surface_tokens_after: u64,
}

impl SessionStats {
    /// Whether the session actually recorded traffic. A launch that exits
    /// without sending a single request through the gateway reports all zeroes,
    /// and there is nothing worth printing for it.
    pub fn has_activity(&self) -> bool {
        self.total_requests > 0
            || self.total_input_tokens > 0
            || self.total_output_tokens > 0
            || self.total_errors > 0
    }
}

/// Live totals of a running session (`GET .../sessions/{id}/summary`), as the
/// statusline shows them. Unlike [`SessionStats`] it does not close the session.
/// Every field defaults so a gateway-side addition or omission never breaks it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionSummary {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub session_id: String,
    pub total_requests: u64,
    /// Nanodollars.
    pub total_cost: u64,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub total_cached_input_tokens: u64,
    pub total_tool_compression_cost_savings: u64,
    pub total_mcp_surface_cost_savings: u64,
    pub total_output_cost_savings: u64,
    pub total_fallback_requests: u64,
    pub last_request_is_fallback: bool,
    pub last_request_model: String,
}

impl SessionSummary {
    /// Cost Edgee saved on this session, in nanodollars.
    pub fn total_savings(&self) -> u64 {
        self.total_tool_compression_cost_savings
            + self.total_mcp_surface_cost_savings
            + self.total_output_cost_savings
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCompressionStat {
    pub count: u64,
    pub before: u64,
    pub after: u64,
}

#[derive(Debug, Serialize)]
pub struct SessionRerouteRequest<'a> {
    pub api_key_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_model: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_model: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_provider: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub passthrough_mode: Option<bool>,
    pub expires_at: &'a str,
}

/// Session savings in nano-USD. Missing fields mean unavailable, not zero.
#[derive(Debug, Deserialize, Serialize)]
pub struct SessionSavings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub total_cost: Option<u64>,
    pub total_token_cost_savings: Option<u64>,
    pub total_output_cost_savings: Option<u64>,
    pub estimated_routing_savings: Option<u64>,
}

impl ApiClient {
    pub fn new(token: &str) -> Result<Self> {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::AUTHORIZATION,
            reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))
                .context("Invalid token")?,
        );

        let http = reqwest::Client::builder()
            .default_headers(headers)
            .timeout(Duration::from_secs(30))
            .build()
            .context("Failed to create HTTP client")?;

        Ok(Self {
            http,
            base_url: crate::config::console_api_base_url(),
        })
    }

    #[cfg(test)]
    pub(crate) fn with_base_url(token: &str, base_url: &str) -> Result<Self> {
        let mut client = Self::new(token)?;
        client.base_url = base_url.to_string();
        Ok(client)
    }

    /// The newest Reflex release for `device` that a runtime reading bundle `format` can run
    /// (`GET /v1/reflex/models`), with a link per file to download it, or without links when
    /// only checking which it is; None when Edgee has none for it yet. A server without the
    /// endpoint (404) is an error naming it: it is not "no model".
    #[cfg(feature = "reflex")]
    pub async fn get_reflex_release(
        &self,
        device: &str,
        format: u32,
        links: bool,
    ) -> Result<Option<ReflexRelease>> {
        // `device` and `format` are plain words and digits: nothing to escape.
        let check = if links { "" } else { "&check=1" };
        let url = format!(
            "{}/v1/reflex/models?device={device}&format={format}{check}",
            self.base_url
        );
        let resp = self
            .http
            .get(&url)
            .send()
            .await
            .context("Failed to ask Edgee for the Reflex model")?;
        match resp.status().as_u16() {
            404 => anyhow::bail!(
                "{} does not offer Reflex downloads yet. To use another Edgee, pick its profile: `edgee -p <profile> reflex …`.",
                self.base_url
            ),
            503 => anyhow::bail!("Reflex downloads are unavailable right now. Try again later."),
            _ => check_status(&resp, "download the Reflex model")?,
        }
        #[derive(Deserialize)]
        struct Answer {
            release: Option<ReflexRelease>,
        }
        let answer: Answer = resp
            .json()
            .await
            .context("Invalid Reflex release response")?;
        Ok(answer.release)
    }

    pub async fn list_organizations(&self) -> Result<Vec<Organization>> {
        let url = format!("{}/v1/organizations", self.base_url);
        let resp = self
            .http
            .get(&url)
            .send()
            .await
            .context("Failed to list organizations")?;
        check_status(&resp, "list organizations")?;
        let body: ListResponse<Organization> =
            resp.json().await.context("Invalid organization response")?;
        Ok(body.data)
    }

    /// Fetches a single organization (`GET /v1/organizations/{org}`). Used at
    /// launch to read the org's configured `gateway_api_url` fresh, so a console
    /// change takes effect on the next launch without re-login.
    pub async fn get_organization(&self, org_id: &str) -> Result<Organization> {
        let url = format!("{}/v1/organizations/{}", self.base_url, org_id);
        let resp = self
            .http
            .get(&url)
            .send()
            .await
            .context("Failed to fetch organization")?;
        check_status(&resp, "fetch organization")?;
        resp.json().await.context("Invalid organization response")
    }

    /// Whether the organization runs Reflex Code on every developer's machine, and where to
    /// install it from (`reflex_enabled` and `reflex_model_source` on
    /// `GET /v1/organizations/{org}/ai-gateway-settings`, which an admin sets and every member
    /// reads). Absent on an older API: off, and the CLI's own source.
    #[cfg(feature = "reflex")]
    pub async fn get_org_reflex(&self, org_id: &str) -> Result<OrgReflex> {
        let url = format!(
            "{}/v1/organizations/{org_id}/ai-gateway-settings",
            self.base_url
        );
        let resp = self
            .http
            .get(&url)
            .send()
            .await
            .context("Failed to ask Edgee whether Reflex is on")?;
        check_status(&resp, "read the organization's Reflex setting")?;
        resp.json()
            .await
            .context("Invalid gateway settings response")
    }

    /// Usage aggregate for a time window (`period`: 1h/3h/6h/24h/7d/30d). This is
    /// the account-scoped, cross-device data the console dashboard uses — unlike
    /// `edgee stats`'s local session logs.
    ///
    /// `user_id` narrows the aggregate to one member (the console's "My usage"
    /// toggle). Only org admins can widen or redirect the scope; the API pins
    /// regular members to themselves regardless of what we send, so passing our
    /// own id is the way to get "my usage" for everyone.
    pub async fn get_org_usage(
        &self,
        org_id: &str,
        period: &str,
        user_id: Option<&str>,
    ) -> Result<OrgUsage> {
        let url = format!(
            "{}/v1/organizations/{}/usage?period={}{}",
            self.base_url,
            org_id,
            period,
            user_id.map_or(String::new(), |id| format!("&user_id={id}"))
        );
        let resp = self
            .http
            .get(&url)
            .send()
            .await
            .context("Failed to fetch org usage")?;
        check_status(&resp, "fetch org usage")?;
        resp.json().await.context("Invalid usage response")
    }

    /// IDs of the org's API keys owned by `user_id`. Used to scope requests and
    /// sessions to one person: those endpoints ignore `user_id` for admins, so
    /// filtering by owned keys is the only way to keep an admin's view personal.
    pub async fn get_owned_key_ids(&self, org_id: &str, user_id: &str) -> Result<Vec<String>> {
        anyhow::ensure!(!user_id.is_empty(), "Missing user ID for key lookup");
        let response = self
            .http
            .get(format!(
                "{}/v1/organizations/{org_id}/api_keys",
                self.base_url
            ))
            .send()
            .await
            .context("Failed to fetch request keys")?;
        check_status(&response, "fetch request keys")?;
        let keys: Vec<OwnedRequestKey> = response.json().await.context("Invalid request keys")?;
        Ok(owned_request_key_ids(keys, user_id))
    }

    /// The org's API keys the caller may see, with each key's raw compression flags.
    pub async fn list_keys(&self, org_id: &str) -> Result<Vec<KeyListItem>> {
        let response = self
            .http
            .get(format!(
                "{}/v1/organizations/{org_id}/api_keys",
                self.base_url
            ))
            .send()
            .await
            .context("Failed to list API keys")?;
        check_status(&response, "list API keys")?;
        response.json().await.context("Invalid API keys response")
    }

    /// Latest request across `key_ids` in the selected usage window.
    pub async fn get_last_request(
        &self,
        org_id: &str,
        period: &str,
        key_ids: &[String],
    ) -> Result<Option<LastRequest>> {
        // An empty key filter would expose the entire org to admins.
        if key_ids.is_empty() {
            return Ok(None);
        }
        let mut query = vec![("period", period), ("page", "1"), ("page_size", "1")];
        query.extend(key_ids.iter().map(|id| ("api_key_id", id.as_str())));
        let mut url =
            reqwest::Url::parse(&format!("{}/v1/organizations/{org_id}/logs", self.base_url))?;
        url.query_pairs_mut().extend_pairs(query);
        let response = self
            .http
            .get(url)
            .send()
            .await
            .context("Failed to fetch latest request")?;
        check_status(&response, "fetch latest request")?;
        let logs: RequestLogsResponse = response.json().await.context("Invalid request logs")?;
        Ok(logs.data.into_iter().next())
    }

    /// Most recent sessions across `key_ids` in the window, newest first.
    pub async fn get_sessions(
        &self,
        org_id: &str,
        period: &str,
        key_ids: &[String],
        page_size: usize,
    ) -> Result<Vec<ApiSession>> {
        // Same guard as `get_last_request`: no keys means no personal scope.
        if key_ids.is_empty() {
            return Ok(Vec::new());
        }
        let size = page_size.to_string();
        let mut query = vec![
            ("period", period),
            ("page", "1"),
            ("page_size", size.as_str()),
        ];
        query.extend(key_ids.iter().map(|id| ("api_key_id", id.as_str())));
        let mut url = crate::config::url_with_path(
            &self.base_url,
            &["v1", "organizations", org_id, "sessions"],
        )?;
        url.query_pairs_mut().extend_pairs(query);
        let response = self
            .http
            .get(url)
            .send()
            .await
            .context("Failed to fetch sessions")?;
        check_status(&response, "fetch sessions")?;
        let body: SessionsResponse = response.json().await.context("Invalid sessions response")?;
        Ok(body.data)
    }

    /// Number of sessions currently online (live "active" count), narrowed to one
    /// member when `user_id` is set — same scoping rules as [`Self::get_org_usage`].
    pub async fn get_online_sessions_count(
        &self,
        org_id: &str,
        user_id: Option<&str>,
    ) -> Result<u64> {
        let mut url = crate::config::url_with_path(
            &self.base_url,
            &["v1", "organizations", org_id, "sessions", "online-count"],
        )?;
        if let Some(user_id) = user_id {
            url.query_pairs_mut().append_pair("user_id", user_id);
        }
        let resp = self
            .http
            .get(url)
            .send()
            .await
            .context("Failed to fetch online session count")?;
        check_status(&resp, "fetch online session count")?;
        let body: OnlineSessionsResponse =
            resp.json().await.context("Invalid online-count response")?;
        Ok(body.online_sessions)
    }

    /// Lists the gateway model catalog used to configure agents. Served by the console API
    /// (`console_api_base_url`, e.g. `api.edgee.app`) — not the gateway, whose
    /// `/v1/models` is the stripped OpenAI listing.
    pub async fn list_models(&self) -> Result<Vec<GatewayModel>> {
        let url = format!("{}/v1/models", self.base_url);
        let resp = self
            .http
            .get(&url)
            .send()
            .await
            .context("Failed to list models")?;
        check_status(&resp, "list models")?;
        resp.json().await.context("Invalid models response")
    }

    /// Catalog filtered by the organization's enabled models and providers.
    pub async fn list_available_models(&self, org_id: &str) -> Result<Vec<GatewayModel>> {
        let url = format!(
            "{}/v1/organizations/{org_id}/available-models",
            self.base_url
        );
        let resp = self
            .http
            .get(url)
            .send()
            .await
            .context("Failed to load available models")?;
        check_status(&resp, "load available models")?;
        resp.json()
            .await
            .context("Invalid available models response")
    }

    /// Lists the org plugins that target the signed-in user, without the
    /// component bodies — names, flags, `revision` and `component_counts` only.
    /// Returns a raw array (no `{ data: [...] }` wrapper).
    ///
    /// Admins receive the whole org catalogue, including plugins that do not
    /// target them — read `targeted`/`active` rather than assuming membership.
    ///
    /// This is the only shape the endpoint has: server-side the components sit in
    /// a separate row that the list query does not read. Callers must not
    /// materialize from it — the four component vectors come back empty, and
    /// writing that to disk would delete every delivered file. Pair it with
    /// `get_plugin` for the ones whose revision moved.
    pub async fn list_plugins_metadata(&self, org_id: &str) -> Result<Vec<Plugin>> {
        let url = format!("{}/v1/organizations/{}/plugins", self.base_url, org_id);
        let resp = self
            .http
            .get(&url)
            .send()
            .await
            .context("Failed to list plugins")?;
        check_status(&resp, "list plugins")?;
        resp.json().await.context("Invalid plugins response")
    }

    /// One plugin with its component bodies. 404s for a plugin that does not
    /// target the caller, so a member cannot read another squad's package.
    pub async fn get_plugin(&self, org_id: &str, plugin_id: &str) -> Result<Plugin> {
        let url = format!(
            "{}/v1/organizations/{}/plugins/{}",
            self.base_url, org_id, plugin_id
        );
        let resp = self
            .http
            .get(&url)
            .send()
            .await
            .context("Failed to fetch plugin")?;
        check_status(&resp, "fetch plugin")?;
        resp.json().await.context("Invalid plugin response")
    }

    pub async fn get_or_create_key(
        &self,
        org_id: &str,
        coding_assistant: &str,
    ) -> Result<ApiKeyItem> {
        let url = format!(
            "{}/v1/organizations/{}/api_keys/get-or-create",
            self.base_url, org_id
        );
        let body = serde_json::json!({ "coding_assistant": coding_assistant, "compression": true });
        let resp = self
            .http
            .post(&url)
            .json(&body)
            .send()
            .await
            .context("Failed to get or create API key")?;

        let status = resp.status();
        if status.is_success() {
            return resp.json().await.context("Invalid API key response");
        }
        // Surface the server's explanation (e.g. an unsupported coding_assistant)
        // instead of a bare status code.
        let text = resp.text().await.unwrap_or_default();
        let server_msg = serde_json::from_str::<ErrorEnvelope>(&text)
            .ok()
            .and_then(|e| e.describe());
        match (status.as_u16(), server_msg) {
            (401, _) => Err(AuthExpired.into()),
            (_, Some(msg)) => anyhow::bail!("{msg}"),
            (s, None) => anyhow::bail!("Failed to get or create API key: HTTP {s}"),
        }
    }

    /// Updates compression for an existing coding-agent key without changing routing.
    /// Surfaces the server's error message directly.
    pub async fn update_key_settings(
        &self,
        org_id: &str,
        key_id: &str,
        settings: &KeySettings,
    ) -> Result<()> {
        let url = format!(
            "{}/v1/organizations/{}/api_keys/{}",
            self.base_url, org_id, key_id
        );
        let resp = self
            .http
            .post(&url)
            .json(settings)
            .send()
            .await
            .context("Failed to update key settings")?;

        let status = resp.status();
        if status.is_success() {
            return Ok(());
        }
        let body = resp.text().await.unwrap_or_default();
        let server_msg = serde_json::from_str::<ErrorEnvelope>(&body)
            .ok()
            .and_then(|e| e.error)
            .and_then(|e| e.message)
            .filter(|m| !m.is_empty());
        match (status.as_u16(), server_msg) {
            (401, _) => Err(AuthExpired.into()),
            (_, Some(msg)) => anyhow::bail!("{msg}"),
            _ => anyhow::bail!("Failed to update key settings: HTTP {status}"),
        }
    }

    /// Fetches a single coding-agent key by id.
    ///
    /// `Ok(None)` means the key no longer exists (HTTP 404) — e.g. it was deleted
    /// in the console — so the caller can re-provision it. `Err` is reserved for
    /// transient/other failures (network, auth, 5xx) where the key's existence is
    /// unknown and the caller must not assume it's gone.
    pub async fn get_key_by_id(&self, org_id: &str, key_id: &str) -> Result<Option<ApiKeyItem>> {
        let url = format!(
            "{}/v1/organizations/{}/api_keys/{}",
            self.base_url, org_id, key_id
        );
        let resp = self
            .http
            .get(&url)
            .send()
            .await
            .context("Failed to fetch API key")?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        check_status(&resp, "fetch API key")?;
        resp.json()
            .await
            .map(Some)
            .context("Invalid API key response")
    }

    fn session_url(&self, org: &str, session_id: &str, action: &str) -> Result<reqwest::Url> {
        crate::config::url_with_path(
            &self.base_url,
            &["v1", "organizations", org, "sessions", session_id, action],
        )
    }

    fn launch_session_url(&self, org: &str, launch_id: &str, action: &str) -> Result<reqwest::Url> {
        crate::config::url_with_path(
            &self.base_url,
            &[
                "v1",
                "organizations",
                org,
                "launch-sessions",
                launch_id,
                action,
            ],
        )
    }

    pub async fn put_session_reroute(
        &self,
        org_id: &str,
        session_id: &str,
        request: &SessionRerouteRequest<'_>,
    ) -> Result<()> {
        let url = self.launch_session_url(org_id, session_id, "reroute")?;
        let resp = self
            .http
            .put(url)
            .json(request)
            .send()
            .await
            .context("Failed to create session reroute")?;
        check_status(&resp, "create session reroute")?;
        Ok(())
    }

    pub async fn set_session_cli_version(
        &self,
        org_id: &str,
        session_id: &str,
        version: &str,
        api_key_id: Option<&str>,
    ) -> Result<()> {
        let url = self.launch_session_url(org_id, session_id, "cli-version")?;
        let mut body = serde_json::json!({ "version": version });
        if let Some(key_id) = api_key_id {
            body["api_key_id"] = serde_json::json!(key_id);
        }
        let resp = self
            .http
            .post(url)
            .json(&body)
            .send()
            .await
            .context("Failed to report CLI version")?;
        check_status(&resp, "report CLI version")?;
        Ok(())
    }

    /// Reports the caller's own Claude subscription, read from Claude Code's config at
    /// launch, for the console's plan-usage page.
    pub async fn report_claude_plan(
        &self,
        org_id: &str,
        plan: &crate::commands::launch::claude_plan::ClaudePlan,
    ) -> Result<()> {
        let url = crate::config::url_with_path(
            &self.base_url,
            &["v1", "organizations", org_id, "claude-plan"],
        )?;
        let resp = self
            .http
            .post(url)
            .json(plan)
            .send()
            .await
            .context("Failed to report Claude plan")?;
        check_status(&resp, "report Claude plan")?;
        Ok(())
    }

    /// Reads live native-session savings without closing the session. Uses the
    /// summary endpoint rather than the full session detail's raw usage queries.
    pub async fn get_session_savings(
        &self,
        org_id: &str,
        session_id: &str,
    ) -> Result<SessionSavings> {
        let url = self.session_url(org_id, session_id, "summary")?;
        self.session_savings_at(url).await
    }

    pub async fn get_launch_session_savings(
        &self,
        org_id: &str,
        launch_id: &str,
    ) -> Result<SessionSavings> {
        self.session_savings_at(self.launch_session_url(org_id, launch_id, "summary")?)
            .await
    }

    async fn session_savings_at(&self, url: reqwest::Url) -> Result<SessionSavings> {
        let resp = self
            .http
            .get(url)
            .send()
            .await
            .context("Failed to read session savings; check your connection and try again")?;
        check_status(&resp, "read session savings")?;
        resp.json()
            .await
            .context("Invalid session savings response")
    }

    /// Closes the launch and returns only its usage, across any native session resets.
    /// Resuming a native session in another launch does not repeat its earlier usage.
    /// The returned session ID still identifies the latest native session for links.
    ///
    /// `None` means the gateway never saw this session (404) — the agent ran but
    /// no request went through Edgee — as opposed to an error, which means we
    /// simply could not find out.
    pub async fn get_session_stats(
        &self,
        org_id: &str,
        session_id: &str,
    ) -> Result<Option<SessionStats>> {
        let url = self.launch_session_url(org_id, session_id, "end")?;
        let resp = self
            .http
            .post(url)
            .send()
            .await
            .context("Failed to get session stats")?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        check_status(&resp, "get session stats")?;
        resp.json()
            .await
            .map(Some)
            .context("Invalid session stats response")
    }

    /// Running totals of a session, without ending it. `org` is an org ID or slug.
    pub async fn get_session_summary(&self, org: &str, session_id: &str) -> Result<SessionSummary> {
        let url = self.session_url(org, session_id, "summary")?;
        let resp = self
            .http
            .get(url)
            .send()
            .await
            .context("Failed to get session summary")?;
        check_status(&resp, "get session summary")?;
        resp.json()
            .await
            .context("Invalid session summary response")
    }

    /// Summary for a launcher-known raw ID, without native/launch ambiguity.
    pub async fn get_launch_session_summary(
        &self,
        org: &str,
        launch_id: &str,
    ) -> Result<SessionSummary> {
        let resp = self
            .http
            .get(self.launch_session_url(org, launch_id, "summary")?)
            .send()
            .await
            .context("Failed to get launch session summary")?;
        check_status(&resp, "get launch session summary")?;
        resp.json()
            .await
            .context("Invalid launch session summary response")
    }
}

fn check_status(resp: &reqwest::Response, action: &str) -> Result<()> {
    let status = resp.status();
    if status.is_success() {
        return Ok(());
    }
    match status.as_u16() {
        401 => Err(AuthExpired.into()),
        403 => anyhow::bail!(
            "Permission denied: you don't have access to {action} on this organization."
        ),
        404 => {
            anyhow::bail!("Not found while trying to {action}. The resource may have been deleted.")
        }
        _ => anyhow::bail!("Failed to {action}: HTTP {status}"),
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn session_summary_and_end_preserve_opaque_ids() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = ApiClient::with_base_url(
            "token",
            &format!("http://{}/api/", listener.local_addr().unwrap()),
        )
        .unwrap();
        let server = tokio::spawn(async move {
            for (method, action, status) in [
                ("GET", "summary", "200 OK"),
                ("POST", "end", "404 Not Found"),
            ] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                loop {
                    let mut buf = [0; 1024];
                    let count = stream.read(&mut buf).await.unwrap();
                    assert!(count > 0);
                    request.extend_from_slice(&buf[..count]);
                    if request.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let request = String::from_utf8(request).unwrap();
                let collection = if action == "end" {
                    "launch-sessions"
                } else {
                    "sessions"
                };
                assert!(request.starts_with(&format!(
                    "{method} /api/v1/organizations/org%2Fteam/{collection}/agent:run%2F%E4%BC%9A%E8%A9%B1%3Fq%23fragment%25/{action} HTTP/1.1"
                )));
                let body = r#"{"session_id":"agent:run/会話?q#fragment%","total_requests":2}"#;
                stream.write_all(format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()
                ).as_bytes()).await.unwrap();
            }
        });
        let id = "agent:run/会話?q#fragment%";
        let summary = client.get_session_summary("org/team", id).await.unwrap();
        assert_eq!(summary.session_id, id);
        assert_eq!(summary.total_requests, 2);
        assert!(client
            .get_session_stats("org/team", id)
            .await
            .unwrap()
            .is_none());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn session_savings_reads_without_ending_session_and_preserves_unknowns() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        for (status, body) in [
            (
                "200 OK",
                r#"{"total_cost":100,"total_token_cost_savings":0,"total_output_cost_savings":42,"estimated_routing_savings":null}"#,
            ),
            ("200 OK", "{}"),
            ("404 Not Found", "{}"),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                loop {
                    let mut buf = [0; 1024];
                    let count = stream.read(&mut buf).await.unwrap();
                    assert!(count > 0);
                    request.extend_from_slice(&buf[..count]);
                    if request.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                stream.write_all(format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
                String::from_utf8(request).unwrap()
            });
            let mut client = super::ApiClient::new("test-token").unwrap();
            client.base_url = format!("http://{address}");
            let result = client
                .get_session_savings("org", "agent:run/会話?q#fragment%")
                .await;
            let request = server.await.unwrap();
            assert!(
                request.starts_with("GET /v1/organizations/org/sessions/agent:run%2F%E4%BC%9A%E8%A9%B1%3Fq%23fragment%25/summary HTTP/1.1")
            );
            assert!(request
                .to_lowercase()
                .contains("authorization: bearer test-token"));
            if status == "200 OK" {
                let value = serde_json::to_value(result.unwrap()).unwrap();
                assert!(value["estimated_routing_savings"].is_null());
                if body == "{}" {
                    assert!(value["total_token_cost_savings"].is_null());
                    assert!(value["total_cost"].is_null());
                } else {
                    assert_eq!(value["total_cost"], 100);
                    assert_eq!(value["total_token_cost_savings"], 0);
                    assert_eq!(value["total_output_cost_savings"], 42);
                }
            } else {
                assert!(result.is_err());
            }
        }
    }

    #[tokio::test]
    async fn session_reroute_sends_authenticated_put_and_propagates_rejection() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        for status in ["200 OK", "403 Forbidden", "404 Not Found"] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut data = Vec::new();
                let (headers, body) = loop {
                    let mut buf = [0; 4096];
                    let count = stream.read(&mut buf).await.unwrap();
                    assert!(count > 0);
                    data.extend_from_slice(&buf[..count]);
                    if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                        let headers = String::from_utf8(data[..end].to_vec()).unwrap();
                        let length: usize = headers
                            .lines()
                            .find_map(|line| {
                                let (key, value) = line.split_once(':')?;
                                key.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse().unwrap())
                            })
                            .unwrap();
                        if data.len() >= end + 4 + length {
                            let body: serde_json::Value =
                                serde_json::from_slice(&data[end + 4..end + 4 + length]).unwrap();
                            break (headers, body);
                        }
                    }
                };
                stream.write_all(format!("HTTP/1.1 {status}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}").as_bytes()).await.unwrap();
                (headers, body)
            });
            let mut client = super::ApiClient::new("test-token").unwrap();
            client.base_url = format!("http://{address}");
            let request = super::SessionRerouteRequest {
                api_key_id: "key",
                source_model: Some("*"),
                target_model: Some("openai/gpt-5"),
                target_provider: None,
                effort: None,
                passthrough_mode: None,
                expires_at: "2026-10-02T12:00:00Z",
            };
            let result = client
                .put_session_reroute("org", "agent:run/会話?q#fragment%", &request)
                .await;
            assert_eq!(result.is_ok(), status == "200 OK");
            let (headers, body) = server.await.unwrap();
            assert!(
                headers.starts_with("PUT /v1/organizations/org/launch-sessions/agent:run%2F%E4%BC%9A%E8%A9%B1%3Fq%23fragment%25/reroute HTTP/1.1")
            );
            assert!(headers
                .to_ascii_lowercase()
                .contains("authorization: bearer test-token"));
            assert_eq!(
                body,
                serde_json::json!({
                    "api_key_id": "key", "source_model": "*", "target_model": "openai/gpt-5",
                    "expires_at": "2026-10-02T12:00:00Z"
                })
            );
        }
    }

    #[tokio::test]
    async fn session_registration_sends_key_and_supports_version_only_clients() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        for key_id in [Some("claude-key"), None] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client = ApiClient::with_base_url(
                "token",
                &format!("http://{}", listener.local_addr().unwrap()),
            )
            .unwrap();
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut data = Vec::new();
                let body = loop {
                    let mut buf = [0; 4096];
                    let count = stream.read(&mut buf).await.unwrap();
                    assert!(count > 0, "request closed before body arrived");
                    data.extend_from_slice(&buf[..count]);
                    let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let head = String::from_utf8_lossy(&data[..end]);
                    assert!(head.starts_with(
                        "POST /v1/organizations/org/launch-sessions/agent:run%2F%E4%BC%9A%E8%A9%B1%3Fq%23fragment%25/cli-version HTTP/1.1"
                    ));
                    let length = head
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().unwrap())
                        })
                        .unwrap();
                    if data.len() >= end + 4 + length {
                        break serde_json::from_slice::<serde_json::Value>(
                            &data[end + 4..end + 4 + length],
                        )
                        .unwrap();
                    }
                };
                assert_eq!(body["version"], "0.15.3");
                match key_id {
                    Some(id) => assert_eq!(body["api_key_id"], id),
                    None => assert!(body.get("api_key_id").is_none()),
                }
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                    )
                    .await
                    .unwrap();
            });
            client
                .set_session_cli_version("org", "agent:run/会話?q#fragment%", "0.15.3", key_id)
                .await
                .unwrap();
            server.await.unwrap();
        }
    }

    #[test]
    fn latest_request_preserves_unknown_routing_and_filters_keys() {
        let row: super::LastRequest =
            serde_json::from_str(r#"{"timestamp":"2026-09-23T12:00:00.123456Z","model":"kimi"}"#)
                .unwrap();
        assert_eq!(row.is_reroute, None);
        let keys = serde_json::from_str(
            r#"[{"id":"mine","user_id":"me"},{"id":"other","user_id":"them"},{"id":"unknown"}]"#,
        )
        .unwrap();
        assert_eq!(super::owned_request_key_ids(keys, "me"), vec!["mine"]);
        let logs: super::RequestLogsResponse = serde_json::from_str(r#"{"data":[]}"#).unwrap();
        assert!(logs.data.is_empty());
        let row: super::LastRequest = serde_json::from_str(
            r#"{"timestamp":"2026-09-23T12:00:00Z","model":"kimi","original_model":"opus","is_reroute":true,"is_fallback":false}"#,
        ).unwrap();
        assert_eq!(row.is_reroute, Some(true));
        assert_eq!(row.original_model.as_deref(), Some("opus"));
    }

    use super::*;

    /// Serves one canned `status` response to whatever request arrives.
    async fn one_shot_server(status: &'static str) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                let mut buf = [0; 1024];
                let count = stream.read(&mut buf).await.unwrap();
                assert!(count > 0);
                request.extend_from_slice(&buf[..count]);
            }
            let body = "{}";
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        });
        (base, server)
    }

    #[tokio::test]
    async fn rejected_token_is_auth_expired_through_context() {
        let (base, server) = one_shot_server("401 Unauthorized").await;
        let client = ApiClient::with_base_url("dead", &base).unwrap();
        let err = client
            .get_key_by_id("org", "key")
            .await
            .context("validating key")
            .err()
            .expect("a 401 must fail");
        assert!(is_auth_expired(&err));
        // The user-facing message is unchanged.
        assert!(format!("{:#}", err).contains("run `edgee auth login` again"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn server_errors_are_not_auth_expired() {
        let (base, server) = one_shot_server("500 Internal Server Error").await;
        let client = ApiClient::with_base_url("token", &base).unwrap();
        let err = client
            .get_key_by_id("org", "key")
            .await
            .err()
            .expect("a 500 must fail");
        assert!(!is_auth_expired(&err));
        server.await.unwrap();
    }

    fn catalog_model(json: &str) -> GatewayModel {
        serde_json::from_str(json).unwrap()
    }

    fn stats(json: &str) -> SessionStats {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn empty_session_has_no_activity() {
        let zeroes = r#"{"total_requests":0,"total_cost":0,"total_input_tokens":0,
            "total_output_tokens":0,"total_cached_input_tokens":0,
            "total_cache_creation_input_tokens":0,"total_reasoning_output_tokens":0,
            "total_token_cost_savings":0,"total_errors":0,
            "total_uncompressed_tools_tokens":0,"total_compressed_tools_tokens":0,
            "tool_compression_stats":null}"#;
        assert!(!stats(zeroes).has_activity());

        // A session that only errored still happened, and is worth reporting.
        let mut errored = stats(zeroes);
        errored.total_errors = 1;
        assert!(errored.has_activity());

        let mut used = stats(zeroes);
        used.total_requests = 1;
        assert!(used.has_activity());
    }

    #[test]
    fn catalog_id_joins_author_and_model() {
        let m = catalog_model(r#"{"model_id":"claude-opus-5","author_id":"anthropic"}"#);
        assert_eq!(m.catalog_id().as_deref(), Some("anthropic/claude-opus-5"));
        // No author means no gateway-listing id to join on.
        assert!(catalog_model(r#"{"model_id":"m1"}"#).catalog_id().is_none());
    }

    #[test]
    fn catalog_model_deserializes_reasoning_efforts() {
        let model = catalog_model(
            r#"{"model_id":"claude-opus-5","author_id":"anthropic","reasoning_efforts":["none","low","medium","high","xhigh","max"]}"#,
        );
        assert_eq!(
            model.reasoning_efforts,
            ["none", "low", "medium", "high", "xhigh", "max"]
        );
    }

    #[test]
    fn catalog_model_deserializes_input_modalities() {
        let model =
            catalog_model(r#"{"model_id":"claude-opus-5","input_modalities":["text","image"]}"#);
        assert_eq!(model.input_modalities, ["text", "image"]);
    }

    #[test]
    fn app_subscription_only_flags_cursor_and_copilot_exclusives() {
        let only_cursor = catalog_model(r#"{"model_id":"composer-2","providers":{"cursor":{}}}"#);
        assert!(only_cursor.app_subscription_only());

        let only_apps = catalog_model(
            r#"{"model_id":"claude-opus-4-8-fast","providers":{
                 "cursor":{},"github_copilot":{}}}"#,
        );
        assert!(only_apps.app_subscription_only());

        // A real API provider alongside them keeps the model routable.
        let mixed =
            catalog_model(r#"{"model_id":"gpt-5.4","providers":{"cursor":{},"openai":{}}}"#);
        assert!(!mixed.app_subscription_only());

        // No providers declared is not an app-only model.
        assert!(!catalog_model(r#"{"model_id":"m1"}"#).app_subscription_only());
    }

    #[test]
    fn context_limit_prefers_the_authors_own_provider() {
        // Cursor serves this model with a larger window than Anthropic does; the
        // author's native entry still wins for an `anthropic/...` route.
        let m = catalog_model(
            r#"{"model_id":"claude-haiku-4-5","author_id":"anthropic","providers":{
                 "anthropic":{"context_max_size":200000},
                 "cursor":{"context_max_size":256000}}}"#,
        );
        assert_eq!(m.context_limit(), Some(200_000));
    }

    #[test]
    fn context_limit_falls_back_to_the_smallest_non_zero_window() {
        // Served only via third parties (no `meta` provider entry): take the
        // smallest declared window rather than overstating it.
        let m = catalog_model(
            r#"{"model_id":"llama-3-3-70b-instruct","author_id":"meta","providers":{
                 "bedrock_us-east-1":{"context_max_size":128000},
                 "bedrock_eu-west-3":{"context_max_size":8192},
                 "vertex":{"context_max_size":0}}}"#,
        );
        assert_eq!(m.context_limit(), Some(8192));
    }

    #[test]
    fn long_context_cost_takes_the_lowest_tier_and_fills_zero_rates_from_base() {
        let m = catalog_model(
            r#"{"model_id":"claude-haiku-5-5","author_id":"anthropic","providers":{
                 "anthropic":{"context_max_size":1000000,
                   "input_token_cost_per_million":0.1,"output_token_cost_per_million":0.5,
                   "cached_input_token_cost_per_million":0.01,
                   "cache_creation_input_token_cost_per_million":0.125,
                   "pricing_tiers":[
                     {"threshold_tokens":500000,"input_token_cost_per_million":9},
                     {"threshold_tokens":100000,"input_token_cost":500,
                      "input_token_cost_per_million":0.5,"output_token_cost_per_million":2.5,
                      "cached_input_token_cost_per_million":0.05}]}}}"#,
        );
        assert_eq!(
            m.long_context_cost(),
            Some(GatewayLongContextCost {
                input_threshold: 100_000,
                cost: GatewayModelCost {
                    input: 0.5,
                    output: 2.5,
                    cache_read: 0.05,
                    cache_write: 0.125,
                },
            })
        );

        let flat = catalog_model(
            r#"{"model_id":"claude-opus-5-5","author_id":"anthropic","providers":{
                 "anthropic":{"input_token_cost_per_million":4}}}"#,
        );
        assert_eq!(flat.long_context_cost(), None);
    }

    #[test]
    fn cost_comes_from_the_same_provider_as_the_context_window() {
        // Cursor declares the smaller window but different rates; both numbers must
        // describe Anthropic's entry, not a mix of the two.
        let m = catalog_model(
            r#"{"model_id":"claude-sonnet-4-5","author_id":"anthropic","providers":{
                 "anthropic":{"context_max_size":1000000,
                   "input_token_cost_per_million":3,"output_token_cost_per_million":15,
                   "cached_input_token_cost_per_million":0.3,
                   "cache_creation_input_token_cost_per_million":3.75},
                 "cursor":{"context_max_size":256000,
                   "input_token_cost_per_million":99,"output_token_cost_per_million":99}}}"#,
        );
        assert_eq!(m.context_limit(), Some(1_000_000));
        assert_eq!(
            m.cost(),
            Some(GatewayModelCost {
                input: 3.0,
                output: 15.0,
                cache_read: 0.3,
                cache_write: 3.75,
            })
        );
    }

    #[test]
    fn cost_is_zeroed_for_a_free_model() {
        // The server omits zero rates, so absent fields mean free, not unknown.
        let m = catalog_model(
            r#"{"model_id":"glm-4.5-flash","author_id":"zai","providers":{
                 "zai":{"context_max_size":128000}}}"#,
        );
        assert_eq!(
            m.cost(),
            Some(GatewayModelCost {
                input: 0.0,
                output: 0.0,
                cache_read: 0.0,
                cache_write: 0.0,
            })
        );
    }

    #[test]
    fn cost_is_known_even_when_no_provider_declares_a_window() {
        let m = catalog_model(
            r#"{"model_id":"m1","author_id":"acme","providers":{
                 "acme":{"input_token_cost_per_million":7}}}"#,
        );
        assert_eq!(m.context_limit(), None);
        assert_eq!(m.cost().map(|c| c.input), Some(7.0));
    }

    #[test]
    fn provider_selection_breaks_ties_on_name_for_stable_rates() {
        // Equal windows: the winner must not depend on HashMap iteration order.
        let m = catalog_model(
            r#"{"model_id":"m1","author_id":"acme","providers":{
                 "zeta":{"context_max_size":128000,"input_token_cost_per_million":9},
                 "alpha":{"context_max_size":128000,"input_token_cost_per_million":1}}}"#,
        );
        for _ in 0..16 {
            assert_eq!(m.cost().map(|c| c.input), Some(1.0));
        }
    }

    #[test]
    fn cost_is_absent_only_when_there_are_no_providers() {
        assert_eq!(catalog_model(r#"{"model_id":"m1"}"#).cost(), None);
    }

    #[test]
    fn context_limit_is_absent_when_no_provider_declares_one() {
        let m = catalog_model(
            r#"{"model_id":"m1","author_id":"acme","providers":{"acme":{"context_max_size":0}}}"#,
        );
        assert_eq!(m.context_limit(), None);
        assert_eq!(catalog_model(r#"{"model_id":"m1"}"#).context_limit(), None);
    }

    #[test]
    fn compression_settings_omit_routing_fields() {
        let settings = KeySettings {
            compression: Compression {
                tool_result_trimming: true,
                tool_surface_reduction: false,
                output_brevity: true,
            }
            .into(),
        };
        // Sending null or false for routing fields would overwrite saved routes.
        assert_eq!(
            serde_json::to_value(settings).unwrap(),
            serde_json::json!({
                "compression": {
                    "tool_result_trimming": true,
                    "tool_surface_reduction": false,
                    "output_brevity": true
                }
            })
        );
    }

    #[test]
    fn key_compression_sends_inherited_fields_as_explicit_null() {
        let settings = KeySettings {
            compression: KeyCompression {
                tool_result_trimming: None,
                tool_surface_reduction: Some(false),
                output_brevity: Some(true),
            },
        };
        assert_eq!(
            serde_json::to_value(settings).unwrap(),
            serde_json::json!({
                "compression": {
                    "tool_result_trimming": null,
                    "tool_surface_reduction": false,
                    "output_brevity": true
                }
            })
        );
    }

    #[test]
    fn key_list_item_keeps_null_compression_fields_as_none() {
        let item: KeyListItem = serde_json::from_str(
            r#"{"id":"k1","user_id":"u1","coding_assistant":"claude_code","active":true,
                "expires_at":"0001-01-01T00:00:00Z",
                "compression":{"tool_result_trimming":null,"tool_surface_reduction":true}}"#,
        )
        .unwrap();
        let c = item.compression.unwrap();
        assert_eq!(c.tool_result_trimming, None);
        assert_eq!(c.tool_surface_reduction, Some(true));
        assert_eq!(c.output_brevity, None);
    }

    #[test]
    fn key_list_item_tolerates_missing_optional_fields() {
        let item: KeyListItem = serde_json::from_str(r#"{"id":"k1"}"#).unwrap();
        assert!(item.compression.is_none());
        assert!(item.expires_at.is_none());
        assert!(!item.active);
    }

    #[test]
    fn deserializes_expires_at_sentinel_and_real_timestamp() {
        let no_expiry: ApiKeyItem =
            serde_json::from_str(r#"{"id":"k1","expires_at":"0001-01-01T00:00:00Z"}"#).unwrap();
        assert_eq!(no_expiry.expires_at.year(), 1);

        let with_expiry: ApiKeyItem =
            serde_json::from_str(r#"{"id":"k2","expires_at":"2030-06-15T14:30:00Z"}"#).unwrap();
        assert_eq!(with_expiry.expires_at.year(), 2030);
    }

    /// One item copied from the Go handler's `PluginItem` output, so the field
    /// names here are the contract, not a guess.
    fn plugin_json() -> &'static str {
        r#"{
          "object": "plugin",
          "id": "plg_1",
          "organization_id": "org_1",
          "name": "house-conventions",
          "display_name": "House conventions",
          "version": "1.2.0",
          "description": "The conventions this team already follows.",
          "source": { "kind": "edgee" },
          "skills": [{
            "id": "skl_1", "name": "commit-style",
            "description": "How this team writes commit messages.",
            "when_to_use": "Writing or amending a commit.",
            "body": "Use the imperative mood."
          }],
          "subagents": [{
            "id": "sub_1", "name": "reviewer", "description": "Reviews a diff.",
            "model": "sonnet", "prompt": "Review it.", "allowed_tools": ["Read", "Grep"]
          }],
          "hooks": [{
            "id": "hk_1", "name": "fmt", "event": "PostToolUse",
            "matcher": "Write|Edit", "command": "./fmt.sh", "timeout": 30
          }],
          "mcp_servers": [{
            "id": "mcp_1", "name": "docs", "transport": "http",
            "url": "https://example.com/mcp", "auth": { "type": "headers" },
            "headers": { "X-Token": "t" }
          }],
          "assignment": { "scope": "org", "squad_ids": [], "member_ids": [] },
          "editable": true,
          "active": true,
          "created_at": "2026-08-01T10:00:00Z",
          "updated_at": "2026-08-06T12:00:00Z",
          "created_by": "usr_1"
        }"#
    }

    #[test]
    fn plugin_parses_the_server_shape() {
        let p: Plugin = serde_json::from_str(plugin_json()).unwrap();

        assert_eq!(p.name, "house-conventions");
        assert_eq!(p.title(), "House conventions");
        assert_eq!(p.version, "1.2.0");
        assert_eq!(p.updated_at, "2026-08-06T12:00:00Z");
        assert!(p.active);

        assert_eq!(p.skills.len(), 1);
        assert_eq!(p.skills[0].when_to_use, "Writing or amending a commit.");
        assert_eq!(p.subagents[0].allowed_tools, vec!["Read", "Grep"]);
        assert_eq!(p.hooks[0].timeout, 30);
        assert_eq!(p.mcp_servers[0].transport, "http");
        assert_eq!(p.mcp_servers[0].url, "https://example.com/mcp");
        assert_eq!(p.mcp_servers[0].auth.kind, "headers");
    }

    #[test]
    fn plugin_title_falls_back_to_the_identifier() {
        let p: Plugin = serde_json::from_str(r#"{"id":"p","name":"house-conventions"}"#).unwrap();
        assert_eq!(p.title(), "house-conventions");
    }

    /// Go omits empty collections and can send explicit nulls. Neither may turn
    /// into a launch-time deserialization failure.
    #[test]
    fn plugin_tolerates_missing_and_null_collections() {
        let bare: Plugin = serde_json::from_str(r#"{"id":"p1"}"#).unwrap();
        assert!(bare.skills.is_empty() && bare.mcp_servers.is_empty());
        assert!(!bare.active);

        let nulled: Plugin =
            serde_json::from_str(r#"{"id":"p2","skills":null,"active":null}"#).unwrap();
        assert!(nulled.skills.is_empty());
        assert!(!nulled.active);
    }

    /// Fields the server no longer sends, and ones it may grow later, must not
    /// turn into a launch-time failure — this used to carry `mode`, `targeted`
    /// and `installed_by`.
    #[test]
    fn plugin_ignores_fields_it_does_not_know() {
        let p: Plugin = serde_json::from_str(
            r#"{"id":"p","mode":"optional","targeted":true,"installed_by":["u1"],"active":true}"#,
        )
        .unwrap();

        assert_eq!(p.id, "p");
        assert!(p.active);
    }
}
