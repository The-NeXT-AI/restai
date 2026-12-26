//! Provider/model catalog pushed by the portal and merged into `portal_models`
//! entries. Channel credentials arrive as catalog-borne secrets parked under
//! synthetic references (`Config::portal_secrets`); TOML channels keep their
//! env-var NAME references untouched.
use crate::{Error, Result, config::Config, routing::ModelRoute};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};

/// Pre-merge placeholder: portal_models entries keep the strict route schema
/// valid before the first catalog sync. A nonempty catalog replaces it;
/// otherwise requests cannot reach a catalog provider.
pub(crate) const PENDING_UPSTREAM_URL: &str = "http://127.0.0.1:9/restai-portal-models-pending";

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Catalog {
    /// Deterministic content hash; unchanged catalogs never swap a generation.
    pub version: String,
    pub providers: Vec<CatalogProvider>,
    pub models: Vec<CatalogModel>,
    pub control: Option<crate::portal::control::ControlSnapshot>,
}
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogProvider {
    /// Gateway provider name and public model prefix.
    pub code: String,
    /// Legacy snapshots only; current models own their inference adapter.
    #[serde(default)]
    pub protocol: String,
    pub base_url: String,
    /// Static upstream credential pushed by the portal; null for BYOK
    /// providers. Never logged: it parks under a synthetic reference in the
    /// secret snapshot.
    pub api_key: Option<String>,
    pub key_pool: Option<super::ChannelKeys>,
    #[serde(default)]
    pub unavailable: bool,
    #[serde(default)]
    pub report_channel: bool,
    /// Caller-supplied key channels: no static credential, no portal billing.
    pub byok: bool,
}
/// Client protocols a catalog model may be published under. The gateway
/// converts only audited client/upstream pairs within the matching transport
/// and operation family; incompatible entries are never attached.
pub(crate) const CATALOG_CLIENT_PROTOCOLS: &[&str] = super::catalog_protocols::CLIENTS;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogModel {
    /// Public ID is bound to its provider/model unless an explicit alias is supplied.
    #[serde(default)]
    pub public_alias: bool,
    pub id: String,
    pub provider: String,
    pub upstream_model: String,
    #[serde(default)]
    pub upstream_protocol: Option<String>,
    #[serde(default)]
    pub request_path: Option<String>,
    /// Client-protocol allowlist: the model attaches only to `portal_models`
    /// entries whose `client_protocol` is listed; the gateway converts between
    /// the client and upstream wire protocols as needed. Absent on older
    /// portals: attach to every local `portal_models` entry.
    #[serde(default)]
    pub client_protocols: Vec<String>,
    /// Absent on older portals: preserve default single-channel routing.
    pub routing: Option<CatalogRouting>,
    pub retry: Option<super::inference_retry::RetryOverride>,
}

/// A public model's scheduling policy, applied to every local portal_models entry.
/// Channel metering remains anchored to `model`, not the selected supplier model.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogRouting {
    pub strategy: String,
    #[serde(default)]
    pub sticky: bool,
    #[serde(default)]
    pub migrate_on: Vec<String>,
    pub upstreams: Vec<CatalogUpstream>,
    /// Explicit model IDs, ordered from primary to last resort.
    #[serde(default)]
    pub tiers: Vec<CatalogTier>,
}
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogTier {
    pub members: Vec<String>,
    pub balance: String,
}
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogUpstream {
    pub model: String,
    pub weight: u32,
    pub max_inflight: Option<usize>,
    pub failure_threshold: Option<u32>,
    pub cooldown_ms: Option<u64>,
}

fn invalid(message: impl Into<String>) -> Error {
    Error::Config(message.into())
}

