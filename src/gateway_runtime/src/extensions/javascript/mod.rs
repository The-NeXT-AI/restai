//! Optional QuickJS extension layer. Native routes never instantiate a JS VM.
use crate::{Error, Result, plugin::Registry};
use serde::Deserialize;
use std::path::Path;

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ScriptConfig {
    pub name: String,
    pub path: String,
    /// Register the exported `protocol` object as this protocol name.
    pub protocol: Option<String>,
    /// Register the exported `hooks` object under `name` in route.filters.
    pub filter: bool,
    /// Run only the final JSON hook. Accept on_request for legacy final-only modules.
    pub upstream_only: bool,
    /// Register a dedicated, capability-limited routing script instead of hooks.
    pub routing: Option<Vec<crate::routing::Capability>>,
    /// Active VMs across all workers for this script, fail-fast when full.
    pub max_instances: usize,
    pub memory_limit: usize,
    pub stack_limit: usize,
    pub timeout_ms: u64,
    /// QuickJS interrupt callbacks allowed per hook, independent of network wait.
    pub max_interrupts: usize,
    pub max_value_bytes: usize,
    pub network: NetworkConfig,
    pub filesystem: FileSystemConfig,
    /// Only these environment variables are snapshotted at installation.
    pub allow_env: Vec<String>,
    /// isolated = bounded dedicated JS threads; inline = trusted low-latency CPU.
    pub execution: String,
    /// Pass original JSON text to protocol decode_request/decode_response.
    pub raw_protocol: bool,
    /// None = full SDK context; Some([]) omits the snapshot entirely.
    pub context_fields: Option<Vec<String>>,
    /// None observes every SSE event; Some is an exact event-name subscription.
    pub billing_events: Option<Vec<String>>,
}
impl Default for ScriptConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            path: String::new(),
            protocol: None,
            filter: false,
            upstream_only: false,
            routing: None,
            max_instances: 64,
            memory_limit: 16 * 1024 * 1024,
            stack_limit: 256 * 1024,
            timeout_ms: 1000,
            max_interrupts: 100,
            max_value_bytes: 1024 * 1024,
            network: NetworkConfig::default(),
            filesystem: FileSystemConfig::default(),
            allow_env: Vec::new(),
            execution: "isolated".into(),
            raw_protocol: false,
            context_fields: None,
            billing_events: None,
        }
    }
}
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NetworkConfig {
    /// Exact http(s) origins. Empty = no outbound network. Redirects are disabled.
    pub allow_origins: Vec<String>,
    pub timeout_ms: u64,
    pub max_requests: usize,
    pub max_concurrent: usize,
    pub max_request_bytes: usize,
    pub max_response_bytes: usize,
}
impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            allow_origins: Vec::new(),
            timeout_ms: 1000,
            max_requests: 16,
            max_concurrent: 4,
            max_request_bytes: 256 * 1024,
            max_response_bytes: 1024 * 1024,
        }
    }
}
/// Exact, pre-existing regular files. Paths are relative to the TOML directory.
/// No runtime path resolution, directory grants, file creation or OS descriptors.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FileSystemConfig {
    pub read_files: Vec<String>,
    pub write_files: Vec<String>,
    /// Per VM lifetime (not a global write quota).
    pub max_operations: usize,
    /// Shared by all VMs/workers for this script, including cancelled OS tasks.
    pub max_concurrent: usize,
}
impl Default for FileSystemConfig {
    fn default() -> Self {
        Self {
            read_files: Vec::new(),
            write_files: Vec::new(),
            max_operations: 64,
            max_concurrent: 4,
        }
    }
}
impl ScriptConfig {
    pub fn validate(&self) -> Result<()> {
        if self.name.is_empty()
            || self.name.len() > 128
            || self.path.is_empty()
            || (self.upstream_only && (!self.filter || self.protocol.is_some()))
            || (!self.filter && self.protocol.is_none() && self.routing.is_none())
            || self.routing.as_ref().is_some_and(|caps| {
                self.filter
                    || self.protocol.is_some()
                    || self.execution != "isolated"
                    || !self.network.allow_origins.is_empty()
                    || !self.allow_env.is_empty()
                    || !self.filesystem.read_files.is_empty()
                    || !self.filesystem.write_files.is_empty()
                    || !caps.contains(&crate::routing::Capability::Order)
                    || caps.contains(&crate::routing::Capability::Observe)
                    || caps.iter().enumerate().any(|(i, c)| caps[..i].contains(c))
            })
            || self
                .protocol
                .as_ref()
                .is_some_and(|p| p.is_empty() || p.len() > 128)
            || !(1..=1024).contains(&self.max_instances)
            || !(1024 * 1024..=256 * 1024 * 1024).contains(&self.memory_limit)
            || !(64 * 1024..=2 * 1024 * 1024).contains(&self.stack_limit)
            || !(1..=60_000).contains(&self.timeout_ms)
            || !(1..=100_000).contains(&self.max_interrupts)
            || !(1024..=16 * 1024 * 1024).contains(&self.max_value_bytes)
            || self.max_value_bytes > self.memory_limit / 2
        {
            return Err(Error::Config(
                "invalid JavaScript name/path/capabilities or resource limits".into(),
            ));
        }
        if !["isolated", "inline"].contains(&self.execution.as_str()) {
            return Err(Error::Config(
                "JS execution must be isolated or inline".into(),
            ));
        }
        if self
            .billing_events
            .as_ref()
            .is_some_and(|v| v.len() > 64 || v.iter().any(|s| s.len() > 256))
        {
            return Err(Error::Config("invalid billing event subscription".into()));
        }
        if self.context_fields.as_ref().is_some_and(|v| {
            v.len() > 6
                || v.iter().any(|s| {
                    ![
                        "request_id",
                        "route",
                        "client_model",
                        "phase",
                        "billing",
                        "metadata",
                    ]
                    .contains(&s.as_str())
                })
        }) {
            return Err(Error::Config("invalid JS context_fields".into()));
        }
        let fs = &self.filesystem;
        if fs.read_files.len() + fs.write_files.len() > 64
            || fs
                .read_files
                .iter()
                .chain(&fs.write_files)
                .any(|p| p.is_empty() || p.len() > 4096 || p.contains('\0'))
            || !(1..=4096).contains(&fs.max_operations)
            || !(1..=16).contains(&fs.max_concurrent)
            || self.allow_env.len() > 64
            || self
                .allow_env
                .iter()
                .any(|n| n.is_empty() || n.len() > 128 || n.contains(['=', '\0']))
        {
            return Err(Error::Config(
                "invalid JavaScript filesystem/environment grants or limits".into(),
            ));
        }
        // Dedicated routing VMs have no host functions or network request budget.
        if self.routing.is_some() {
            return Ok(());
        }
        let n = &self.network;
        if !(1..=60_000).contains(&n.timeout_ms)
            || !(1..=1024).contains(&n.max_requests)
            || !(1..=32).contains(&n.max_concurrent)
            || n.max_request_bytes == 0
            || n.max_request_bytes > self.max_value_bytes
            || n.max_response_bytes == 0
            || n.max_response_bytes > self.max_value_bytes
            || n.allow_origins.len() > 64
        {
            return Err(Error::Config("invalid JavaScript network limits".into()));
        }
        for origin in &n.allow_origins {
            let url = reqwest::Url::parse(origin).map_err(|e| Error::Config(e.to_string()))?;
            if !["http", "https"].contains(&url.scheme())
                || url.host_str().is_none()
                || !url.username().is_empty()
                || url.password().is_some()
                || url.query().is_some()
                || url.fragment().is_some()
                || url.path() != "/"
            {
                return Err(Error::Config(
                    "JS fetch allow_origins must contain only http(s) origins".into(),
                ));
            }
        }
        Ok(())
    }
}

