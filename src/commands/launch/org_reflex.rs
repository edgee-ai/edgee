//! Reflex on every launch target: the local proxy ([`crate::local_proxy`]) between an agent and
//! the gateway, labelling each turn the developer starts with Reflex on this machine.
//!
//! Every agent uses the same proxy when the organization enables Reflex or the developer
//! opts in to browser annotation. Only sessions registered with the daemon's annotation
//! page ([`reflex_proxy::board`]) mark their requests with `x-edgee-annotate`. The proxy
//! reads the Messages API, Chat Completions, Responses and Gemini requests alike
//! ([`reflex_proxy::turns::Api`]).
//!
//! Best effort by construction: when the organization's setting cannot be read, Reflex is off,
//! no model can be installed, or the proxy cannot start, the agent talks to the gateway
//! directly, as it would without Reflex.

/// Keeps the proxy alive until the agent exits. Drop before `std::process::exit`
/// so the proxy's private socket directory is removed.
pub(crate) struct OrgProxy {
    gateway: String,
    #[cfg(all(feature = "reflex", unix))]
    proxy: Option<crate::local_proxy::LocalProxy>,
}

impl OrgProxy {
    /// Starts the proxy to `gateway` when the organization runs Reflex for this launch's
    /// `provider` key (a [`crate::config::Profile::provider`] name) or the developer annotates
    /// `agent`'s turns, on the annotation page then. `edgee print-config` starts nothing: it
    /// says so in its notes instead.
    pub(crate) async fn start(
        creds: &crate::config::Credentials,
        provider: &str,
        gateway: &str,
        agent: &str,
        session_id: &str,
    ) -> Self {
        Self::start_with(creds, provider, gateway, agent, session_id, None).await
    }

    /// [`OrgProxy::start`], unless `unannotated` says why this launch's turns never reach the
    /// proxy or are not read by it: then no annotation page is announced to stay empty.
    pub(crate) async fn start_with(
        creds: &crate::config::Credentials,
        provider: &str,
        gateway: &str,
        agent: &str,
        session_id: &str,
        unannotated: Option<&str>,
    ) -> Self {
        let gateway = gateway.trim_end_matches('/').to_string();
        let mut annotating = annotate_turns(crate::config::annotate_env_override(), creds.annotate);
        if let Some(why) = unannotated.filter(|_| annotating) {
            annotating = false;
            let off = format!("Annotation off for {agent}: {why}");
            if super::preview::enabled() {
                super::preview::note(off);
            } else {
                eprintln!("  {off}");
            }
        }
        #[cfg(all(feature = "reflex", unix))]
        {
            let (Some(token), Some(org_id)) = (
                creds.user_token.as_deref().filter(|t| !t.is_empty()),
                creds.org_id.as_deref().filter(|o| !o.is_empty()),
            ) else {
                if annotating {
                    eprintln!("  Annotation off: sign in with `edgee auth login` and select an organization.");
                }
                return Self::direct(gateway);
            };
            let Ok(client) = crate::api::ApiClient::new(token) else {
                if annotating {
                    eprintln!("  Annotation off: could not initialize the Edgee API client.");
                }
                return Self::direct(gateway);
            };
            let key_id = creds
                .provider(provider)
                .and_then(|p| p.api_key_id.as_deref());
            let (org_reflex, sources) = org_runs_reflex(&client, org_id, key_id).await;
            if !org_reflex && !annotating {
                return Self::direct(gateway);
            }
            if super::preview::enabled() {
                if org_reflex {
                    super::preview::note(
                        "Your organization runs Reflex: model requests go through a local Reflex proxy (127.0.0.1, a new port each launch) that labels each turn, then to the gateway.",
                    );
                }
                if annotating {
                    super::preview::note(
                        "Annotation is on: model requests go through a local proxy (127.0.0.1, a new port each launch) that sets x-edgee-annotate, then to the gateway. Its turns go on the annotation page Reflex's daemon serves; without Reflex, this agent is not annotated.",
                    );
                }
                return Self::direct(gateway);
            }
            let page = if annotating {
                match client.into_annotation_api(org_id, session_id) {
                    Ok(api) => Some(reflex_proxy::page::Page::new(api, agent)),
                    Err(e) => {
                        eprintln!("  Annotation off: {e:#}");
                        if !org_reflex {
                            return Self::direct(gateway);
                        }
                        None
                    }
                }
            } else {
                None
            };
            let proxy = match start_reflex(&gateway, org_reflex, sources.as_ref(), page).await {
                Ok(proxy) => Some(proxy),
                Err(e) => {
                    eprintln!("  {} {e:#}", console::style("Reflex not started:").yellow());
                    None
                }
            };
            Self { gateway, proxy }
        }
        #[cfg(not(all(feature = "reflex", unix)))]
        {
            let _ = (provider, session_id);
            if annotating && !super::preview::enabled() {
                eprintln!("  Annotation off for {agent}: this build has no Reflex.");
            }
            Self::direct(gateway)
        }
    }

