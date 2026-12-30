//! Serializable deployment/model/quota policy and prepare-time validation.
use crate::{
    Error, Result,
    access::{Gcra, RateConfig},
    config::Config,
    plugin::Registry,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct RoutingConfig {
    pub deployments: Vec<DeploymentConfig>,
    pub models: Vec<ModelRoute>,
    pub quotas: Vec<QuotaConfig>,
    pub binding: Option<BindingConfig>,
    pub policies: Vec<RoutingPolicyConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct BindingConfig {
    pub path: std::path::PathBuf,
    pub host_managed_identity: bool,
    pub namespace: String,
    pub capacity: usize,
    pub queue_capacity: usize,
    pub max_inflight_loads: usize,
    pub max_waiters_per_key: usize,
    pub store_timeout_ms: u64,
    pub batch_size: usize,
    pub manual_channel_header: String,
}
impl Default for BindingConfig {
    fn default() -> Self {
        Self {
            path: "state/routing-bindings.sqlite3".into(),
            host_managed_identity: false,
            namespace: "default".into(),
            capacity: 100_000,
            queue_capacity: 1024,
            max_inflight_loads: 1024,
            max_waiters_per_key: 64,
            store_timeout_ms: 1000,
            batch_size: 64,
            manual_channel_header: "x-restai-upstream".into(),
        }
    }
}
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RoutingPolicyConfig {
    pub name: String,
    pub selector: String,
    #[serde(default)]
    pub options: serde_json::Value,
    pub binding: Option<String>,
    #[serde(default)]
    pub migrate_on: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DeploymentConfig {
    pub id: String,
    pub protocol: String,
    pub url: String,
    pub model: Option<String>,
    /// Optional provider/deployment-scoped authorization and price identity.
    pub metering_model: Option<String>,
    pub api_key_env: Option<String>,
    /// Channel uses the caller-supplied BYOK key instead of static credentials.
    #[serde(default)]
    pub byok: bool,
    #[serde(default = "one")]
    pub weight: u32,
    #[serde(default = "capacity")]
    pub max_inflight: usize,
    #[serde(default = "threshold")]
    pub failure_threshold: u32,
    #[serde(default = "cooldown")]
    pub cooldown_ms: u64,
    pub rate: Option<RateConfig>,
    pub tokens: Option<DeploymentTokenLimit>,
    pub quota: Option<String>,
}
impl DeploymentConfig {
    pub(crate) fn peer_id(&self) -> Option<&str> {
        self.url.strip_prefix("peer:")
    }

    fn validate_peer(&self, c: &Config, id: &str) -> Result<()> {
        let peer = c
            .federation
            .as_ref()
            .ok_or_else(|| Error::Config("peer requires federation".into()))?
            .provider(id)?;
        let public = self
            .model
            .as_deref()
            .and_then(|m| peer.imported_name(m))
            .ok_or_else(|| Error::Config("invalid or excluded peer model".into()))?;
        if self.protocol != "openai"
            || self.byok
            || self.api_key_env.is_some()
            || self.metering_model.as_deref() != Some(&public)
            || c.portal_channels.contains_key(&self.id)
        {
            return Err(Error::Config(
                "invalid peer deployment identity or credential".into(),
            ));
        }
        Ok(())
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DeploymentTokenLimit {
    pub tokens_per_minute: u32,
    pub max_input_tokens: u64,
    pub max_output_tokens: u64,
}
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct QuotaConfig {
    pub id: String,
    pub max_inflight: usize,
    pub rate: Option<RateConfig>,
    pub tokens_per_minute: Option<u32>,
}
fn one() -> u32 {
    1
}
fn capacity() -> usize {
    256
}
fn threshold() -> u32 {
    3
}
fn cooldown() -> u64 {
    1000
}
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelRoute {
    pub path: String,
    pub model: String,
    pub deployments: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<crate::config::inference_retry::RetryOverride>,
    #[serde(default = "strategy")]
    pub strategy: String,
}
fn strategy() -> String {
    "weighted".into()
}
impl RoutingConfig {
    pub(crate) fn validate(&self, c: &Config, registry: &Registry) -> Result<()> {
        if self.quotas.len() > 4096 || self.policies.len() > 4096 {
            return Err(Error::Config("too many upstream quotas".into()));
        }
        if let Some(b) = &self.binding {
            if b.path.as_os_str().is_empty()
                || b.namespace.is_empty()
                || b.namespace.len() > 128
                || !(1..=10_000_000).contains(&b.capacity)
                || !(1..=65536).contains(&b.queue_capacity)
                || !(1..=65536).contains(&b.max_inflight_loads)
                || !(1..=4096).contains(&b.max_waiters_per_key)
                || !(1..=60000).contains(&b.store_timeout_ms)
                || !(1..=1024).contains(&b.batch_size)
            {
                return Err(Error::Config("invalid routing binding limits".into()));
            }
            for protected in c
                .observability
                .report_file
                .iter()
                .chain(
                    c.access
                        .iter()
                        .filter_map(|a| a.accounting.as_ref())
                        .map(|a| &a.journal),
                )
                .chain(c.portal.iter().map(|p| &p.journal))
                .map(std::path::PathBuf::as_path)
                .chain(c.logging.file_paths())
            {
                if same_path(&b.path, protected) {
                    return Err(Error::Config(
                        "routing bindings must not share financial or log files".into(),
                    ));
                }
            }
            let header = http::header::HeaderName::from_bytes(b.manual_channel_header.as_bytes())
                .map_err(|_| Error::Config("invalid manual channel header".into()))?;
            if matches!(
                header.as_str(),
                "authorization"
                    | "cookie"
                    | "host"
                    | "content-type"
                    | "content-length"
                    | "x-api-key"
                    | "x-goog-api-key"
                    | "x-restai-upstream-key"
                    | "x-restai-upstream-origin"
            ) {
                return Err(Error::Config("reserved manual channel header".into()));
            }
            if c.access.is_none()
                && c.portal.is_none()
                && c.gateway_api_key_env.is_none()
                && !b.host_managed_identity
            {
                return Err(Error::Config(
                    "routing binding requires authenticated API key identity".into(),
                ));
            }
        }
        let mut policies = HashMap::new();
        for p in &self.policies {
            if p.name.is_empty()
                || p.name.len() > 128
                || matches!(
                    p.name.as_str(),
                    "weighted" | "least_inflight" | "priority" | "fixed" | "restai.tiered_v1"
                )
                || registry.traffic.contains_key(&p.name)
                || (p.selector == "restai.tiered_v1"
                    && (p.binding.is_some()
                        || !p.migrate_on.is_empty()
                        || !self.models.iter().any(|m| m.strategy == p.name)))
                || policies.insert(p.name.as_str(), p).is_some()
                || registry.selector(&p.name).is_ok()
                || registry.strategy(&p.name).is_ok()
                || p.binding.as_deref().is_some_and(|s| s != "api_key_model")
                || p.migrate_on
                    .iter()
                    .any(|s| !matches!(s.as_str(), "circuit_open" | "deployment_invalid"))
                || (p.binding.is_some() && self.binding.is_none())
            {
                return Err(Error::Config("invalid/duplicate routing policy".into()));
            }
            if !matches!(
                p.selector.as_str(),
                "weighted" | "least_inflight" | "priority" | "fixed" | "restai.tiered_v1"
            ) && registry.selector(&p.selector).is_err()
            {
                registry.strategy(&p.selector)?;
            }
            if p.selector == "fixed"
                && p.options
                    .get("deployment")
                    .and_then(serde_json::Value::as_str)
                    .is_none()
            {
                return Err(Error::Config(
                    "fixed policy requires options.deployment".into(),
                ));
            }
            if p.selector == "fixed" && (!p.migrate_on.is_empty() || p.binding.is_some()) {
                return Err(Error::Config("fixed policy cannot migrate or bind".into()));
            }
        }
        let mut quotas = HashMap::new();
        for q in &self.quotas {
            if q.id.is_empty()
                || q.id.len() > 128
                || !q
                    .id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
                || q.max_inflight == 0
                || q.tokens_per_minute == Some(0)
                || quotas.insert(q.id.as_str(), q).is_some()
            {
                return Err(Error::Config("invalid/duplicate upstream quota".into()));
            }
            if let Some(rate) = &q.rate {
                if rate.worker_slices > 1 {
                    return Err(Error::Config(
                        "shared upstream quota cannot use worker slices".into(),
                    ));
                }
                Gcra::new(rate)?;
            }
        }
        let mut ids = HashMap::new();
        for d in &self.deployments {
            if d.id.is_empty()
                || !d
                    .id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
                || d.id.len() > 128
                || ids.insert(d.id.as_str(), d).is_some()
                || d.weight == 0
                || d.max_inflight == 0
                || d.failure_threshold == 0
                || !(1..=3_600_000).contains(&d.cooldown_ms)
            {
                return Err(Error::Config("invalid/duplicate deployment".into()));
            }
            if let Some(t) = &d.tokens
                && (t.tokens_per_minute == 0
                    || t.max_input_tokens == 0
                    || t.max_output_tokens == 0
                    || t.max_input_tokens
                        .checked_add(t.max_output_tokens)
                        .is_none())
            {
                return Err(Error::Config("invalid deployment token limit".into()));
            }
            if let Some(rate) = &d.rate {
                if rate.worker_slices > 1 {
                    return Err(Error::Config(
                        "deployment rates are shared, not worker slices".into(),
                    ));
                }
                Gcra::new(rate)?;
            }
            if let Some(id) = &d.quota {
                let quota = quotas
                    .get(id.as_str())
                    .ok_or_else(|| Error::Config("unknown upstream quota".into()))?;
                if quota.tokens_per_minute.is_some() && d.tokens.is_none() {
                    return Err(Error::Config(
                        "shared TPM requires deployment token bounds".into(),
                    ));
                }
            }
            let adapter = registry.adapter(&d.protocol)?;
            let strict = d.tokens.is_some()
                || c.access.as_ref().is_some_and(|a| {
                    a.accounting.is_some()
                        || a.tenants.iter().any(|t| t.tokens_per_minute.is_some())
                });
            let cap = adapter.metering_capabilities();
            if (strict && !cap.bounded_text_tools)
                || ((strict
                    || (c.observability.usage
                        && adapter.operation().is_none()
                        && adapter.websocket_protocol().is_none()))
                    && !cap.trusted_usage)
            {
                return Err(Error::Config(
                    "deployment lacks required bounded-request/trusted-usage capabilities".into(),
                ));
            }

            if let Some(id) = d.peer_id() {
                d.validate_peer(c, id)?;
                continue;
            }
            let url = reqwest::Url::parse(&d.url)
                .map_err(|_| Error::Config("invalid deployment URL".into()))?;
            let ws = adapter.websocket_protocol().is_some()
                || adapter
                    .operation()
                    .is_some_and(|s| s.speech_websocket().is_some());
            let loopback = url.host_str().is_some_and(|h| {
                h == "localhost"
                    || h.trim_matches(['[', ']'])
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(|ip| ip.to_canonical().is_loopback())
            });
            if !(if ws {
                url.scheme() == "wss" || (url.scheme() == "ws" && loopback)
            } else {
                matches!(url.scheme(), "http" | "https")
            }) || url.host_str().is_none()
                || !url.username().is_empty()
                || url.password().is_some()
                || url.fragment().is_some()
            {
                return Err(Error::Config("invalid deployment endpoint".into()));
            }
            if d.metering_model
                .as_ref()
                .is_some_and(|m| m.is_empty() || m.len() > 256)
            {
                return Err(Error::Config("invalid deployment metering_model".into()));
            }
            if d.model
                .as_ref()
                .is_some_and(|m| m.is_empty() || m.len() > 256)
            {
                return Err(Error::Config("invalid deployment model".into()));
            }
            adapter.upstream_urls(url, d.model.as_deref())?;
        }
        let mut bound_models: HashMap<&str, Vec<&str>> = HashMap::new();
        let mut keys = HashSet::new();
        for m in &self.models {
            if !c.routes.iter().any(|r| r.path == m.path)
                || m.model.is_empty()
                || m.model.len() > 256
                || m.deployments.is_empty()
                || m.deployments.len() > 64
                || !keys.insert((&m.path, &m.model))
            {
                return Err(Error::Config("invalid/duplicate model route".into()));
            }
            if m.deployments
                .iter()
                .any(|id| ids.get(id.as_str()).is_some_and(|d| d.peer_id().is_some()))
            {
                validate_peer_group(c, registry, m, &ids)?;
            }
            if !matches!(
                m.strategy.as_str(),
                "weighted" | "least_inflight" | "priority"
            ) {
                if let Some(policy) = policies.get(m.strategy.as_str()) {
                    if policy.selector == "restai.tiered_v1" {
                        super::execution::tiered::validate(c, registry, m, &policy.options)?;
                    }
                    if policy.selector == "fixed"
                        && !m.deployments.iter().any(|d| {
                            Some(d.as_str())
                                == policy
                                    .options
                                    .get("deployment")
                                    .and_then(serde_json::Value::as_str)
                        })
                    {
                        return Err(Error::Config(
                            "fixed deployment is outside model group".into(),
                        ));
                    }
                } else {
                    registry.selector(&m.strategy)?;
                }
            }
            if policies
                .get(m.strategy.as_str())
                .is_some_and(|p| p.binding.is_some())
            {
                let mut members: Vec<_> = m.deployments.iter().map(String::as_str).collect();
                members.sort_unstable();
                if let Some(old) = bound_models.insert(&m.model, members.clone())
                    && old != members
                {
                    return Err(Error::Config("same bound public model must use compatible deployment sets across endpoints".into()));
                }
            }
            let mut seen = HashSet::new();
            for id in &m.deployments {
                if let Some(d) = ids.get(id.as_str()) {
                    let entry = c.routes.iter().find(|r| r.path == m.path).expect("entry");
                    if entry.portal_models
                        && !crate::config::catalog_protocols::compatible(
                            &entry.client_protocol,
                            &d.protocol,
                        )
                    {
                        return Err(Error::Config(
                            "incompatible Portal operation/transport channel".into(),
                        ));
                    }
                    if !entry.portal_models
                        && entry.client_protocol == "openai-images"
                        && (d.protocol != "openai-images" || d.model.is_none())
                    {
                        return Err(Error::Config(
                            "local image generation deployments require openai-images and a fixed model".into(),
                        ));
                    }
                }
                if !ids.contains_key(id.as_str()) || !seen.insert(id) {
                    return Err(Error::Config(
                        "unknown/duplicate deployment reference".into(),
                    ));
                }
            }
        }
        Ok(())
    }
}

fn validate_peer_group(
    config: &Config,
    registry: &Registry,
    rule: &ModelRoute,
    ids: &HashMap<&str, &DeploymentConfig>,
) -> Result<()> {
    use crate::config::federation::{CHAT, ShareModels, valid_model};
    let entry = config
        .routes
        .iter()
        .find(|r| r.path == rule.path)
        .expect("validated entry");
    let federation = config.federation.as_ref().expect("validated peer");
    // A models shorthand entry copies its first deployment into the base
    // route. Its public name is provider/model, not that raw wire model.
    if entry.upstream_model.as_ref() == Some(&rule.model)
        && !ids.values().any(|d| {
            d.id.starts_with("simple.")
                && d.url == entry.upstream_url
                && d.model == entry.upstream_model
        })
    {
        return Err(Error::Config(
            "peer group conflicts with a fixed model".into(),
        ));
    }
    if rule.path != CHAT
        || entry.client_protocol != "openai"
        || entry.portal_models
        || entry.byok
        || !entry.filters.is_empty()
        || !valid_model(&rule.model)
        || config.request_fields.contains_key(CHAT)
        || registry.http_policy(CHAT).is_some()
        || registry
            .server_tools()
            .is_some_and(|tools| tools.routes.iter().any(|t| t.path == CHAT))
        || !matches!(
            rule.strategy.as_str(),
            "weighted" | "priority" | "least_inflight"
        )
        || rule.retry.is_some_and(|r| r.enabled == Some(true))
        || rule.deployments.iter().any(|id| {
            ids.get(id.as_str()).is_none_or(|d| {
                d.protocol != "openai"
                    || d.byok
                    || d.model.is_none()
                    || config.portal_channels.contains_key(id)
            })
        })
    {
        return Err(Error::Config("peer groups require explicit OpenAI Chat deployments, a built-in strategy and no hooks, bindings, BYOK, portal channels or retries".into()));
    }
    for peer in &federation.peers {
        if peer.import && peer.prefix().is_some_and(|p| rule.model.starts_with(p)) {
            return Err(Error::Config(
                "peer group conflicts with an import prefix".into(),
            ));
        }
        if peer.share
            && (matches!(&peer.share_models, ShareModels::Models(names) if names.contains(&rule.model))
                || peer.share_responses_models.contains(&rule.model))
        {
            return Err(Error::Config("cannot re-export a peer group".into()));
        }
    }
    Ok(())
}

fn same_path(a: &std::path::Path, b: &std::path::Path) -> bool {
    fn normalize(p: &std::path::Path) -> std::path::PathBuf {
        let p = if p.is_absolute() {
            p.to_owned()
        } else {
            std::env::current_dir().unwrap_or_default().join(p)
        };
        if let Ok(p) = p.canonicalize() {
            return p;
        }
        let mut out = std::path::PathBuf::new();
        for c in p.components() {
            match c {
                std::path::Component::ParentDir => {
                    out.pop();
                }
                std::path::Component::CurDir => (),
                _ => out.push(c.as_os_str()),
            }
        }
        out
    }
    if normalize(a) == normalize(b) {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(a), Ok(b)) = (a.metadata(), b.metadata()) {
            return a.dev() == b.dev() && a.ino() == b.ino();
        }
    }
    false
}
