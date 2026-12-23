//! Reflex on every launch target: the local proxy ([`crate::local_proxy`]) between an agent and
//! the gateway, labelling each turn the developer starts with Reflex on this machine.
//!
//! `edgee launch claude` starts it while the developer annotates (the Claude Code mod drives
//! it) or the organization runs Reflex for the launch: for the whole org, or for the squads,
//! members and coding-agent keys an admin picked, the launch naming its key. Every other target
//! has no mod: it starts the proxy in the same two cases ([`OrgProxy`]), points the agent's model
//! requests at it, and the developer annotates on the page Reflex's daemon serves
//! ([`reflex_proxy::board`]): without Reflex there is no page, so no annotation. The proxy
//! reads the Messages API, Chat Completions, Responses and Gemini requests alike
//! ([`reflex_proxy::turns::Api`]).
//!
//! Best effort by construction: when the organization's setting cannot be read, Reflex is off,
//! no model can be installed, or the proxy cannot start, the agent talks to the gateway
//! directly, as it would without Reflex.

/// Where an agent without the Claude Code mod sends its model requests: the local proxy when
/// the organization runs Reflex for this launch or the developer annotates, else the gateway
/// itself. Keep it until the
/// agent exits, and drop it before `std::process::exit` (which runs no destructor) so the
/// proxy's private folder is removed.
pub(crate) struct OrgProxy {
    gateway: String,
    #[cfg(unix)]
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
        let gateway = gateway.trim_end_matches('/').to_string();
        #[cfg(unix)]
        {
            let annotating = annotates(creds);
            #[cfg(feature = "reflex")]
            let (org_reflex, sources) = org_runs_reflex(creds, provider).await;
            #[cfg(not(feature = "reflex"))]
            let (org_reflex, sources) = {
                let _ = provider;
                (false, None::<crate::api::ReflexSources>)
            };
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
            let used = crate::local_proxy::Use {
                annotating,
                org_reflex,
            };
            let mut proxy = start_local_proxy(&gateway, used, sources.as_ref()).await;
            // Without a mod the page is the only place to annotate: no page, no annotation,
            // and the proxy is there only when the organization runs Reflex.
            let paged = proxy
                .as_ref()
                .filter(|_| annotating)
                .map(|proxy| open_page(proxy, creds, agent, session_id));
            if paged == Some(false) && !org_reflex {
                proxy = None;
            }
            Self { gateway, proxy }
        }
        #[cfg(not(unix))]
        {
            let _ = (creds, provider, agent, session_id);
            Self::direct(gateway)
        }
    }

    /// The gateway, without the proxy.
    pub(crate) fn direct(gateway: impl Into<String>) -> Self {
        Self {
            gateway: gateway.into().trim_end_matches('/').to_string(),
            #[cfg(unix)]
            proxy: None,
        }
    }

    /// The base URL the agent sends its model requests to, without a trailing slash: the
    /// proxy's (`http://127.0.0.1:<port>`) or the gateway's. The proxy passes every path on as
    /// it came, so append `/v1` as for the gateway.
    pub(crate) fn base_url(&self) -> &str {
        #[cfg(unix)]
        if let Some(proxy) = &self.proxy {
            return &proxy.base_url;
        }
        &self.gateway
    }
}

/// Whether this launch annotates its turns: `EDGEE_ANNOTATE`, else the profile's `annotate`,
/// else off.
pub(super) fn annotates(creds: &crate::config::Credentials) -> bool {
    annotate_turns(crate::config::annotate_env_override(), creds.annotate)
}

fn annotate_turns(env: Option<bool>, profile: Option<bool>) -> bool {
    env.or(profile).unwrap_or(false)
}

/// Puts `agent`'s turns on Reflex's annotation page and says where: false without one. The
/// agent soon draws over the terminal, so at a terminal the first turn also opens the page in
/// the browser.
#[cfg(unix)]
fn open_page(
    proxy: &crate::local_proxy::LocalProxy,
    creds: &crate::config::Credentials,
    agent: &str,
    session_id: &str,
) -> bool {
    let token = creds.user_token.as_deref().unwrap_or("");
    let at_terminal = std::io::IsTerminal::is_terminal(&std::io::stdout());
    let on_first_turn = move |url: String| {
        if at_terminal {
            let _ = open::that_detached(url);
        }
    };
    let page = proxy.open_page(super::mcp::page_api(token, session_id), |page| {
        page.without_mod(agent, on_first_turn)
    });
    match page {
        Ok(Some(url)) => {
            eprintln!("  {} {url}", console::style("Annotate in your browser:").dim());
            if at_terminal {
                eprintln!("  {}", console::style("It opens with your first message.").dim());
            }
            true
        }
        Ok(None) if proxy.reflex.is_none() => {
            eprintln!(
                "  {} off: annotating {agent} needs Reflex. `edgee reflex pull` installs it.",
                console::style("Annotation:").dim()
            );
            false
        }
        Ok(None) => {
            eprintln!(
                "  {} off: Reflex's daemon is from an older edgee. Run `edgee reflex stop`, then launch again.",
                console::style("Annotation:").dim()
            );
            false
        }
        Err(e) => {
            eprintln!(
                "  {} {e:#}",
                console::style("Annotation page not started:").yellow()
            );
            false
        }
    }
}

