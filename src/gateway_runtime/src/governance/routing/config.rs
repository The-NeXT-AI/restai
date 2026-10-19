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
    #[serde(default = "strategy")]
    pub strategy: String,
}
fn strategy() -> String {
    "weighted".into()
}
impl RoutingConfig {
    pub(crate) fn validate(&self, c: &Config, registry: &Registry) -> Result<()> {
        if self.deployments.len() > 4096 || self.models.len() > 65536 {
            return Err(Error::Config("routing table capacity exceeded".into()));
        }
        if self.quotas.len() > 4096 {
            return Err(Error::Config("too many upstream quotas".into()));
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
                || ((strict || c.observability.usage) && !cap.trusted_usage)
            {
                return Err(Error::Config(
                    "deployment lacks required bounded-request/trusted-usage capabilities".into(),
                ));
            }

            let url = reqwest::Url::parse(&d.url)
                .map_err(|_| Error::Config("invalid deployment URL".into()))?;
            if !matches!(url.scheme(), "http" | "https")
                || url.host_str().is_none()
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
        let mut expanded = HashSet::new();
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
            if !matches!(
                m.strategy.as_str(),
                "weighted" | "least_inflight" | "priority"
            ) {
                registry.selector(&m.strategy)?;
            }
            let mut seen = HashSet::new();
            for id in &m.deployments {
                expanded.insert((&m.path, id));
                if expanded.len() > 4096 {
                    return Err(Error::Config(
                        "compiled deployment route capacity exceeded".into(),
                    ));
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
