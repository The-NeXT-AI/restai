//! Explicit request-scoped provider credentials. Never a user-key directory.
use crate::{Error, Result, billing::Pricing, config::Config, plugin::Registry};
use http::{HeaderMap, HeaderValue, header::HeaderName};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ByokConfig {
    /// Authorization: Bearer by default. Other supported headers carry a raw key.
    pub header: String,
    /// Display estimates keyed by supplier origin, upstream protocol and actual model.
    pub prices: Vec<ByokPrice>,
}
impl Default for ByokConfig {
    fn default() -> Self {
        Self {
            header: "authorization".into(),
            prices: Vec::new(),
        }
    }
}
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ByokPrice {
    pub protocol: String,
    /// Canonical supplier origin; omitted legacy rates require one origin per protocol.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    pub model: String,
    pub pricing: Pricing,
}
impl ByokConfig {
    pub(crate) fn any_channel(config: &Config) -> bool {
        config.routes.iter().any(|r| r.byok) || config.routing.deployments.iter().any(|d| d.byok)
    }
    pub(crate) fn validate(&self, config: &Config, registry: &Registry) -> Result<()> {
        let fail = |message: &str| Error::Config(message.into());
        if self.prices.len() > 4096 {
            return Err(fail("invalid BYOK price capacity"));
        }
        if !matches!(
            self.header.as_str(),
            "authorization" | "x-api-key" | "x-goog-api-key" | "x-restai-upstream-key"
        ) {
            return Err(fail("unsupported BYOK key header"));
        }
        if self.header == "authorization"
            && (config.access.is_some()
                || config.portal.is_some()
                || config.gateway_api_key_env.is_some())
        {
            return Err(fail(
                "BYOK Authorization conflicts with gateway authentication; use x-restai-upstream-key",
            ));
        }
        // Portal coexistence is channel-scoped: BYOK channels bypass portal
        // grants/settle entirely (observation only) while static channels keep
        // prepaid accounting, so mixing cannot double-charge a balance. Local
        // access accounting stays exclusive: it has no per-channel bypass.
        if config
            .access
            .as_ref()
            .is_some_and(|a| a.accounting.is_some())
        {
            return Err(fail(
                "BYOK cost observation cannot be combined with local prepaid accounting",
            ));
        }
        if !config.observability.enabled || !config.observability.usage {
            return Err(fail(
                "BYOK requires observability.enabled and observability.usage",
            ));
        }
        for d in config.routing.deployments.iter().filter(|d| d.byok) {
            if !config
                .routing
                .models
                .iter()
                .any(|m| m.deployments.iter().any(|id| id == &d.id))
            {
                return Err(fail("BYOK deployment is not referenced by any model route"));
            }
        }
        // A caller key authorizes exactly one upstream origin per routing scope.
        // Direct entry routes share one scope (any channel may be picked), while
        // model-routed BYOK deployments are pinned per explicit model rule — the
        // requested model selects the channel, so different models on one entry
        // path may dial different providers. Wildcard rules receive unmatched
        // models and therefore keep the strict per-path scope.
        let mut origins: HashMap<String, String> = HashMap::new();
        let mut protocol_origins: HashMap<&str, HashSet<String>> = HashMap::new();
        let mut byok_origin = |scope: &str, url: &reqwest::Url| -> Result<()> {
            let origin = url.origin().ascii_serialization();
            match origins.get(scope) {
                Some(seen) if seen != &origin => Err(fail(
                    "BYOK channels of one routing scope must share a single upstream origin",
                )),
                Some(_) => Ok(()),
                None => {
                    origins.insert(scope.to_owned(), origin);
                    Ok(())
                }
            }
        };
        let mut channels = 0usize;
        for route in config.routes.iter().filter(|r| r.byok) {
            if config.routing.models.iter().any(|m| m.path == route.path) {
                return Err(fail(
                    "model-routed paths set byok on deployments, not the entry route",
                ));
            }
            let url = validate_channel(
                registry,
                &route.client_protocol,
                &route.upstream_protocol,
                &route.upstream_url,
                route.api_key_env.as_ref(),
                route.upstream_model.as_deref(),
            )?;
            protocol_origins
                .entry(&route.upstream_protocol)
                .or_default()
                .insert(url.origin().ascii_serialization());
            byok_origin(&route.path, &url)?;
            channels += 1;
        }
        for rule in &config.routing.models {
            let route = config
                .routes
                .iter()
                .find(|r| r.path == rule.path)
                .ok_or_else(|| fail("BYOK references an unknown entry route"))?;
            // Explicit model rules scope per model; the wildcard keeps the path scope.
            let scope = if rule.model == "*" {
                rule.path.clone()
            } else {
                format!("{}\u{0}{}", rule.path, rule.model)
            };
            for id in &rule.deployments {
                let deployment = config
                    .routing
                    .deployments
                    .iter()
                    .find(|d| &d.id == id)
                    .ok_or_else(|| fail("unknown BYOK deployment"))?;
                if !deployment.byok {
                    continue;
                }
                let url = validate_channel(
                    registry,
                    &route.client_protocol,
                    &deployment.protocol,
                    &deployment.url,
                    deployment.api_key_env.as_ref(),
                    deployment.model.as_deref(),
                )?;
                protocol_origins
                    .entry(&deployment.protocol)
                    .or_default()
                    .insert(url.origin().ascii_serialization());
                byok_origin(&scope, &url)?;
                channels += 1;
            }
        }
        // Portal-managed entries may legitimately have zero BYOK channels
        // while the catalog is empty: pre-merge routes still declare
        // portal_models, and post-merge configs carry the applied marker.
        if channels == 0 && !config.portal_catalog_applied && !config.wants_portal_catalog() {
            return Err(fail("BYOK configured without any byok channel"));
        }
        let mut prices = HashSet::new();
        for price in &self.prices {
            let origin = price.origin.as_deref().map(price_origin).transpose()?;
            if origin.is_none()
                && protocol_origins
                    .get(price.protocol.as_str())
                    .is_some_and(|o| o.len() > 1)
            {
                return Err(fail(
                    "BYOK prices require origin when a protocol uses multiple supplier origins",
                ));
            }
            if price.model.is_empty()
                || price.model.len() > 256
                || !prices.insert((&price.protocol, &price.model, origin))
            {
                return Err(fail("invalid/duplicate BYOK model price"));
            }
            let adapter = registry.adapter(&price.protocol)?;
            if !adapter.metering_capabilities().trusted_usage {
                return Err(fail("BYOK price protocol lacks trusted usage"));
            }
            price.pricing.validate()?;
            if adapter.operation().is_some_and(|s| s.input_only_pricing()) {
                validate_input_only_price(&price.pricing)?;
            }
        }
        Ok(())
    }
}
/// One upstream channel (direct entry route or routing deployment): the caller
/// key replaces static credentials, so usage metering must stay trusted and the
/// endpoint must not downgrade to plain HTTP off loopback.
fn validate_channel(
    registry: &Registry,
    client_protocol: &str,
    upstream_protocol: &str,
    url: &str,
    static_key: Option<&String>,
    model: Option<&str>,
) -> Result<reqwest::Url> {
    let fail = |message: &str| Error::Config(message.into());
    if static_key.is_some() {
        return Err(fail(
            "BYOK channels cannot have static provider credentials",
        ));
    }
    let client = registry.adapter(client_protocol)?;
    let upstream = registry.adapter(upstream_protocol)?;
    // BYOK never spends platform funds. Admit only audited operation/duplex pairs;
    // optional usage observation is not proof of a zero-cost request.
    let allowed_operation = match (client.operation(), upstream.operation()) {
        (None, None) => true,
        (Some(source), Some(target)) => {
            use crate::protocol::operations::{Format, Operation};
            (source.operation == Operation::SystemOne
                && target.operation == Operation::SystemOne
                && matches!(source.format, Format::Typesafe | Format::Cloudflare)
                && source.format == target.format)
                || crate::config::catalog_protocols::compatible(client_protocol, upstream_protocol)
        }
        _ => false,
    };
    if !allowed_operation
        || (!upstream.metering_capabilities().trusted_usage
            && upstream.operation().is_none()
            && upstream.websocket_protocol().is_none())
    {
        return Err(fail("BYOK requires an upstream with trusted token usage"));
    }
    let url = reqwest::Url::parse(url).map_err(|_| fail("invalid BYOK upstream URL"))?;
    let loopback = url.host_str().is_some_and(|host| {
        host == "localhost"
            || host
                .trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.to_canonical().is_loopback())
    });
    let ws = crate::config::catalog_protocols::websocket(upstream_protocol);
    if !(if ws {
        url.scheme() == "wss" || url.scheme() == "ws" && loopback
    } else {
        url.scheme() == "https" || url.scheme() == "http" && loopback
    }) {
        return Err(fail(
            "BYOK requires HTTPS upstreams (HTTP is only allowed on loopback)",
        ));
    }
    for actual in upstream.upstream_urls(url.clone(), model)? {
        if actual.origin() != url.origin() {
            return Err(fail(
                "BYOK adapter URLs must preserve the configured origin",
            ));
        }
    }
    Ok(url)
}

