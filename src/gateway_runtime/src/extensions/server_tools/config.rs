//! HTTP MCP configuration. No executable code or arbitrary request-supplied endpoints.
use crate::{Error, Result, config::Config, plugin::Registry};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ServerToolsConfig {
    pub max_inflight_runs: usize,
    pub max_inflight_calls: usize,
    pub max_buffered_bytes: usize,
    pub servers: Vec<McpServerConfig>,
    pub profiles: Vec<ToolProfile>,
    pub routes: Vec<ToolRoute>,
}
impl Default for ServerToolsConfig {
    fn default() -> Self {
        Self {
            max_inflight_runs: 64,
            max_inflight_calls: 128,
            max_buffered_bytes: 64 * 1024 * 1024,
            servers: vec![],
            profiles: vec![],
            routes: vec![],
        }
    }
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpServerConfig {
    pub id: String,
    pub url: String,
    pub credential_ref: Option<String>,
    /// Explicit grant; an empty list exposes no tools. Remote annotations grant nothing.
    pub allowed_tools: Vec<String>,
    /// Administrator attests that the allowlisted operations are read-only and preauthorized.
    pub preauthorized_read_only: bool,
    #[serde(default = "versions")]
    pub protocol_versions: Vec<String>,
    #[serde(default)]
    pub allow_http: bool,
    #[serde(default)]
    pub allow_private_network: bool,
    #[serde(default = "concurrency")]
    pub max_inflight: usize,
}
fn versions() -> Vec<String> {
    vec!["2026-07-28".into(), "2025-11-25".into()]
}
fn concurrency() -> usize {
    16
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ToolProfile {
    pub id: String,
    pub servers: Vec<String>,
    /// Optional further restriction: server_id.remote_tool_name.
    pub tools: Vec<String>,
    pub max_inference_rounds: usize,
    pub max_tool_calls: usize,
    pub max_parallel_calls: usize,
    pub max_round_output_tokens: u64,
    pub max_total_output_tokens: u64,
    pub max_arguments_bytes: usize,
    pub max_result_bytes: usize,
    pub max_history_bytes: usize,
    pub max_tool_timeout_ms: u64,
    pub max_run_timeout_ms: u64,
    /// Required explicit allowlists when native access authentication is enabled.
    pub tenant_ids: Vec<u64>,
    pub credential_ids: Vec<u64>,
}
impl Default for ToolProfile {
    fn default() -> Self {
        Self {
            id: String::new(),
            servers: vec![],
            tools: vec![],
            max_inference_rounds: 4,
            max_tool_calls: 8,
            max_parallel_calls: 2,
            max_round_output_tokens: 1024,
            max_total_output_tokens: 4096,
            max_arguments_bytes: 64 * 1024,
            max_result_bytes: 256 * 1024,
            max_history_bytes: 2 * 1024 * 1024,
            max_tool_timeout_ms: 10_000,
            max_run_timeout_ms: 60_000,
            tenant_ids: vec![],
            credential_ids: vec![],
        }
    }
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolRoute {
    pub path: String,
    pub profiles: Vec<String>,
    pub default_profile: Option<String>,
}
pub(super) fn identifier(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}
impl ServerToolsConfig {
    pub fn validate(&self, gateway: &Config, registry: &Registry) -> Result<()> {
        let bad = || Error::Config("invalid HTTP MCP server_tools configuration".into());
        if self.max_inflight_runs == 0
            || self.max_inflight_runs > 65536
            || self.max_inflight_calls == 0
            || self.max_inflight_calls > 65536
            || !(1024..=1024 * 1024 * 1024).contains(&self.max_buffered_bytes)
            || self.servers.len() > 64
            || self.profiles.len() > 128
            || self.routes.len() > 1024
        {
            return Err(bad());
        }
        let mut servers = HashSet::new();
        for s in &self.servers {
            if !s.preauthorized_read_only
                || !identifier(&s.id)
                || !servers.insert(s.id.as_str())
                || !(1..=4096).contains(&s.max_inflight)
                || s.allowed_tools.is_empty()
                || s.allowed_tools.len() > 256
                || s.protocol_versions.is_empty()
                || s.protocol_versions.len() > 2
                || s.protocol_versions
                    .iter()
                    .any(|v| !matches!(v.as_str(), "2026-07-28" | "2025-11-25"))
                || s.protocol_versions.iter().collect::<HashSet<_>>().len()
                    != s.protocol_versions.len()
                || s.allowed_tools
                    .iter()
                    .any(|t| t.is_empty() || t.len() > 128)
                || s.allowed_tools.iter().collect::<HashSet<_>>().len() != s.allowed_tools.len()
                || s.credential_ref
                    .as_ref()
                    .is_some_and(|r| r.is_empty() || r.len() > 256)
            {
                return Err(bad());
            }
            let u = reqwest::Url::parse(&s.url).map_err(|_| bad())?;
            if s.url.len() > 4096
                || u.host_str().is_none()
                || !u.username().is_empty()
                || u.password().is_some()
                || u.fragment().is_some()
                || !(u.scheme() == "https" || s.allow_http && u.scheme() == "http")
            {
                return Err(bad());
            }
            if let Some(ip) = u
                .host_str()
                .and_then(|h| h.trim_matches(['[', ']']).parse().ok())
            {
                super::network::check_ip(ip, s.allow_private_network).map_err(|_| bad())?;
            }
        }
        let mut profiles = HashSet::new();
        for p in &self.profiles {
            if !identifier(&p.id)
                || !profiles.insert(p.id.as_str())
                || p.servers.is_empty()
                || p.servers.iter().any(|s| !servers.contains(s.as_str()))
                || p.servers.iter().collect::<HashSet<_>>().len() != p.servers.len()
                || !(1..=32).contains(&p.max_inference_rounds)
                || !(1..=256).contains(&p.max_tool_calls)
                || p.max_parallel_calls == 0
                || p.max_parallel_calls > p.max_tool_calls
                || p.max_round_output_tokens == 0
                || p.max_round_output_tokens > p.max_total_output_tokens
                || p.max_total_output_tokens > 1_000_000
                || !(1..=1024 * 1024).contains(&p.max_arguments_bytes)
                || !(1..=8 * 1024 * 1024).contains(&p.max_result_bytes)
                || !(1024..=32 * 1024 * 1024).contains(&p.max_history_bytes)
                || !(1..=300_000).contains(&p.max_tool_timeout_ms)
                || !(p.max_tool_timeout_ms..=900_000).contains(&p.max_run_timeout_ms)
                || p.tenant_ids.len() > 100_000
                || p.credential_ids.len() > 100_000
            {
                return Err(bad());
            }
            for t in &p.tools {
                if !p.servers.iter().any(|id| {
                    self.servers.iter().any(|s| {
                        &s.id == id && s.allowed_tools.iter().any(|n| t == &format!("{id}.{n}"))
                    })
                }) {
                    return Err(bad());
                }
            }
            if gateway.portal.is_some() && (p.tenant_ids.is_empty() || p.credential_ids.is_empty())
            {
                return Err(Error::Config(
                    "portal MCP profile requires explicit tenant_ids and credential_ids".into(),
                ));
            }
            if let Some(a) = &gateway.access
                && (p.tenant_ids.is_empty()
                    || p.credential_ids.is_empty()
                    || p.tenant_ids
                        .iter()
                        .any(|id| !a.tenants.iter().any(|t| &t.id == id))
                    || p.credential_ids.iter().any(|id| {
                        !a.keys
                            .iter()
                            .any(|k| &k.id == id && p.tenant_ids.contains(&k.tenant_id))
                    }))
            {
                return Err(Error::Config(
                    "MCP profile requires explicit tenant_ids and credential_ids grants".into(),
                ));
            }
        }
        let mut routes = HashSet::new();
        for route in &self.routes {
            let entry = gateway
                .routes
                .iter()
                .find(|r| r.path == route.path)
                .ok_or_else(bad)?;
            if !routes.insert(&route.path)
                || route.profiles.is_empty()
                || route
                    .profiles
                    .iter()
                    .any(|p| !profiles.contains(p.as_str()))
                || route
                    .default_profile
                    .as_ref()
                    .is_some_and(|p| !route.profiles.contains(p))
            {
                return Err(bad());
            }
            for name in [&entry.client_protocol, &entry.upstream_protocol] {
                let adapter = registry.adapter(name)?;
                if adapter.builtin_protocol().is_none() || adapter.asynchronous() {
                    return Err(Error::Config(
                        "server_tools requires a synchronous built-in protocol adapter".into(),
                    ));
                }
                if !matches!(
                    name.as_str(),
                    "openai" | "openai-responses" | "anthropic" | "gemini"
                ) {
                    return Err(Error::Config(
                        "server_tools requires a built-in text/function protocol".into(),
                    ));
                }
            }
            for deployment in gateway.routing.deployments.iter().filter(|d| {
                gateway
                    .routing
                    .models
                    .iter()
                    .any(|m| m.path == route.path && m.deployments.contains(&d.id))
            }) {
                // Routing can expand an entry to any configured deployment. No unverified continuation adapter.
                if !matches!(
                    deployment.protocol.as_str(),
                    "openai" | "openai-responses" | "anthropic" | "gemini"
                ) {
                    return Err(bad());
                }
            }
        }
        Ok(())
    }
    pub fn secret_refs(&self) -> impl Iterator<Item = &str> {
        self.servers
            .iter()
            .filter_map(|s| s.credential_ref.as_deref())
    }
}