/// The annotated session's proxy to `gateway`: labelling with Reflex when this build has it and
/// a model is installed, else without (launch says why). None when it cannot start: the session
/// then talks to the gateway directly.
#[cfg(unix)]
pub(crate) async fn start_local_proxy(
    gateway: &str,
    used: crate::local_proxy::Use,
    reflex_sources: Option<&crate::api::ReflexSources>,
) -> Option<crate::local_proxy::LocalProxy> {
    #[cfg(feature = "reflex")]
    let why = match start_reflex(gateway, used, reflex_sources).await {
        Ok(proxy) => return Some(proxy),
        Err(why) => why,
    };
    #[cfg(not(feature = "reflex"))]
    let why = {
        let _ = reflex_sources;
        "this edgee has no Reflex".to_string()
    };
    // Without Reflex the proxy is there for the annotation only.
    if !used.annotating {
        return None;
    }
    match crate::local_proxy::LocalProxy::without_reflex(gateway, &why, used) {
        Ok(proxy) => Some(proxy),
        Err(e) => {
            eprintln!(
                "  {} {e:#}: requests go straight to the gateway this session.",
                console::style("Annotation proxy not started:").yellow()
            );
            None
        }
    }
}

/// Whether the organization runs Reflex for this launch (an admin's setting in the console, for
/// the whole org or for squads, members and keys, read fresh at each launch with the key of
/// `provider` this launch uses), and where Edgee says to install its model from, per bundle
/// format. Off when Edgee cannot say in time: the session starts as usual.
#[cfg(all(feature = "reflex", unix))]
pub(crate) async fn org_runs_reflex(
    creds: &crate::config::Credentials,
    provider: &str,
) -> (bool, Option<crate::api::ReflexSources>) {
    let (Some(token), Some(org_id)) = (
        creds.user_token.as_deref().filter(|t| !t.is_empty()),
        creds.org_id.as_deref().filter(|o| !o.is_empty()),
    ) else {
        return (false, None);
    };
    let Ok(client) = crate::api::ApiClient::new(token) else {
        return (false, None);
    };
    let key_id = creds.provider(provider).and_then(|p| p.api_key_id.as_deref());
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
/// Without one, why (launch says how to install it).
#[cfg(all(feature = "reflex", unix))]
async fn start_reflex(
    gateway: &str,
    used: crate::local_proxy::Use,
    sources: Option<&crate::api::ReflexSources>,
) -> Result<crate::local_proxy::LocalProxy, String> {
    // A stand-in with fixed rules, to try annotation end to end without a model.
    #[cfg(debug_assertions)]
    if crate::config::parse_bool_flag(&std::env::var("EDGEE_REFLEX_SIMULATE").unwrap_or_default())
        == Some(true)
    {
        return match crate::reflex::simulated(gateway, used) {
            Ok(reflex) => {
                eprintln!(
                    "  {} simulated (EDGEE_REFLEX_SIMULATE): fixed rules, no model",
                    console::style("Reflex:").dim()
                );
                Ok(reflex)
            }
            Err(e) => {
                eprintln!("  {} {e:#}", console::style("Reflex not started:").yellow());
                Err(format!("{e:#}"))
            }
        };
    }
    // The organization runs Reflex: its model is installed now if need be, the launch waiting.
    let bundle = if used.org_reflex {
        match crate::commands::reflex::install_for_launch(sources).await {
            Ok(bundle) => bundle,
            Err(e) => {
                eprintln!("  {} {e:#}", console::style("Reflex not installed:").yellow());
                return Err(format!("{e:#}"));
            }
        }
    } else if let Ok(bundle) = crate::reflex::default_bundle() {
        bundle
    } else {
        eprintln!(
            "  {} no model installed: annotation goes without suggestions. `edgee reflex pull` installs one.",
            console::style("Reflex:").dim()
        );
        return Err("No Reflex model installed".into());
    };
    match crate::reflex::SessionDevice::from_env().and_then(crate::reflex::SessionDevice::resolve) {
        Ok(Some(_)) => {}
        Ok(None) => {
            eprintln!(
                "  {} off ({}=off): annotation goes without suggestions.",
                console::style("Reflex:").dim(),
                crate::reflex::SessionDevice::VARIABLE
            );
            return Err(format!("Reflex is off ({}=off)", crate::reflex::SessionDevice::VARIABLE));
        }
        Err(e) => {
            eprintln!("  {} {e:#}", console::style("Reflex not started:").yellow());
            return Err(format!("{e:#}"));
        }
    }
    match crate::reflex::start(bundle, gateway, used).await {
        Ok(proxy) => {
            if let Some(reflex) = &proxy.reflex {
                let place = reflex.device.as_deref().unwrap_or("CPU");
                let loading = if reflex.loading { ", loading" } else { "" };
                eprintln!(
                    "  {} {} answers on this machine's {place} (shared by your sessions{loading})",
                    console::style("Reflex:").dim(),
                    reflex.run
                );
                if let Some(shared) = &reflex.shared {
                    eprintln!("  {} {shared}", console::style("Reflex:").dim());
                }
            }
            Ok(proxy)
        }
        Err(e) => {
            eprintln!("  {} {e:#}", console::style("Reflex not started:").yellow());
            Err(format!("{e:#}"))
        }
    }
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