impl Catalog {
    /// Fail-closed wire validation before any merge.
    pub fn validate(&self) -> Result<()> {
        if self.version.len() < 8 || self.version.len() > 64 {
            return Err(invalid("invalid catalog version"));
        }
        if self.providers.len() > 256 || self.models.len() > 4096 {
            return Err(invalid("catalog capacity exceeded"));
        }
        let mut codes = HashSet::new();
        for provider in &self.providers {
            if provider.code.is_empty()
                || provider.code.len() > 128
                || !provider
                    .code
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
                || !codes.insert(provider.code.as_str())
            {
                return Err(invalid("invalid/duplicate catalog provider code"));
            }
            if (!provider.protocol.is_empty()
                && !super::catalog_protocols::UPSTREAMS.contains(&provider.protocol.as_str()))
                || provider.base_url.is_empty()
                || provider.base_url.len() > 2048
                || provider.api_key.as_ref().is_some_and(|k| {
                    k.is_empty()
                        || k.len() > 4096
                        || !k.bytes().all(|b| b.is_ascii_graphic())
                        || k.contains(',')
                })
                || (provider.byok && provider.api_key.is_some())
                || (provider.key_pool.is_some() && (provider.api_key.is_some() || provider.byok))
            {
                return Err(invalid("invalid catalog provider channel"));
            }
            let url = reqwest::Url::parse(&provider.base_url)
                .map_err(|_| invalid("invalid catalog provider URL"))?;
            let loopback = url.host_str().is_some_and(|h| {
                h == "localhost"
                    || h.trim_matches(['[', ']'])
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(|ip| ip.to_canonical().is_loopback())
            });
            let ws = super::catalog_protocols::websocket(&provider.protocol);
            let secure = if ws { "wss" } else { "https" };
            let insecure = if ws { "ws" } else { "http" };
            if (url.scheme() != secure && !(loopback && url.scheme() == insecure))
                || (ws && (url.query().is_some() || provider.base_url.contains("{model}")))
                || !url.username().is_empty()
                || url.password().is_some()
                || url.fragment().is_some()
                || url.host_str().is_none()
            {
                return Err(invalid(
                    "catalog provider URL must be absolute, without credentials or fragment",
                ));
            }
        }
        let mut ids = HashSet::new();
        for model in &self.models {
            let composed = format!("{}/{}", model.provider, model.upstream_model);
            if model.id.is_empty()
                || model.id.len() > 256
                || model.upstream_model.is_empty()
                || model.upstream_model.len() > 256
                || (!model.public_alias && model.id != composed)
                || (model.public_alias
                    && (model.id == "*"
                        || !model.id.bytes().all(|b| b.is_ascii_graphic())
                        || model.upstream_model.chars().any(char::is_control)))
                || !ids.insert(model.id.as_str())
            {
                return Err(invalid("invalid/duplicate catalog model id"));
            }
            if !codes.contains(model.provider.as_str()) {
                return Err(invalid("catalog model references unknown provider"));
            }
            self.model_channel(model)?;
            let mut clients = HashSet::new();
            for protocol in &model.client_protocols {
                if !CATALOG_CLIENT_PROTOCOLS.contains(&protocol.as_str())
                    || !clients.insert(protocol.as_str())
                {
                    return Err(invalid("invalid/duplicate catalog client protocol"));
                }
            }
            if model.client_protocols.len() > CATALOG_CLIENT_PROTOCOLS.len() {
                return Err(invalid("catalog client protocol capacity exceeded"));
            }
        }
        let models: HashMap<_, _> = self.models.iter().map(|m| (m.id.as_str(), m)).collect();
        let providers: HashMap<_, _> = self
            .providers
            .iter()
            .map(|p| (p.code.as_str(), p))
            .collect();
        for anchor in &self.models {
            let Some(route) = &anchor.routing else {
                continue;
            };
            if !matches!(
                route.strategy.as_str(),
                "weighted" | "least_inflight" | "priority" | "restai.tiered_v1"
            ) || route.upstreams.is_empty()
                || route.upstreams.len() > 16
                || route.migrate_on.len() > 2
                || route
                    .migrate_on
                    .iter()
                    .any(|s| !matches!(s.as_str(), "circuit_open" | "deployment_invalid"))
                || route.migrate_on.iter().collect::<HashSet<_>>().len() != route.migrate_on.len()
            {
                return Err(invalid("invalid/duplicate catalog route"));
            }
            let anchor_provider = providers[anchor.provider.as_str()];
            if route.strategy == "restai.tiered_v1" {
                let mut members = HashSet::new();
                if anchor_provider.byok
                    || route.sticky
                    || !route.migrate_on.is_empty()
                    || !(1..=8).contains(&route.tiers.len())
                    || route.tiers.iter().any(|tier| {
                        tier.members.is_empty()
                            || !matches!(tier.balance.as_str(), "weighted" | "least_inflight")
                            || tier.members.iter().any(|id| !members.insert(id))
                    })
                    || members.len() != route.upstreams.len()
                    || route.upstreams.iter().any(|u| !members.contains(&u.model))
                {
                    return Err(invalid("invalid tiered catalog routing"));
                }
            } else if !route.tiers.is_empty() {
                return Err(invalid("catalog tiers require restai.tiered_v1"));
            }
            let mut upstreams = HashSet::new();
            let mut byok_origin = None;
            for upstream in &route.upstreams {
                let model = models
                    .get(upstream.model.as_str())
                    .ok_or_else(|| invalid("catalog route references unknown upstream model"))?;
                let provider = providers[model.provider.as_str()];
                if !upstreams.insert(upstream.model.as_str())
                    || !(1..=1000).contains(&upstream.weight)
                    || upstream
                        .max_inflight
                        .is_some_and(|v| !(1..=65535).contains(&v))
                    || upstream
                        .failure_threshold
                        .is_some_and(|v| !(1..=1000).contains(&v))
                    || upstream
                        .cooldown_ms
                        .is_some_and(|v| !(1..=3_600_000).contains(&v))
                    || provider.byok != anchor_provider.byok
                {
                    return Err(invalid(
                        "invalid catalog route upstream or mixed billing modes",
                    ));
                }
                if provider.byok {
                    let (_, endpoint) = self.model_channel(model)?;
                    let origin = reqwest::Url::parse(&endpoint)
                        .expect("validated URL")
                        .origin();
                    if byok_origin.as_ref().is_some_and(|old| old != &origin) {
                        return Err(invalid(
                            "catalog BYOK route must use a single upstream origin",
                        ));
                    }
                    byok_origin = Some(origin);
                }
            }
        }
        if let Some(control) = &self.control {
            control.validate(self)?;
        }
        Ok(())
    }

    /// A provider owns a trusted origin/credential; a model owns path and wire
    /// protocol. Legacy snapshots retain their provider-owned endpoint.
    fn model_channel(&self, model: &CatalogModel) -> Result<(String, String)> {
        let provider = self
            .providers
            .iter()
            .find(|p| p.code == model.provider)
            .ok_or_else(|| invalid("catalog model references unknown provider"))?;
        let (protocol, endpoint) = match (&model.upstream_protocol, &model.request_path) {
            (None, None) if !provider.protocol.is_empty() => {
                (provider.protocol.clone(), provider.base_url.clone())
            }
            (Some(protocol), Some(path)) => {
                if !super::catalog_protocols::UPSTREAMS.contains(&protocol.as_str())
                    || !safe_model_path(path)
                {
                    return Err(invalid("invalid model upstream protocol/path"));
                }
                let base = reqwest::Url::parse(&provider.base_url)
                    .map_err(|_| invalid("invalid catalog provider URL"))?;
                let mut url = base.join(path).map_err(|_| invalid("invalid model path"))?;
                if url.host_str() != base.host_str()
                    || url.port_or_known_default() != base.port_or_known_default()
                {
                    return Err(invalid("model path cannot change provider origin"));
                }
                let ws = super::catalog_protocols::websocket(protocol);
                let secure = matches!(base.scheme(), "https" | "wss");
                url.set_scheme(match (ws, secure) {
                    (true, true) => "wss",
                    (true, false) => "ws",
                    (false, true) => "https",
                    (false, false) => "http",
                })
                .map_err(|_| invalid("invalid model transport"))?;
                let endpoint = url
                    .as_str()
                    .replace("%7Bmodel%7D", "{model}")
                    .replace("%7bmodel%7d", "{model}");
                if ws && (url.query().is_some() || endpoint.contains("{model}")) {
                    return Err(invalid("WS model endpoint must be fixed"));
                }
                (protocol.clone(), endpoint)
            }
            _ => {
                return Err(invalid(
                    "model requires both upstream_protocol and request_path",
                ));
            }
        };
        if !provider.byok
            && (protocol.starts_with("mj-")
                || matches!(
                    protocol.as_str(),
                    "openai-response-compact" | "deepseek-search" | "deepseek-fetch"
                ))
        {
            return Err(invalid(
                "compact, proxy tasks and web tools require a BYOK provider",
            ));
        }
        template_endpoint(&endpoint, &protocol)?;
        Ok((protocol, endpoint))
    }
}