    /// The gateway, without the proxy.
    pub(crate) fn direct(gateway: impl Into<String>) -> Self {
        Self {
            gateway: gateway.into().trim_end_matches('/').to_string(),
            #[cfg(all(feature = "reflex", unix))]
            proxy: None,
        }
    }

    /// The base URL the agent sends its model requests to, without a trailing slash: the
    /// proxy's (`http://127.0.0.1:<port>`) or the gateway's. The proxy passes every path on as
    /// it came, so append `/v1` as for the gateway.
    pub(crate) fn base_url(&self) -> &str {
        #[cfg(all(feature = "reflex", unix))]
        if let Some(proxy) = &self.proxy {
            return &proxy.base_url;
        }
        &self.gateway
    }
}

/// Whether this launch annotates its turns: `EDGEE_ANNOTATE`, else the profile's `annotate`,
/// else off.
fn annotate_turns(env: Option<bool>, profile: Option<bool>) -> bool {
    env.or(profile).unwrap_or(false)
}

/// Whether the organization runs Reflex for this launch (an admin's setting in the console, for
/// the whole org or for squads, members and keys, read fresh at each launch with the key of
/// `provider` this launch uses), and where Edgee says to install its model from, per bundle
/// format. Off when Edgee cannot say in time: the session starts as usual.
#[cfg(all(feature = "reflex", unix))]
async fn org_runs_reflex(
    client: &crate::api::ApiClient,
    org_id: &str,
    key_id: Option<&str>,
) -> (bool, Option<crate::api::ReflexSources>) {
    match tokio::time::timeout(ORG_REFLEX_TIMEOUT, client.get_org_reflex(org_id, key_id)).await {
        Ok(Ok(org)) => (org.enabled, org.model_sources),
        Ok(Err(e)) => {
            eprintln!(
                "  {} could not read your organization's setting ({e:#}): off this session.",
                console::style("Reflex:").dim()
            );
            (false, None)
        }
        Err(_) => {
            eprintln!(
                "  {} Edgee did not say in time whether your organization runs it for you: off this session.",
                console::style("Reflex:").dim()
            );
            (false, None)
        }
    }
}

/// How long launch waits for the organization's Reflex setting.
#[cfg(all(feature = "reflex", unix))]
const ORG_REFLEX_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Labels this session's turns with Reflex's daemon, which serves the installed model to every
/// session (started now if none runs), through the proxy to `gateway`, if there is a model.
/// No model or no daemon means no browser annotation.
#[cfg(all(feature = "reflex", unix))]
async fn start_reflex(
    gateway: &str,
    org_reflex: bool,
    sources: Option<&crate::api::ReflexSources>,
    page: Option<reflex_proxy::page::Page>,
) -> anyhow::Result<crate::local_proxy::LocalProxy> {
    // The debug labeller runs in-process, without a daemon to serve the page.
    #[cfg(debug_assertions)]
    if crate::config::parse_bool_flag(&std::env::var("EDGEE_REFLEX_SIMULATE").unwrap_or_default())
        == Some(true)
    {
        if page.is_some() {
            if !org_reflex {
                anyhow::bail!("Simulated Reflex has no annotation page.");
            }
            eprintln!("  Annotation off: simulated Reflex has no annotation page.");
        }
        eprintln!("  Reflex: simulated (EDGEE_REFLEX_SIMULATE): fixed rules, no model");
        return crate::reflex::simulated(gateway);
    }
    // The organization runs Reflex: its model is installed now if need be, the launch waiting.
    let bundle = if org_reflex {
        crate::commands::reflex::install_for_launch(sources).await?
    } else if let Ok(bundle) = crate::reflex::default_bundle() {
        bundle
    } else {
        anyhow::bail!("No model installed. Run `edgee reflex pull` to enable annotation.");
    };
    if crate::reflex::SessionDevice::from_env()?.resolve()?.is_none() {
        anyhow::bail!(
            "{}=off disables annotation.",
            crate::reflex::SessionDevice::VARIABLE
        );
    }
    let proxy = crate::reflex::start(bundle, gateway, org_reflex, page).await?;
    let reflex = &proxy.reflex;
    let place = reflex.device.as_deref().unwrap_or("CPU");
    let loading = if reflex.loading { ", loading" } else { "" };
    eprintln!(
        "  {} {} answers on this machine's {place} (shared by your sessions{loading})",
        console::style("Reflex:").dim(),
        reflex.name
    );
    if let Some(shared) = &reflex.shared {
        eprintln!("  {} {shared}", console::style("Reflex:").dim());
    }
    if proxy.annotating() {
        eprintln!(
            "  {} edgee reflex annotate",
            console::style("Annotate in your browser:").dim()
        );
    }
    Ok(proxy)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annotates_from_the_env_else_the_profile_else_not() {
        assert!(!annotate_turns(None, None));
        assert!(annotate_turns(None, Some(true)));
        assert!(annotate_turns(Some(true), Some(false)));
        assert!(!annotate_turns(Some(false), Some(true)));
    }
}
