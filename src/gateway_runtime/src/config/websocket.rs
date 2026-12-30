//! WebSocket policy shared by CLI and native embed. No browser tokens in query strings.
use crate::kernel::billing::realtime::{Pricing, Usage};
use crate::{Error, Result, config::Config, protocol::realtime::Protocol};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WebSocketConfig {
    /// Opt in to HTTP JSON/SSE and WebSocket on the same native Responses route.
    pub responses_paths: Vec<String>,
    /// An Origin header is rejected unless exactly listed here. No wildcard origins.
    pub allowed_origins: Vec<String>,
    pub max_session_messages: u64,
    pub max_session_bytes: u64,
    pub models: Vec<ModelPolicy>,
}
impl Default for WebSocketConfig {
    fn default() -> Self {
        Self {
            responses_paths: Vec::new(),
            allowed_origins: Vec::new(),
            max_session_messages: 100_000,
            max_session_bytes: 128 * 1024 * 1024,
            models: Vec::new(),
        }
    }
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelPolicy {
    pub model: String,
    pub protocol: Protocol,
    pub price_version: u64,
    /// Whole-session exposure, not per-response limits. Context is billed again each turn.
    pub max_input_tokens: u64,
    pub max_output_tokens: u64,
    pub max_responses: usize,
    pub pricing: Pricing,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metered_plan: Option<crate::kernel::billing::metering::Plan>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BillingEvidence {
    pub policy: ModelPolicy,
    pub observed: Usage,
    pub completed_responses: usize,
    pub complete: bool,
}
/// Optional listener shutdown source; an embedded host otherwise uses instance shutdown.
#[derive(Clone)]
pub struct Shutdown(pub tokio_util::sync::CancellationToken);
/// Keeps the standalone listener's connection permit alive after HTTP Upgrade.
#[doc(hidden)]
#[derive(Clone)]
pub struct ConnectionLease(pub std::sync::Arc<tokio::sync::OwnedSemaphorePermit>);

impl WebSocketConfig {
    pub(crate) fn policy(&self, protocol: Protocol, model: &str) -> Option<&ModelPolicy> {
        self.models
            .iter()
            .find(|m| m.protocol == protocol && m.model == model)
    }
    pub(crate) fn validate(&self, c: &Config) -> Result<()> {
        let fail = |s: &str| Error::Config(s.into());
        if self.max_session_messages == 0
            || self.max_session_bytes == 0
            || self.models.len() > 4096
            || self.allowed_origins.len() > 256
        {
            return Err(fail("invalid WebSocket capacity"));
        }
        for origin in &self.allowed_origins {
            let u = reqwest::Url::parse(origin).map_err(|_| fail("invalid WebSocket origin"))?;
            if !matches!(u.scheme(), "http" | "https")
                || u.origin().ascii_serialization() != *origin
            {
                return Err(fail("WebSocket origins must be exact http(s) origins"));
            }
        }
        let mut seen = std::collections::HashSet::new();
        for p in &self.models {
            if p.model.is_empty()
                || p.model.len() > 256
                || p.price_version == 0
                || p.max_input_tokens == 0
                || p.max_output_tokens == 0
                || !(1..=4096).contains(&p.max_responses)
                || p.max_input_tokens
                    .checked_add(p.max_output_tokens)
                    .is_none()
                || !seen.insert((p.protocol.name(), p.model.as_str()))
                || !p.protocol.enabled()
            {
                return Err(fail("invalid/duplicate WebSocket model policy"));
            }
            if matches!(
                p.protocol,
                Protocol::OpenaiLive | Protocol::GeminiLiveInteractions
            ) {
                return Err(fail(
                    "Live session duration cannot use a WebSocket token policy",
                ));
            }
            if p.metered_plan.is_some() {
                return Err(fail("v3 WebSocket plans require Portal funding"));
            }
            p.pricing.validate()?;
            p.pricing
                .upper_bound(p.max_input_tokens, p.max_output_tokens)?;
        }
        let paths: std::collections::HashSet<_> = self.responses_paths.iter().collect();
        if paths.len() != self.responses_paths.len()
            || self.responses_paths.iter().any(|p| {
                !c.routes.iter().any(|r| {
                    &r.path == p
                        && r.client_protocol == "openai-responses"
                        && r.upstream_protocol == "openai-responses"
                })
            })
        {
            return Err(fail(
                "responses_paths must reference unique native HTTP Responses routes",
            ));
        }
        for r in &c.routes {
            if r.portal_models && super::catalog_protocols::is_pending(&r.upstream_url) {
                continue;
            }
            let dual = self.responses_paths.contains(&r.path);
            let Some(protocol) =
                Protocol::parse(&r.client_protocol).or(dual.then_some(Protocol::OpenaiResponsesWs))
            else {
                if Protocol::parse(&r.upstream_protocol).is_some() {
                    return Err(fail("WebSocket cannot be converted to HTTP/SSE"));
                }
                continue;
            };
            let upstream_protocol = Protocol::parse(&r.upstream_protocol)
                .or(dual.then_some(Protocol::OpenaiResponsesWs))
                .ok_or_else(|| fail("WebSocket cannot be converted to HTTP/SSE"))?;
            if !protocol.can_convert(upstream_protocol) || !upstream_protocol.enabled() {
                return Err(fail("unsupported WebSocket protocol conversion pair"));
            }
            if r.upstream_model.is_none()
                || r.stream.is_some()
                || (!r.portal_models && c.routing.models.iter().any(|m| m.path == r.path))
            {
                return Err(fail(
                    "WebSocket requires a pinned model, no stream override or local model fallback",
                ));
            }
            let mut url = if let Some(id) = r.upstream_url.strip_prefix("peer:") {
                let peer = c
                    .federation
                    .as_ref()
                    .ok_or_else(|| fail("missing federation"))?
                    .provider(id)?;
                if dual
                    || r.byok
                    || r.portal_models
                    || r.api_key_env.is_some()
                    || r.client_protocol != "openai-responses-ws"
                    || r.upstream_protocol != "openai-responses-ws"
                    || peer.reverse.is_none()
                    || r.upstream_model
                        .as_deref()
                        .and_then(|m| peer.imported_name(m))
                        .is_none()
                {
                    return Err(fail(
                        "peer WebSocket requires a reverse peer and an allowed pinned native Responses model without local credentials",
                    ));
                }
                reqwest::Url::parse("wss://peer.federation.invalid/v1/responses")
                    .expect("static logical origin")
            } else {
                reqwest::Url::parse(&r.upstream_url).map_err(|_| fail("invalid WebSocket URL"))?
            };
            if matches!(
                upstream_protocol,
                Protocol::OpenaiLive | Protocol::GeminiLiveInteractions
            ) {
                if url.query().is_some() {
                    return Err(fail(
                        "Live upstream WebSocket requires a URL without a query",
                    ));
                }
                if c.portal.is_some() && !r.portal_models && !r.byok {
                    return Err(fail("Portal Live routes require a BYOK channel"));
                }
            }
            if dual {
                let scheme = match url.scheme() {
                    "http" => "ws",
                    "https" => "wss",
                    _ => return Err(fail("dual Responses requires an http(s) API endpoint")),
                };
                url.set_scheme(scheme)
                    .map_err(|_| fail("invalid WebSocket scheme"))?;
            }
            let loopback = url.host_str().is_some_and(|h| {
                h == "localhost"
                    || h.trim_matches(['[', ']'])
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(|a| a.to_canonical().is_loopback())
            });
            if !matches!(url.scheme(), "ws" | "wss")
                || url.host_str().is_none()
                || (url.scheme() == "ws" && !loopback)
                || !url.username().is_empty()
                || url.password().is_some()
                || url.fragment().is_some()
            {
                return Err(fail(
                    "WebSocket upstream requires fixed wss (ws allowed only on loopback), no credentials/fragment",
                ));
            }
            for (key, value) in url.query_pairs() {
                if upstream_protocol != Protocol::OpenaiRealtime
                    || key != "model"
                    || Some(value.as_ref()) != r.upstream_model.as_deref()
                {
                    return Err(fail(
                        "WebSocket upstream query only permits the fixed Realtime model; credentials belong in headers",
                    ));
                }
            }
            if let Some(access) = &c.access {
                let strict = access.accounting.is_some()
                    || access.tenants.iter().any(|t| t.tokens_per_minute.is_some());
                if strict {
                    if matches!(
                        upstream_protocol,
                        Protocol::OpenaiLive | Protocol::GeminiLiveInteractions
                    ) {
                        return Err(fail(
                            "Live requires host-managed usage instead of local accounting or token TPM",
                        ));
                    }
                    let policy = self
                        .policy(
                            upstream_protocol,
                            r.upstream_model.as_deref().expect("fixed model"),
                        )
                        .ok_or_else(|| {
                            fail("funded/TPM WebSocket route requires an explicit modality policy")
                        })?;
                    if upstream_protocol == Protocol::GeminiLive && policy.max_responses != 1 {
                        return Err(fail(
                            "funded Gemini Live currently requires max_responses = 1; periodic usage is not assumed to be a multi-turn delta",
                        ));
                    }
                    if let Some(a) = &access.accounting {
                        // A modality evidence record is bounded but larger than legacy text records.
                        if a.batch_records > 1024 {
                            return Err(fail(
                                "WebSocket accounting requires batch_records <= 1024 to bound WAL batch bytes",
                            ));
                        }
                        let model = a
                            .models
                            .iter()
                            .find(|m| m.model == policy.model)
                            .ok_or_else(|| {
                                fail("WebSocket model must also have an accounting model binding")
                            })?;
                        if model.max_input_tokens != policy.max_input_tokens
                            || model.max_output_tokens != policy.max_output_tokens
                            || model.price_version != policy.price_version
                            || model.pricing.currency != policy.pricing.currency
                        {
                            return Err(fail(
                                "WebSocket/accounting model bounds, currency and price version must match",
                            ));
                        }
                        let reserve = policy
                            .pricing
                            .upper_bound(policy.max_input_tokens, policy.max_output_tokens)?;
                        if !a.accounts.iter().any(|x| {
                            x.currency == policy.pricing.currency
                                && u128::from(x.grant_quanta) * crate::access::accounting::QUANTUM
                                    >= reserve
                        }) {
                            return Err(fail(
                                "no account grant covers the full WebSocket modality reservation",
                            ));
                        }
                    } else if !access.token_models.iter().any(|m| {
                        m.model == policy.model
                            && m.max_input_tokens == policy.max_input_tokens
                            && m.max_output_tokens == policy.max_output_tokens
                    }) {
                        return Err(fail("WebSocket TPM requires matching token model bounds"));
                    }
                }
            }
        }
        Ok(())
    }
}

impl ModelPolicy {
    pub(crate) fn metered_cost(&self, usage: &Usage) -> Result<u128> {
        if let Some(plan) = &self.metered_plan {
            Ok(plan
                .rate(&crate::kernel::billing::metering::modality_measurements(
                    usage,
                )?)?
                .0)
        } else {
            self.pricing.cost(usage)
        }
    }
}