fn safe_model_path(path: &str) -> bool {
    if !path.starts_with('/') || path.starts_with("//") || path.len() > 2048 {
        return false;
    }
    let mut decoded = Vec::with_capacity(path.len());
    let mut input = path.bytes();
    while let Some(byte) = input.next() {
        if byte == b'%' {
            let Some(a) = input.next().and_then(|b| (b as char).to_digit(16)) else {
                return false;
            };
            let Some(b) = input.next().and_then(|b| (b as char).to_digit(16)) else {
                return false;
            };
            decoded.push((a * 16 + b) as u8);
        } else {
            decoded.push(byte);
        }
    }
    !decoded.starts_with(b"//")
        && std::str::from_utf8(&decoded).is_ok()
        && !decoded
            .iter()
            .any(|b| *b <= b' ' || matches!(b, b'\\' | b'#' | 127))
        && path.matches("{model}").count() <= 1
        && !path
            .split_once('?')
            .is_some_and(|(_, query)| query.contains("{model}"))
        && !path.to_ascii_lowercase().contains("%7bmodel%7d")
}

impl Config {
    /// Whether any route awaits a catalog merge.
    pub fn wants_portal_catalog(&self) -> bool {
        self.routes.iter().any(|route| route.portal_models)
    }

    /// Merge the portal catalog into a FRESH (unmerged) config: every
    /// `portal_models` entry receives a model route per catalog model, one
    /// deployment per provider/model unless overridden by model routing.
    /// BYOK providers mark their channels. An empty catalog keeps placeholders. Must be applied
    /// to the raw TOML config only — never twice.
    pub fn apply_portal_catalog(&mut self, catalog: &Catalog) -> Result<()> {
        // Publish all-or-nothing even for callers that inspect a failed merge.
        let mut next = self.clone();
        next.merge_portal_catalog(catalog)?;
        *self = next;
        Ok(())
    }