#[cfg(feature = "javascript")]
mod bridge;
#[cfg(feature = "javascript")]
mod cache;
#[cfg(feature = "javascript")]
mod context;
#[cfg(feature = "javascript")]
mod engine;
#[cfg(feature = "javascript")]
mod executor;
#[cfg(feature = "javascript")]
mod host;
#[cfg(feature = "javascript")]
mod host_json;
#[cfg(feature = "javascript")]
mod lazy;
#[cfg(feature = "javascript")]
mod lazy_probe;
#[cfg(feature = "javascript-profile")]
mod profile;
#[cfg(feature = "javascript")]
mod routing;
#[cfg(feature = "javascript")]
mod session;
#[cfg(feature = "javascript")]
mod shared;
#[cfg(feature = "javascript")]
mod standard;

/// Read scripts once, validate exports without permitting network, and install
/// adapters/modules before Config::validate. Relative paths use the config dir.
pub async fn install(registry: &mut Registry, configs: &[ScriptConfig], base: &Path) -> Result<()> {
    if configs.len() > 64 {
        return Err(Error::Config("too many JavaScript modules".into()));
    }
    #[cfg(feature = "javascript")]
    {
        engine::install(registry, configs, base).await
    }
    #[cfg(not(feature = "javascript"))]
    {
        let _ = (registry, base);
        if configs.is_empty() {
            Ok(())
        } else {
            Err(Error::Config(
                "binary built without javascript feature".into(),
            ))
        }
    }
}

#[cfg(all(test, not(feature = "javascript")))]
mod tests {
    use super::*;
    #[tokio::test]
    async fn native_build_rejects_js_config_instead_of_ignoring_it() {
        let mut registry = Registry::builtins();
        assert!(
            install(
                &mut registry,
                &[ScriptConfig {
                    name: "missing".into(),
                    path: "missing.js".into(),
                    filter: true,
                    ..Default::default()
                }],
                Path::new(".")
            )
            .await
            .is_err()
        );
        install(&mut registry, &[], Path::new(".")).await.unwrap();
    }
}
