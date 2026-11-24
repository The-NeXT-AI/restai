//! Opt-in observation settings and prepare-time endpoint/file isolation.
use crate::{Error, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ObservabilityConfig {
    pub otel: super::OtelConfig,
    pub enabled: bool,
    pub trace_context: bool,
    /// Parse trusted usage even without accounting. Off preserves opaque paths.
    pub usage: bool,
    /// Opt-in; default readiness does not fail just because one model is down.
    pub readiness_requires_deployments: bool,
    /// CLI only. No endpoint is installed unless a separate scrape key is set.
    pub metrics_path: Option<String>,
    pub metrics_key_env: Option<String>,
    pub report_file: Option<std::path::PathBuf>,
    pub report_capacity: usize,
    pub report_flush_interval_ms: u64,
}
impl Default for ObservabilityConfig {
    fn default() -> Self {
        Self {
            otel: Default::default(),
            enabled: false,
            trace_context: false,
            usage: false,
            readiness_requires_deployments: false,
            metrics_path: None,
            metrics_key_env: None,
            report_file: None,
            report_capacity: 4096,
            report_flush_interval_ms: 20,
        }
    }
}
impl ObservabilityConfig {
    pub(crate) fn validate(&self, c: &crate::config::Config) -> Result<()> {
        self.otel.validate(self)?;
        if (self.trace_context
            || self.usage
            || self.metrics_path.is_some()
            || self.report_file.is_some())
            && !self.enabled
        {
            return Err(Error::Config(
                "enable observability before selecting tracing/usage/export".into(),
            ));
        }
        if self
            .report_file
            .as_ref()
            .is_some_and(|p| p.as_os_str().is_empty())
            || !(1..=1_000_000).contains(&self.report_capacity)
            || !(1..=1000).contains(&self.report_flush_interval_ms)
        {
            return Err(Error::Config(
                "invalid telemetry exporter capacity/flush/path".into(),
            ));
        }
        if self.metrics_key_env.as_ref().is_some_and(|key| {
            c.gateway_api_key_env.as_ref() == Some(key)
                || c.portal
                    .as_ref()
                    .is_some_and(|p| &p.service_token_env == key)
                || c.access.as_ref().is_some_and(|a| {
                    a.pepper_secret == *key || a.keys.iter().any(|k| k.secret_ref == *key)
                })
        }) {
            return Err(Error::Config(
                "metrics credentials must use an independent secret reference".into(),
            ));
        }
        if let (Some(report), Some(journal)) = (
            &self.report_file,
            c.portal.as_ref().map(|p| &p.journal).or_else(|| {
                c.access
                    .as_ref()
                    .and_then(|a| a.accounting.as_ref())
                    .map(|a| &a.journal)
            }),
        ) {
            fn normalized(path: &std::path::Path) -> std::io::Result<std::path::PathBuf> {
                let path = if path.is_absolute() {
                    path.to_owned()
                } else {
                    std::env::current_dir()?.join(path)
                };
                if let Ok(real) = std::fs::canonicalize(&path) {
                    return Ok(real);
                }
                if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
                    && let Ok(real) = std::fs::canonicalize(parent)
                {
                    return Ok(real.join(name));
                }
                let mut out = std::path::PathBuf::new();
                for part in path.components() {
                    match part {
                        std::path::Component::ParentDir => {
                            out.pop();
                        }
                        std::path::Component::CurDir => {}
                        part => out.push(part.as_os_str()),
                    }
                }
                Ok(std::fs::canonicalize(&out).unwrap_or(out))
            }
            if normalized(report)? == normalized(journal)? {
                return Err(Error::Config(
                    "telemetry report_file cannot share the accounting journal".into(),
                ));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if let (Ok(a), Ok(b)) = (std::fs::metadata(report), std::fs::metadata(journal))
                    && a.dev() == b.dev()
                    && a.ino() == b.ino()
                {
                    return Err(Error::Config("telemetry/accounting inode collision".into()));
                }
            }
        }
        if let Some(path) = &self.metrics_path
            && (!path.starts_with('/')
                || path.len() > 256
                || path.contains(['?', '#'])
                || matches!(path.as_str(), "/healthz" | "/readyz" | "/v1/models")
                || !matches!(
                    crate::protocol::counting::CountEndpoint::parse(path),
                    Ok(None)
                )
                || c.routes.iter().any(|r| r.path == *path)
                || self.metrics_key_env.as_ref().is_none_or(|s| s.is_empty()))
        {
            return Err(Error::Config(
                "metrics require an unreserved path and separate metrics_key_env".into(),
            ));
        }
        Ok(())
    }
}