    fn merge_portal_catalog(&mut self, catalog: &Catalog) -> Result<()> {
        catalog.validate()?;
        if self.portal_catalog_applied {
            return Err(invalid("catalog must be applied to a fresh configuration"));
        }
        if !self.wants_portal_catalog() {
            if catalog.control.is_some() {
                return Err(invalid(
                    "control snapshots require a locally opted-in portal_models entry",
                ));
            }
            return Ok(());
        }
        if self.portal.is_none() {
            return Err(invalid("portal_models entries require a [portal] section"));
        }
        if let Some(control) = &catalog.control {
            let portal = self.portal.as_ref().expect("portal checked");
            if control.environment != portal.environment
                || control.node_group != portal.node_group
                || control.node_id != portal.node_id
            {
                return Err(invalid("control snapshot does not match this node scope"));
            }
            control.apply_request_limits(self);
        }
        // Generated deployment ids must not collide with explicit TOML ones.
        for model in &catalog.models {
            let id = catalog_deployment_id(&model.id);
            if self.routing.deployments.iter().any(|d| d.id == id) {
                return Err(invalid(
                    "catalog deployment id conflicts with explicit deployment",
                ));
            }
        }
        // Catalog-borne credentials park under per-provider synthetic
        // references; deployments and entry routes keep the api_key_env
        // plumbing while the values resolve from portal_secrets, never the
        // process environment.
        let mut portal_secrets = std::mem::take(&mut self.portal_secrets.0);
        let mut credential_refs: HashMap<&str, Option<String>> = HashMap::new();
        for provider in &catalog.providers {
            let reference = match provider
                .api_key
                .as_deref()
                .or_else(|| provider.key_pool.as_ref()?.values().next())
            {
                None => None,
                Some(key) => {
                    let reference = portal_credential_reference(&provider.code);
                    if portal_secrets
                        .insert(reference.clone(), key.to_owned())
                        .is_some()
                    {
                        return Err(invalid("duplicate catalog provider credential"));
                    }
                    Some(reference)
                }
            };
            credential_refs.insert(provider.code.as_str(), reference);
        }
        self.portal_secrets.0 = portal_secrets;
        let channel = |model: &CatalogModel| -> Result<(String, Option<String>)> {
            let (protocol, endpoint) = catalog.model_channel(model)?;
            template_endpoint(&endpoint, &protocol)
                .map(|base| base.replace("{model}", &percent_encode(&model.upstream_model)))
                .map(|url| {
                    let upstream = (protocol != "gemini").then(|| model.upstream_model.clone());
                    (url, upstream)
                })
        };
        let mut deployments: Vec<crate::routing::DeploymentConfig> = Vec::new();
        let mut rules: Vec<ModelRoute> = Vec::new();
        let mut quotas = Vec::new();
        let mut providers = HashSet::new();
        for model in &catalog.models {
            let provider = catalog
                .providers
                .iter()
                .find(|p| p.code == model.provider)
                .expect("validated provider");
            let quota = catalog_id("portal.provider.", &provider.code);
            if providers.insert(provider.code.as_str()) {
                if self.routing.quotas.iter().any(|q| q.id == quota) {
                    return Err(invalid(
                        "catalog provider quota conflicts with explicit quota",
                    ));
                }
                quotas.push(crate::routing::QuotaConfig {
                    id: quota.clone(),
                    max_inflight: 256,
                    rate: None,
                    tokens_per_minute: None,
                });
            }
            {
                let (url, upstream) = channel(model)?;
                if let Some(policy) = catalog.control_channel(&model.id, &model.id) {
                    self.portal_channels
                        .insert(catalog_deployment_id(&model.id), policy);
                }
                deployments.push(serde_json::from_value(serde_json::json!({
                    "id": catalog_deployment_id(&model.id),
                    "protocol": catalog.model_channel(model)?.0,
                    "url": url,
                    "model": upstream,
                    "api_key_env": credential_refs.get(provider.code.as_str()).and_then(|r| r.clone()),
                    "metering_model": model.id,
                    "byok": provider.byok,
                    "quota": quota,
                }))?);
            }
            for route in &self.routes {
                if !route.portal_models {
                    continue;
                }
                if route.client_protocol == "openai-live" && !provider.byok {
                    continue;
                }
                // An explicit client-protocol allowlist opts the model into
                // matching entry points only; absent lists (older portals)
                // keep attaching to every local portal_models entry.
                let exposed = model.client_protocols.is_empty()
                    || model
                        .client_protocols
                        .iter()
                        .any(|protocol| protocol == &route.client_protocol);
                if exposed
                    && super::catalog_protocols::compatible(
                        &route.client_protocol,
                        &catalog.model_channel(model)?.0,
                    )
                {
                    rules.push(ModelRoute {
                        path: route.path.clone(),
                        model: model.id.clone(),
                        deployments: vec![catalog_deployment_id(&model.id)],
                        retry: model.retry,
                        strategy: "weighted".into(),
                    });
                }
            }
        }
        let mut policies = self.apply_catalog_routes(catalog, &mut deployments, &mut rules)?;
        if let Some(control) = &catalog.control {
            rules.retain(|rule| {
                self.routes
                    .iter()
                    .find(|r| r.path == rule.path)
                    .is_some_and(|r| control.permits(&rule.model, &r.client_protocol))
            });
            for rule in &mut rules {
                let client = &self
                    .routes
                    .iter()
                    .find(|r| r.path == rule.path)
                    .expect("entry")
                    .client_protocol;
                rule.deployments.retain(|id| {
                    self.portal_channels
                        .get(id)
                        .is_none_or(|ch| control.permits(&ch.model, client))
                });
            }
            rules.retain(|r| !r.deployments.is_empty());
        }
        // Expand only after control filtering. Per-entry policies keep their
        // exact partition even when two endpoints expose different channels.
        let tiered: HashMap<_, _> = catalog
            .models
            .iter()
            .filter_map(|m| {
                m.routing
                    .as_ref()
                    .filter(|r| !r.tiers.is_empty())
                    .map(|r| (m.id.as_str(), r))
            })
            .collect();
        for rule in &mut rules {
            let Some(strategy) = tiered.get(rule.model.as_str()) else {
                continue;
            };
            let name = catalog_id("portal.tier.", &format!("{}\0{}", rule.path, rule.model));
            if self.routing.policies.iter().any(|p| p.name == name) {
                return Err(invalid(
                    "catalog tier policy name conflicts with explicit policy",
                ));
            }
            let tiers: Vec<_> = strategy
                .tiers
                .iter()
                .filter_map(|tier| {
                    let members: Vec<_> = tier
                        .members
                        .iter()
                        .map(|id| catalog_id("portal.route.", &format!("{}\0{}", rule.model, id)))
                        .filter(|id| rule.deployments.contains(id))
                        .collect();
                    (!members.is_empty())
                        .then(|| serde_json::json!({"members":members,"balance":tier.balance}))
                })
                .collect();
            policies.push(crate::routing::RoutingPolicyConfig {
                name: name.clone(),
                selector: strategy.strategy.clone(),
                options: serde_json::json!({"tiers":tiers}),
                binding: None,
                migrate_on: Vec::new(),
            });
            rule.strategy = name;
        }
        let used: HashSet<_> = rules.iter().flat_map(|r| r.deployments.iter()).collect();
        deployments.retain(|d| used.contains(&d.id));
        self.portal_channels.retain(|id, _| used.contains(id));
        if self
            .routing
            .deployments
            .len()
            .saturating_add(deployments.len())
            > 4096
            || self.routing.models.len().saturating_add(rules.len()) > 65536
            || self.routing.quotas.len().saturating_add(quotas.len()) > 4096
            || self.routing.policies.len().saturating_add(policies.len()) > 4096
        {
            return Err(invalid("routing table capacity exceeded by catalog"));
        }
        if catalog.models.is_empty() {
            // No catalog models yet: keep the placeholder entries (engine
            // generations need at least one route). The placeholder dials a
            // reserved loopback port, so requests fail closed until the
            // catalog swap brings real channels.
            self.portal_catalog_applied = true;
            return Ok(());
        }
        let mut routes = Vec::new();
        for mut route in self.routes.drain(..) {
            if !route.portal_models {
                routes.push(route);
                continue;
            }
            if let Some(first) = rules
                .iter()
                .find(|r| r.path == route.path)
                .and_then(|r| r.deployments.first())
                .and_then(|id| deployments.iter().find(|d| &d.id == id))
            {
                route.upstream_protocol = first.protocol.clone();
                route.upstream_url = first.url.clone();
                route.upstream_model = first.model.clone();
                route.api_key_env = first.api_key_env.clone();
            }
            // BYOK lives on the deployment channel, never on a model-routed
            // entry (validation rejects entry-level byok for routed paths).
            routes.push(route);
        }
        self.routes = routes;
        if let Some(federation) = &mut self.federation {
            let by_quota: HashMap<_, _> = catalog
                .providers
                .iter()
                .map(|provider| {
                    (
                        catalog_id("portal.provider.", &provider.code),
                        &provider.code,
                    )
                })
                .collect();
            let mapping = &mut std::sync::Arc::make_mut(federation).deployment_providers;
            for deployment in &deployments {
                if let Some(provider) = deployment.quota.as_ref().and_then(|id| by_quota.get(id)) {
                    mapping.insert(deployment.id.clone(), (*provider).clone());
                }
            }
        }
        self.routing.quotas.extend(quotas);
        self.routing.deployments.extend(deployments);
        self.routing.models.extend(rules);
        self.routing.policies.extend(policies);
        self.portal_catalog_applied = true;
        Ok(())
    }

