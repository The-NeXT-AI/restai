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
    /// Entry routes that require a caller-supplied provider key; no static fallback.
    pub routes: Vec<String>,
    /// Authorization: Bearer by default. Other supported headers carry a raw key.
    pub header: String,
    /// Display estimates keyed by actual upstream protocol and model, not client aliases.
    pub prices: Vec<ByokPrice>,
}
impl Default for ByokConfig {
    fn default() -> Self {
        Self {
            routes: Vec::new(),
            header: "authorization".into(),
            prices: Vec::new(),
        }
    }
}
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ByokPrice {
    pub protocol: String,
    pub model: String,
    pub pricing: Pricing,
}
impl ByokConfig {
    pub(crate) fn includes(&self, path: &str) -> bool {
        self.routes.iter().any(|p| p == path)
    }
    pub(crate) fn validate(&self, config: &Config, registry: &Registry) -> Result<()> {
        let fail = |message: &str| Error::Config(message.into());
        if self.routes.is_empty() || self.routes.len() > 1024 || self.prices.len() > 4096 {
            return Err(fail("invalid BYOK route/price capacity"));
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
        if config.portal.is_some()
            || config
                .access
                .as_ref()
                .is_some_and(|a| a.accounting.is_some())
        {
            return Err(fail(
                "BYOK cost observation cannot be combined with prepaid accounting",
            ));
        }
        if !config.observability.enabled || !config.observability.usage {
            return Err(fail(
                "BYOK requires observability.enabled and observability.usage",
            ));
        }
        let mut paths = HashSet::new();
        for path in &self.routes {
            let route = config
                .routes
                .iter()
                .find(|r| &r.path == path)
                .ok_or_else(|| fail("BYOK references an unknown entry route"))?;
            if !paths.insert(path) || route.api_key_env.is_some() {
                return Err(fail(
                    "BYOK routes must be unique and cannot have static provider credentials",
                ));
            }
            if registry
                .adapter(&route.client_protocol)?
                .operation()
                .is_some()
                || registry
                    .adapter(&route.upstream_protocol)?
                    .operation()
                    .is_some()
                || !registry
                    .adapter(&route.upstream_protocol)?
                    .metering_capabilities()
                    .trusted_usage
            {
                return Err(fail("BYOK requires an upstream with trusted token usage"));
            }
            let url = reqwest::Url::parse(&route.upstream_url)
                .map_err(|_| fail("invalid BYOK upstream URL"))?;
            let loopback = url.host_str().is_some_and(|host| {
                host == "localhost"
                    || host
                        .trim_matches(['[', ']'])
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(|ip| ip.to_canonical().is_loopback())
            });
            if url.scheme() != "https" && !(url.scheme() == "http" && loopback) {
                return Err(fail(
                    "BYOK requires HTTPS upstreams (HTTP is only allowed on loopback)",
                ));
            }
            let origin = url.origin();
            // A caller authorizes one provider origin, not arbitrary failover targets.
            for rule in config.routing.models.iter().filter(|r| r.path == *path) {
                for id in &rule.deployments {
                    let deployment = config
                        .routing
                        .deployments
                        .iter()
                        .find(|d| d.id == *id)
                        .ok_or_else(|| fail("unknown BYOK deployment"))?;
                    let target = reqwest::Url::parse(&deployment.url)
                        .map_err(|_| fail("invalid BYOK deployment URL"))?;
                    if deployment.api_key_env.is_some()
                        || deployment.protocol != route.upstream_protocol
                        || target.origin() != origin
                    {
                        return Err(fail(
                            "BYOK deployments must use the same upstream protocol/origin and no static key",
                        ));
                    }
                }
            }
        }
        let mut prices = HashSet::new();
        for price in &self.prices {
            if price.model.is_empty()
                || price.model.len() > 256
                || !prices.insert((&price.protocol, &price.model))
            {
                return Err(fail("invalid/duplicate BYOK model price"));
            }
            if !registry
                .adapter(&price.protocol)?
                .metering_capabilities()
                .trusted_usage
            {
                return Err(fail("BYOK price protocol lacks trusted usage"));
            }
            price.pricing.validate()?;
        }
        Ok(())
    }
}

pub(crate) struct PreparedByok {
    header: HeaderName,
    prices: HashMap<String, HashMap<String, Arc<Pricing>>>,
}
impl PreparedByok {
    pub(crate) fn new(config: &ByokConfig) -> Self {
        let mut prices: HashMap<String, HashMap<String, Arc<Pricing>>> = HashMap::new();
        for p in &config.prices {
            prices
                .entry(p.protocol.clone())
                .or_default()
                .insert(p.model.clone(), Arc::new(p.pricing.clone()));
        }
        Self {
            header: HeaderName::from_bytes(config.header.as_bytes())
                .expect("validated BYOK header"),
            prices,
        }
    }
    pub(crate) fn price(&self, protocol: &str, model: &str) -> Option<Arc<Pricing>> {
        self.prices.get(protocol)?.get(model).cloned()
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
        Ok(Credential(key))
    }
}
/// No Debug/Serialize/Clone: raw secrets stay in their request lifecycle only.
pub(crate) struct Credential(HeaderValue);
impl Credential {
    pub(crate) fn key(&self) -> &str {
        self.0.to_str().expect("validated BYOK key")
    }
}