pub(crate) fn price_origin(text: &str) -> Result<String> {
    let url =
        reqwest::Url::parse(text).map_err(|_| Error::Config("invalid BYOK price origin".into()))?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(Error::Config(
            "BYOK price origin must be an absolute origin without credentials, path or query"
                .into(),
        ));
    }
    Ok(url.origin().ascii_serialization())
}

pub(crate) fn validate_input_only_price(price: &Pricing) -> Result<()> {
    let invalid = || {
        Error::Config(
            "input-only operation price requires a flat input rate and zero output rate".into(),
        )
    };
    if price.context_tiers.is_some()
        || price.media_tiers.is_some()
        || price.cached_input_per_million.is_some()
        || price.cache_creation_per_million.is_some()
        || price.cache_writes.is_some()
    {
        return Err(invalid());
    }
    let sample = crate::billing::BillingRecord {
        input_tokens: Some(0),
        output_tokens: Some(1),
        ..Default::default()
    };
    if price.estimate(&sample)?.as_deref() != Some("0") {
        return Err(invalid());
    }
    Ok(())
}

type OriginPrices = HashMap<String, Arc<Pricing>>;
pub(crate) struct PreparedByok {
    header: HeaderName,
    prices: HashMap<String, HashMap<String, OriginPrices>>,
    // None records explicit static-only models so they do not fall through to
    // a wildcard's provider when request hooks subsequently rewrite a model.
    origins: HashMap<String, HashMap<String, Option<String>>>,
}
impl PreparedByok {
    pub(crate) fn new(config: &ByokConfig, gateway: &Config) -> Self {
        let mut prices: HashMap<String, HashMap<String, OriginPrices>> = HashMap::new();
        for p in &config.prices {
            prices
                .entry(p.protocol.clone())
                .or_default()
                .entry(p.model.clone())
                .or_default()
                .insert(
                    p.origin
                        .as_deref()
                        .map(price_origin)
                        .transpose()
                        .expect("validated origin")
                        .unwrap_or_default(),
                    Arc::new(p.pricing.clone()),
                );
        }
        let mut origins: HashMap<String, HashMap<String, Option<String>>> = HashMap::new();
        for route in gateway.routes.iter().filter(|r| r.byok) {
            origins.entry(route.path.clone()).or_default().insert(
                "*".into(),
                Some(
                    reqwest::Url::parse(&route.upstream_url)
                        .expect("validated URL")
                        .origin()
                        .ascii_serialization(),
                ),
            );
        }
        for rule in &gateway.routing.models {
            let origin = rule
                .deployments
                .iter()
                .find_map(|id| {
                    gateway
                        .routing
                        .deployments
                        .iter()
                        .find(|d| &d.id == id && d.byok)
                })
                .map(|d| {
                    reqwest::Url::parse(&d.url)
                        .expect("validated URL")
                        .origin()
                        .ascii_serialization()
                });
            origins
                .entry(rule.path.clone())
                .or_default()
                .insert(rule.model.clone(), origin);
        }
        Self {
            header: HeaderName::from_bytes(config.header.as_bytes())
                .expect("validated BYOK header"),
            prices,
            origins,
        }
    }
    pub(crate) fn price(
        &self,
        protocol: &str,
        model: &str,
        url: &reqwest::Url,
    ) -> Option<Arc<Pricing>> {
        let prices = self.prices.get(protocol)?.get(model)?;
        prices
            .get(&url.origin().ascii_serialization())
            .or_else(|| prices.get(""))
            .cloned()
    }
    pub(crate) fn bind_request(
        &self,
        credential: &mut Credential,
        path: &str,
        model: &str,
    ) -> Result<()> {
        if let Some(models) = self.origins.get(path)
            && let Some(Some(origin)) = models.get(model).or_else(|| models.get("*"))
        {
            credential.bind(origin)?;
        }
        Ok(())
    }
    pub(crate) fn credential(&self, headers: &HeaderMap) -> Result<Credential> {
        let invalid = || Error::Policy {
            status: http::StatusCode::UNAUTHORIZED,
            reason: "invalid_byok_key",
            retry_after: None,
        };
        let mut values = headers.get_all(&self.header).iter();
        let supplied = values
            .next()
            .ok_or_else(invalid)?
            .to_str()
            .map_err(|_| invalid())?;
        if values.next().is_some() {
            return Err(invalid());
        }
        let key = if self.header == http::header::AUTHORIZATION {
            supplied.strip_prefix("Bearer ").ok_or_else(invalid)?
        } else {
            supplied
        };
        if key.is_empty()
            || key.len() > 4096
            || !key.bytes().all(|b| b.is_ascii_graphic() && b != b',')
        {
            return Err(invalid());
        }
        let mut key = HeaderValue::from_str(key).map_err(|_| invalid())?;
        key.set_sensitive(true);
        let mut values = headers.get_all("x-restai-upstream-origin").iter();
        let origin = values
            .next()
            .map(|v| {
                v.to_str()
                    .ok()
                    .filter(|s| s.len() <= 2048)
                    .and_then(|s| price_origin(s).ok())
                    .ok_or_else(Credential::origin_error)
            })
            .transpose()?;
        if values.next().is_some() {
            return Err(Credential::origin_error());
        }
        Ok(Credential { key, origin })
    }
    /// Mixed-channel paths: a missing header routes to static channels, while a
    /// present-but-malformed one still fails closed.
    pub(crate) fn optional_credential(&self, headers: &HeaderMap) -> Result<Option<Credential>> {
        if headers.get(&self.header).is_none() {
            return Ok(None);
        }
        self.credential(headers).map(Some)
    }
}
/// No Debug/Serialize/Clone: raw secrets stay in their request lifecycle only.
pub(crate) struct Credential {
    key: HeaderValue,
    origin: Option<String>,
}
impl Credential {
    pub(crate) fn key(&self) -> &str {
        self.key.to_str().expect("validated BYOK key")
    }
    fn bind(&mut self, origin: &str) -> Result<()> {
        if self.origin.as_deref().is_some_and(|bound| bound != origin) {
            return Err(Self::origin_error());
        }
        self.origin = Some(origin.into());
        Ok(())
    }
    pub(crate) fn authorize(&self, url: &reqwest::Url) -> Result<()> {
        if self.origin.as_deref() == Some(url.origin().ascii_serialization().as_str()) {
            Ok(())
        } else {
            Err(Self::origin_error())
        }
    }
    fn origin_error() -> Error {
        Error::Policy {
            status: http::StatusCode::FORBIDDEN,
            reason: "byok_origin_mismatch",
            retry_after: None,
        }
    }
}