    fn apply_catalog_routes(
        &mut self,
        catalog: &Catalog,
        deployments: &mut Vec<crate::routing::DeploymentConfig>,
        rules: &mut [ModelRoute],
    ) -> Result<Vec<crate::routing::RoutingPolicyConfig>> {
        let templates: HashMap<_, _> = deployments
            .iter()
            .map(|d| (d.id.clone(), d.clone()))
            .collect();
        let mut ids: HashSet<_> = self
            .routing
            .deployments
            .iter()
            .map(|d| d.id.clone())
            .chain(deployments.iter().map(|d| d.id.clone()))
            .collect();
        let mut policies = Vec::new();
        for model in &catalog.models {
            let Some(route) = &model.routing else {
                continue;
            };
            let strategy = if route.sticky {
                if self.routing.binding.is_none() {
                    return Err(invalid(
                        "catalog sticky binding requires local routing.binding configuration",
                    ));
                }
                let name = catalog_id("portal.policy.", &model.id);
                if self.routing.policies.iter().any(|p| p.name == name) {
                    return Err(invalid("catalog policy conflicts with explicit policy"));
                }
                policies.push(crate::routing::RoutingPolicyConfig {
                    name: name.clone(),
                    selector: route.strategy.clone(),
                    options: serde_json::json!({}),
                    binding: Some("api_key_model".into()),
                    migrate_on: route.migrate_on.clone(),
                });
                name
            } else {
                route.strategy.clone()
            };
            let mut members = Vec::new();
            for upstream in &route.upstreams {
                let mut deployment = templates[&catalog_deployment_id(&upstream.model)].clone();
                // Per-policy IDs isolate overrides; ordering/weight edits keep sticky identities stable.
                deployment.id = catalog_id(
                    "portal.route.",
                    &format!("{}\0{}", model.id, upstream.model),
                );
                if !ids.insert(deployment.id.clone()) {
                    return Err(invalid(
                        "catalog deployment conflicts with explicit deployment",
                    ));
                }
                if let Some(policy) = catalog.control_channel(&upstream.model, &model.id) {
                    self.portal_channels.insert(deployment.id.clone(), policy);
                }
                deployment.metering_model = Some(model.id.clone());
                deployment.weight = upstream.weight;
                if let Some(v) = upstream.max_inflight {
                    deployment.max_inflight = v;
                }
                if let Some(v) = upstream.failure_threshold {
                    deployment.failure_threshold = v;
                }
                if let Some(v) = upstream.cooldown_ms {
                    deployment.cooldown_ms = v;
                }
                members.push(deployment.id.clone());
                deployments.push(deployment);
            }
            for rule in rules.iter_mut().filter(|r| r.model == model.id) {
                rule.deployments = members.clone();
                rule.strategy = strategy.clone();
            }
        }
        // Replaced defaults must not leave unreferenced BYOK channels behind.
        let used: HashSet<_> = rules.iter().flat_map(|r| r.deployments.iter()).collect();
        deployments.retain(|d| used.contains(&d.id));
        Ok(policies)
    }
}

/// Synthetic secret reference for a catalog-borne credential. Normalization is
/// uppercase with non-alphanumerics folded to `_`, and the FNV-1a digest
/// suffix keeps distinct codes (`a.b` vs `a_b`) from colliding. Values never
/// exist as real environment variables.
fn portal_credential_reference(code: &str) -> String {
    let mut digest: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in code.bytes() {
        digest ^= u64::from(byte);
        digest = digest.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let normalized: String = code
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() {
                b as char
            } else {
                '_'
            }
        })
        .collect::<String>()
        .to_ascii_uppercase();
    format!("PORTAL_PROVIDER_{normalized}_{:08X}", (digest >> 32) as u32)
}

/// `{model}` path templating with the same rules as TOML providers.
fn template_endpoint(base: &str, protocol: &str) -> Result<String> {
    if !base.contains("{model}") {
        if protocol == "gemini" {
            return Err(invalid(
                "gemini catalog providers require {model} in base_url",
            ));
        }
        return Ok(base.to_owned());
    }
    if base.matches("{model}").count() != 1 {
        return Err(invalid("{model} must occur once in the catalog base_url"));
    }
    Ok(base.to_owned())
}
fn catalog_deployment_id(model: &str) -> String {
    catalog_id("portal.", model)
}
fn catalog_id(prefix: &str, identity: &str) -> String {
    // Stable across catalog ordering and short enough even for a 256-byte id.
    let digest = ring::digest::digest(&ring::digest::SHA256, identity.as_bytes());
    let mut id = String::from(prefix);
    for byte in digest.as_ref() {
        use std::fmt::Write;
        let _ = write!(id, "{byte:02x}");
    }
    id
}
fn percent_encode(model: &str) -> String {
    let mut encoded = String::new();
    for byte in model.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(byte as char);
        } else {
            use std::fmt::Write;
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

#[cfg(all(test, feature = "protocol-openai"))]
mod tests {
    use super::*;

    fn config_with_portal_entry() -> Config {
        let text = r#"
            [portal]
            url = "http://127.0.0.1:9"
            service_token_env = "RESTAI_PORTAL_TOKEN"
            [observability]
            enabled = true
            usage = true
            [[routes]]
            path = "/v1/chat/completions"
            client_protocol = "openai"
            portal_models = true
        "#;
        let parsed: toml::Value = toml::from_str(text).unwrap();
        // Config's custom Deserialize runs the shorthand pre-pass internally.
        serde_json::from_value(serde_json::to_value(parsed).unwrap()).unwrap()
    }
    fn catalog() -> Catalog {
        Catalog {
            version: "abc12345".into(),
            control: None,
            providers: vec![CatalogProvider {
                code: "byoklab".into(),
                protocol: "anthropic".into(),
                base_url: "https://api.byoklab.example/v1/messages".into(),
                api_key: None,
                key_pool: None,
                unavailable: false,
                report_channel: false,
                byok: true,
            }],
            models: vec![CatalogModel {
                public_alias: false,
                id: "byoklab/claude-x".into(),
                provider: "byoklab".into(),
                upstream_model: "claude-x".into(),
                upstream_protocol: None,
                request_path: None,
                client_protocols: Vec::new(),
                retry: None,
                routing: None,
            }],
        }
    }

    #[test]
    fn explicit_alias_preserves_the_upstream_and_identity() {
        let mut source = catalog();
        source.models[0].id = "assistant".into();
        assert!(source.validate().is_err());
        source.models[0].public_alias = true;
        let mut config = config_with_portal_entry();
        config.apply_portal_catalog(&source).unwrap();
        assert_eq!(config.routing.models[0].model, "assistant");
        let channel = source.control_channel("assistant", "assistant").unwrap();
        assert_eq!(channel.provider, "byoklab");
        assert!(channel.available());
        source.providers[0].unavailable = true;
        assert!(
            !source
                .control_channel("assistant", "assistant")
                .unwrap()
                .available()
        );
        source.models[0].id = "*".into();
        assert!(source.validate().is_err());
    }

    #[test]
    fn portal_entries_expand_into_model_routes_and_byok_channels() {
        let mut config = config_with_portal_entry();
        config.apply_portal_catalog(&catalog()).unwrap();
        assert!(config.portal_catalog_applied);
        let route = config.routes.iter().find(|r| r.portal_models).unwrap();
        assert_eq!(route.upstream_protocol, "anthropic");
        assert!(
            !route.byok,
            "entry routes never carry byok for routed paths"
        );
        assert_eq!(
            route.upstream_url,
            "https://api.byoklab.example/v1/messages"
        );
        let deployment = config
            .routing
            .deployments
            .iter()
            .find(|d| d.id == catalog_deployment_id("byoklab/claude-x"))
            .unwrap();
        assert!(deployment.byok);
        assert_eq!(deployment.api_key_env, None);
        let rule = config
            .routing
            .models
            .iter()
            .find(|m| m.model == "byoklab/claude-x")
            .unwrap();
        assert_eq!(rule.path, "/v1/chat/completions");
        assert_eq!(
            rule.deployments,
            vec![catalog_deployment_id("byoklab/claude-x")]
        );
    }

    #[cfg(feature = "protocol-openai")]
    #[test]
    fn openai_live_catalog_attaches_only_byok_websocket_channels() {
        let mut raw = config_with_portal_entry();
        let route = &mut raw.routes[0];
        route.path = "/v1/live/sessions".into();
        route.client_protocol = "openai-live".into();
        route.upstream_protocol = "openai-live".into();
        route.upstream_url = super::super::catalog_protocols::pending("openai-live").into();
        let mut source = catalog();
        source.providers[0].protocol = "openai-live".into();
        source.providers[0].base_url = "wss://api.openai.com/v1/live/sessions".into();
        source.models[0].id = "byoklab/gpt-live-1".into();
        source.models[0].upstream_model = "gpt-live-1".into();
        source.models[0].client_protocols = vec!["openai-live".into()];

        let mut byok = raw.clone();
        byok.apply_portal_catalog(&source).unwrap();
        assert_eq!(byok.routing.models[0].model, "byoklab/gpt-live-1");
        assert!(byok.routing.deployments[0].byok);
        assert_eq!(byok.routes[0].upstream_url, source.providers[0].base_url);

        source.providers[0].byok = false;
        source.providers[0].api_key = Some("mock-static-key".into());
        raw.apply_portal_catalog(&source).unwrap();
        assert!(raw.routing.models.is_empty());
        assert!(super::super::catalog_protocols::is_pending(
            &raw.routes[0].upstream_url
        ));
    }

    #[test]
    fn models_of_one_provider_keep_independent_targets_and_stable_ids() {
        for protocol in ["anthropic", "gemini"] {
            let mut source = catalog();
            source.providers[0].protocol = protocol.into();
            if protocol == "gemini" {
                source.providers[0].base_url =
                    "https://api.byoklab.example/v1beta/models/{model}:generateContent".into();
            }
            source.models.push(CatalogModel {
                public_alias: false,
                id: "byoklab/model-b".into(),
                provider: "byoklab".into(),
                upstream_model: "model-b".into(),
                upstream_protocol: None,
                request_path: None,
                client_protocols: Vec::new(),
                retry: None,
                routing: None,
            });
            let mut config = config_with_portal_entry();
            config.apply_portal_catalog(&source).unwrap();
            assert_eq!(config.routing.deployments.len(), 2);
            assert_eq!(config.routing.quotas.len(), 1);
            assert_eq!(
                config.routing.deployments[0].quota,
                config.routing.deployments[1].quota
            );
            for model in &source.models {
                let rule = config
                    .routing
                    .models
                    .iter()
                    .find(|r| r.model == model.id)
                    .unwrap();
                let channel = config
                    .routing
                    .deployments
                    .iter()
                    .find(|d| d.id == rule.deployments[0])
                    .unwrap();
                assert_eq!(channel.metering_model.as_deref(), Some(model.id.as_str()));
                if protocol == "gemini" {
                    assert!(channel.url.contains(&model.upstream_model));
                } else {
                    assert_eq!(
                        channel.model.as_deref(),
                        Some(model.upstream_model.as_str())
                    );
                }
            }
            source.models.reverse();
            let mut reordered = config_with_portal_entry();
            reordered.apply_portal_catalog(&source).unwrap();
            for rule in &config.routing.models {
                assert_eq!(
                    rule.deployments,
                    reordered
                        .routing
                        .models
                        .iter()
                        .find(|r| r.model == rule.model)
                        .unwrap()
                        .deployments
                );
            }
        }
    }

    #[test]
    fn empty_catalog_keeps_placeholder_entries_fail_closed() {
        let mut config = config_with_portal_entry();
        let empty = Catalog {
            version: "boot-unsynced".into(),
            control: None,
            providers: vec![],
            models: vec![],
        };
        config.apply_portal_catalog(&empty).unwrap();
        // Placeholder entries survive (generations need a route) but stay
        // unroutable: no model routing, still pointing at the reserved port.
        assert_eq!(config.routes.len(), 1);
        assert!(config.routing.models.is_empty());
        assert_eq!(config.routes[0].upstream_url, PENDING_UPSTREAM_URL);
    }

    #[test]
    fn catalog_validation_rejects_mismatched_ids_and_byok_key_refs() {
        let mut bad = catalog();
        bad.models[0].id = "other/claude-x".into();
        assert!(bad.validate().is_err());
        let mut bad = catalog();
        bad.providers[0].api_key = Some("BYOKLAB_KEY".into());
        assert!(bad.validate().is_err());
        let mut bad = catalog();
        bad.models[0].provider = "missing".into();
        assert!(bad.validate().is_err());
    }

    #[test]
    fn catalog_validation_rejects_unheader_safe_api_keys() {
        let oversized = "x".repeat(4097);
        for key in ["with space", "with,comma", "", oversized.as_str()] {
            let mut bad = catalog();
            bad.providers[0].byok = false;
            bad.providers[0].api_key = Some(key.into());
            assert!(bad.validate().is_err(), "rejected expected: {key:?}");
        }
    }

    #[test]
    fn catalog_api_key_parks_under_a_synthetic_reference() {
        let mut config = config_with_portal_entry();
        let mut static_key = catalog();
        static_key.providers[0].byok = false;
        static_key.providers[0].api_key = Some("sk-upstream-secret".into());
        config.apply_portal_catalog(&static_key).unwrap();
        let deployment = config
            .routing
            .deployments
            .iter()
            .find(|d| d.id == catalog_deployment_id("byoklab/claude-x"))
            .unwrap();
        let reference = deployment.api_key_env.as_deref().expect("synthetic ref");
        assert!(reference.starts_with("PORTAL_PROVIDER_BYOKLAB_"));
        assert_eq!(
            config.portal_secrets.0.get(reference).map(String::as_str),
            Some("sk-upstream-secret")
        );
        let route = config.routes.iter().find(|r| r.portal_models).unwrap();
        assert_eq!(route.api_key_env.as_deref(), Some(reference));
    }

    #[test]
    fn synthetic_references_never_collide_across_similar_codes() {
        assert_ne!(
            portal_credential_reference("a.b"),
            portal_credential_reference("a_b")
        );
        assert_eq!(
            portal_credential_reference("anthropic"),
            portal_credential_reference("anthropic")
        );
    }

    fn config_with_two_portal_entries() -> Config {
        let text = r#"
            [portal]
            url = "http://127.0.0.1:9"
            service_token_env = "RESTAI_PORTAL_TOKEN"
            [[routes]]
            path = "/v1/chat/completions"
            client_protocol = "openai"
            portal_models = true
            [[routes]]
            path = "/v1/responses"
            client_protocol = "openai-responses"
            portal_models = true
        "#;
        let parsed: toml::Value = toml::from_str(text).unwrap();
        serde_json::from_value(serde_json::to_value(parsed).unwrap()).unwrap()
    }

    #[test]
    fn client_protocol_allowlists_filter_portal_entry_attachment() {
        let mut source = catalog();
        // Cross-protocol pair (openai-responses client, openai upstream) that
        // stays within this module's protocol-openai feature gate.
        source.providers[0].protocol = "openai".into();
        source.providers[0].base_url = "https://api.byoklab.example/v1/chat/completions".into();
        source.providers[0].byok = false;
        source.providers[0].api_key = Some("sk-upstream-secret".into());
        source.models[0].client_protocols = vec!["openai-responses".into()];
        source.models.push(CatalogModel {
            public_alias: false,
            id: "byoklab/claude-y".into(),
            provider: "byoklab".into(),
            upstream_model: "claude-y".into(),
            upstream_protocol: None,
            request_path: None,
            client_protocols: Vec::new(),
            retry: None,
            routing: None,
        });
        let mut config = config_with_two_portal_entries();
        config.apply_portal_catalog(&source).unwrap();
        // Cross-protocol entries (openai-responses client, anthropic upstream)
        // must stay a valid conversion pair after the merge.
        config
            .validate(&crate::plugin::Registry::builtins())
            .unwrap();
        let paths = |model: &str| {
            config
                .routing
                .models
                .iter()
                .filter(|r| r.model == model)
                .map(|r| r.path.as_str())
                .collect::<Vec<_>>()
        };
        // Explicit allowlists opt a model into matching entry points only;
        // absent lists keep the legacy attach-to-all behavior.
        assert_eq!(paths("byoklab/claude-x"), vec!["/v1/responses"]);
        assert_eq!(
            paths("byoklab/claude-y"),
            vec!["/v1/chat/completions", "/v1/responses"]
        );
    }

    #[test]
    #[cfg(feature = "protocol-gemini")]
    fn interactions_catalog_entry_converts_and_obeys_protocol_allowlist() {
        let mut config = config_with_two_portal_entries();
        let mut entry = config.routes[0].clone();
        entry.path = "/v1beta/interactions".into();
        entry.client_protocol = "gemini-interactions".into();
        config.routes.push(entry);
        let mut source = catalog();
        source.providers[0].protocol = "openai".into();
        source.providers[0].base_url = "https://api.byoklab.example/v1/chat/completions".into();
        source.models[0].client_protocols = vec!["gemini-interactions".into()];
        source.providers[0].byok = false;
        config.apply_portal_catalog(&source).unwrap();
        config
            .validate(&crate::plugin::Registry::builtins())
            .unwrap();
        assert_eq!(config.routing.models.len(), 1);
        assert_eq!(config.routing.models[0].path, "/v1beta/interactions");
        assert_eq!(config.routing.models[0].model, "byoklab/claude-x");
        assert_eq!(config.routing.deployments[0].protocol, "openai");
        assert_eq!(
            config.routing.deployments[0].metering_model.as_deref(),
            Some("byoklab/claude-x")
        );
        // Omitting Interactions from an explicit allowlist must not publish it.
        source.models[0].client_protocols = vec!["openai".into()];
        let mut next = config_with_two_portal_entries();
        let mut entry = next.routes[0].clone();
        entry.path = "/v1beta/interactions".into();
        entry.client_protocol = "gemini-interactions".into();
        next.routes.push(entry);
        next.apply_portal_catalog(&source).unwrap();
        assert!(
            next.routing
                .models
                .iter()
                .all(|r| r.path != "/v1beta/interactions")
        );
    }

    #[test]
    fn catalog_transport_schemes_and_ws_endpoints_are_fail_closed() {
        for (protocol, url, accepted) in [
            (
                "openai-images",
                "https://supplier.example/v1/images/generations",
                true,
            ),
            (
                "openai-images",
                "wss://supplier.example/v1/images/generations",
                false,
            ),
            (
                "openai-images",
                "http://supplier.example/v1/images/generations",
                false,
            ),
            (
                "openai-realtime",
                "wss://supplier.example/v1/realtime",
                true,
            ),
            ("openai-realtime", "ws://127.0.0.1:9000/v1/realtime", true),
            ("openai-realtime", "ws://[::1]:9000/v1/realtime", true),
            (
                "openai-realtime",
                "ws://supplier.example/v1/realtime",
                false,
            ),
            (
                "openai-realtime",
                "https://supplier.example/v1/realtime",
                false,
            ),
            (
                "openai-realtime",
                "wss://supplier.example/v1/realtime?model=x",
                false,
            ),
            (
                "openai-realtime",
                "wss://user:secret@supplier.example/v1/realtime",
                false,
            ),
            (
                "openai-realtime",
                "wss://supplier.example/{model}/realtime",
                false,
            ),
            (
                "openai-realtime",
                "wss://supplier.example/v1/realtime#secret",
                false,
            ),
        ] {
            let mut source = catalog();
            source.providers[0].protocol = protocol.into();
            source.providers[0].base_url = url.into();
            assert_eq!(source.validate().is_ok(), accepted, "{protocol}: {url}");
        }
    }

    #[test]
    fn media_and_websocket_catalogs_attach_only_compatible_entries() {
        let text = r#"
            [portal]
            url = "http://127.0.0.1:9"
            service_token_env = "RESTAI_PORTAL_TOKEN"
            [[routes]]
            path = "/chat"
            client_protocol = "openai"
            portal_models = true
            [[routes]]
            path = "/images"
            client_protocol = "openai-images"
            portal_models = true
            [[routes]]
            path = "/ws"
            client_protocol = "openai-responses-ws"
            portal_models = true
        "#;
        for (protocol, url, expected) in [
            (
                "openai-images",
                "https://supplier.example/images",
                "/images",
            ),
            (
                "openai-responses-ws",
                "wss://supplier.example/responses",
                "/ws",
            ),
        ] {
            let parsed: toml::Value = toml::from_str(text).unwrap();
            let mut config: Config =
                serde_json::from_value(serde_json::to_value(parsed).unwrap()).unwrap();
            let mut source = catalog();
            source.providers[0].protocol = protocol.into();
            source.providers[0].base_url = url.into();
            source.providers[0].byok = false;
            source.providers[0].api_key = Some("static-test-key".into());
            // Even legacy empty allowlists never mix unrelated families.
            config.apply_portal_catalog(&source).unwrap();
            config
                .validate(&crate::plugin::Registry::builtins())
                .unwrap();
            assert_eq!(config.routing.models.len(), 1);
            assert_eq!(config.routing.models[0].path, expected);
            assert_eq!(
                config.routing.deployments[0].model.as_deref(),
                Some("claude-x")
            );
            assert_eq!(
                config.routing.deployments[0].metering_model.as_deref(),
                Some("byoklab/claude-x")
            );
        }
    }

    #[test]
    fn one_provider_can_serve_independent_model_paths_and_protocols() {
        let source: Catalog = serde_json::from_value(serde_json::json!({
            "version":"modelendpoints01",
            "providers":[{"code":"mixed","base_url":"https://supplier.example/discovery/v1","api_key":"static-test-only","byok":false}],
            "models":[
                {"id":"mixed/chat","provider":"mixed","upstream_model":"chat","upstream_protocol":"openai","request_path":"/custom/chat","client_protocols":["openai"]},
                {"id":"mixed/asr","provider":"mixed","upstream_model":"asr","upstream_protocol":"dashscope-asr-ws","request_path":"/asr/ws","client_protocols":["openai-transcriptions"]},
                {"id":"mixed/tts","provider":"mixed","upstream_model":"tts","upstream_protocol":"dashscope-tts-ws","request_path":"/tts/ws","client_protocols":["openai-speech"]}
            ]
        })).unwrap();
        source.validate().unwrap();
        let mut c: Config = toml::from_str(
            r#"
            [portal]
            url = "http://127.0.0.1:9"
            [[routes]]
            path = "/chat"
            client_protocol = "openai"
            portal_models = true
            [[routes]]
            path = "/asr"
            client_protocol = "openai-transcriptions"
            portal_models = true
            [[routes]]
            path = "/tts"
            client_protocol = "openai-speech"
            portal_models = true
        "#,
        )
        .unwrap();
        c.apply_portal_catalog(&source).unwrap();
        c.validate(&crate::plugin::Registry::builtins()).unwrap();
        assert_eq!(c.routing.models.len(), 3);
        assert_eq!(c.portal_secrets.0.len(), 1);
        for (model, protocol, url) in [
            (
                "mixed/chat",
                "openai",
                "https://supplier.example/custom/chat",
            ),
            (
                "mixed/asr",
                "dashscope-asr-ws",
                "wss://supplier.example/asr/ws",
            ),
            (
                "mixed/tts",
                "dashscope-tts-ws",
                "wss://supplier.example/tts/ws",
            ),
        ] {
            let d = c
                .routing
                .deployments
                .iter()
                .find(|d| d.metering_model.as_deref() == Some(model))
                .unwrap();
            assert_eq!(d.protocol, protocol);
            assert_eq!(d.url, url);
        }
    }

    #[test]
    fn model_paths_cannot_change_origin_or_bypass_transport_validation() {
        for path in [
            "//other.example/x",
            "/%2fother.example/x",
            "/\\other.example/x",
            "/x%0d%0aHeader:value",
            "/x#fragment",
            "/%invalid",
            "https://other.example/x",
            "/ws?key=x",
            "/{model}",
        ] {
            let source: Catalog = serde_json::from_value(serde_json::json!({
                "version":"modelpathbad01",
                "providers":[{"code":"mixed","base_url":"https://supplier.example/v1","api_key":null,"byok":false}],
                "models":[{"id":"mixed/asr","provider":"mixed","upstream_model":"asr","upstream_protocol":"dashscope-asr-ws","request_path":path}]
            })).unwrap();
            assert!(source.validate().is_err(), "{path}");
        }
        let mut source = catalog();
        source.providers[0].protocol.clear();
        assert!(
            source.validate().is_err(),
            "new catalogs cannot silently inherit a protocol"
        );
        source.models[0].upstream_protocol = Some("openai".into());
        assert!(source.validate().is_err(), "protocol without path");
    }

    #[test]
    fn catalog_validation_rejects_unknown_or_duplicate_client_protocols() {
        for protocols in [
            vec!["openai".to_string(), "openai".to_string()],
            vec!["gemini".to_string()],
            vec![
                "openai-responses".to_string(),
                "anthropic".to_string(),
                "openai".to_string(),
                "openai".to_string(),
            ],
        ] {
            let mut bad = catalog();
            bad.models[0].client_protocols = protocols;
            assert!(bad.validate().is_err());
        }
    }
}

#[cfg(all(test, feature = "protocol-openai"))]
#[path = "catalog_route_tests.rs"]
mod route_tests;
