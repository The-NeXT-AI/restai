//! Explicit, instance-local OTLP configuration. No SDK environment detectors.
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OtelConfig {
    pub enabled: bool,
    pub protocol: Option<String>,
    pub endpoint: Option<String>,
    pub traces_endpoint: Option<String>,
    pub metrics_endpoint: Option<String>,
    pub service_name: Option<String>,
    pub read_environment: bool,
    pub allow_insecure: bool,
    pub export_timeout_ms: Option<u64>,
    pub shutdown_timeout_ms: u64,
    pub ca_file: Option<PathBuf>,
    /// Header name -> SecretProvider reference, NEVER a literal secret value.
    pub headers: BTreeMap<String, String>,
    pub resource_attributes: BTreeMap<String, String>,
    pub traces: OtelTracesConfig,
    pub metrics: OtelMetricsConfig,
    pub performance: OtelPerformanceConfig,
}
impl Default for OtelConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            protocol: None,
            endpoint: None,
            traces_endpoint: None,
            metrics_endpoint: None,
            service_name: None,
            read_environment: false,
            allow_insecure: false,
            export_timeout_ms: None,
            shutdown_timeout_ms: 3000,
            ca_file: None,
            headers: BTreeMap::new(),
            resource_attributes: BTreeMap::new(),
            traces: Default::default(),
            metrics: Default::default(),
            performance: Default::default(),
        }
    }
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OtelTracesConfig {
    pub enabled: bool,
    pub incoming_context: IncomingContext,
    pub sampler: Option<String>,
    pub sample_ratio: Option<f64>,
    pub max_pending_spans: usize,
    pub max_export_batch_size: usize,
    pub scheduled_delay_ms: u64,
}
impl Default for OtelTracesConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            incoming_context: IncomingContext::Ignore,
            sampler: None,
            sample_ratio: None,
            max_pending_spans: 4096,
            max_export_batch_size: 256,
            scheduled_delay_ms: 1000,
        }
    }
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IncomingContext {
    #[default]
    Ignore,
    Trusted,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OtelMetricsConfig {
    pub enabled: bool,
    pub export_interval_ms: Option<u64>,
    pub max_cardinality: usize,
}
impl Default for OtelMetricsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            export_interval_ms: None,
            max_cardinality: 4096,
        }
    }
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OtelPerformanceConfig {
    pub ttft_mode: TtftMode,
    pub token_rates: bool,
    pub generation_rates: bool,
    /// Dynamic optional observation bytes per lane, including queued payloads.
    /// This is not a process RSS limit or an unlimited retry/spool buffer.
    pub max_pending_bytes_per_lane: usize,
    /// Optional transparent SSE backpressure on a full observation queue.
    /// Zero keeps the nonwaiting default. Never run parsing on the caller.
    pub stream_credit_wait_ms: u64,
    /// Reclaim processed transparent SSE buffers on a subsequent producer poll.
    pub stream_usage_reclaim: bool,
    /// Co-deliver eligible one-frame SSE observation with the terminal report.
    pub stream_usage_terminal: bool,
    /// Prefer an idle park with publication wakeups over a short polling loop.
    pub worker_event_wake: bool,
    /// With event wake enabled, let the worker poll completions instead of
    /// waking it from the request's terminal handoff.
    pub worker_terminal_poll: bool,
}
impl Default for OtelPerformanceConfig {
    fn default() -> Self {
        Self {
            ttft_mode: TtftMode::ExistingDecoder,
            token_rates: true,
            generation_rates: false,
            max_pending_bytes_per_lane: 4 * 1024 * 1024,
            stream_credit_wait_ms: 0,
            stream_usage_reclaim: false,
            stream_usage_terminal: false,
            worker_event_wake: false,
            worker_terminal_poll: false,
        }
    }
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TtftMode {
    #[default]
    ExistingDecoder,
    ObserveStream,
    Off,
}
fn invalid() -> Error {
    Error::Config(
        "invalid OTel configuration (endpoint, signal, sampler, limits or TLS policy)".into(),
    )
}
impl OtelConfig {
    pub(crate) fn resolved(&self) -> Result<Self> {
        let mut c = self.clone();
        let env = |name: &str| {
            if c.read_environment {
                std::env::var(name).ok()
            } else {
                None
            }
        };
        c.protocol = c
            .protocol
            .or_else(|| env("OTEL_EXPORTER_OTLP_PROTOCOL"))
            .or_else(|| Some("http/protobuf".into()));
        c.endpoint = c
            .endpoint
            .or_else(|| env("OTEL_EXPORTER_OTLP_ENDPOINT"))
            .or_else(|| Some("http://127.0.0.1:4318".into()));
        c.traces_endpoint = c.traces_endpoint.or_else(|| {
            if self.endpoint.is_none() {
                env("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT")
            } else {
                None
            }
        });
        c.metrics_endpoint = c.metrics_endpoint.or_else(|| {
            if self.endpoint.is_none() {
                env("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT")
            } else {
                None
            }
        });
        c.service_name = c
            .service_name
            .or_else(|| env("OTEL_SERVICE_NAME"))
            .or_else(|| Some("restai-gateway".into()));
        c.traces.sampler = c
            .traces
            .sampler
            .or_else(|| env("OTEL_TRACES_SAMPLER"))
            .or_else(|| Some("parentbased_traceidratio".into()));
        if c.traces.sample_ratio.is_none() {
            c.traces.sample_ratio = Some(
                env("OTEL_TRACES_SAMPLER_ARG")
                    .map(|v| v.parse())
                    .transpose()
                    .map_err(|_| invalid())?
                    .unwrap_or(0.1),
            );
        }
        if c.export_timeout_ms.is_none() {
            c.export_timeout_ms = Some(
                env("OTEL_EXPORTER_OTLP_TIMEOUT")
                    .map(|v| v.parse())
                    .transpose()
                    .map_err(|_| invalid())?
                    .unwrap_or(3000),
            );
        }
        if c.metrics.export_interval_ms.is_none() {
            c.metrics.export_interval_ms = Some(
                env("OTEL_METRIC_EXPORT_INTERVAL")
                    .map(|v| v.parse())
                    .transpose()
                    .map_err(|_| invalid())?
                    .unwrap_or(15000),
            );
        }
        if let Some(attrs) = env("OTEL_RESOURCE_ATTRIBUTES") {
            for attr in attrs.split(',').filter(|a| !a.is_empty()) {
                let (k, v) = attr.split_once('=').ok_or_else(invalid)?;
                c.resource_attributes
                    .entry(k.trim().into())
                    .or_insert_with(|| v.trim().into());
            }
        }
        Ok(c)
    }
    pub(crate) fn validate(&self, observation: &super::ObservabilityConfig) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }
        if !cfg!(feature = "otel") {
            return Err(Error::Config(
                "OTel requires building with the otel Cargo feature".into(),
            ));
        }
        let c = self.resolved()?;
        let ratio = c.traces.sample_ratio.unwrap_or(0.1);
        if !observation.enabled
            || (!c.traces.enabled && !c.metrics.enabled)
            || (c.traces.enabled && !observation.trace_context)
            || c.protocol.as_deref() != Some("http/protobuf")
            || c.traces.sampler.as_deref() != Some("parentbased_traceidratio")
            || !ratio.is_finite()
            || !(0.0..=1.0).contains(&ratio)
            || !(1..=65536).contains(&c.traces.max_pending_spans)
            || !(1..=1024).contains(&c.traces.max_export_batch_size)
            || c.traces.max_export_batch_size > c.traces.max_pending_spans
            || !(1..=60000).contains(&c.traces.scheduled_delay_ms)
            || !(1..=60000).contains(&c.export_timeout_ms.unwrap_or(3000))
            || !(1..=60000).contains(&c.shutdown_timeout_ms)
            || !(10..=60000).contains(&c.metrics.export_interval_ms.unwrap_or(15000))
            || !(1..=4096).contains(&c.metrics.max_cardinality)
            || (c.performance.generation_rates && c.performance.ttft_mode == TtftMode::Off)
            || !(64 * 1024..=64 * 1024 * 1024).contains(&c.performance.max_pending_bytes_per_lane)
            || c.performance.stream_credit_wait_ms > 100
            || c.headers.len() > 8
            || c.resource_attributes.len() > 16
            || c.service_name
                .as_ref()
                .is_none_or(|v| v.is_empty() || v.len() > 128)
            || c.resource_attributes.iter().any(|(k, v)| {
                k.is_empty()
                    || k.len() > 128
                    || v.len() > 256
                    || k.starts_with("service.")
                    || k.starts_with("telemetry.")
            })
        {
            return Err(invalid());
        }
        let mut names = std::collections::HashSet::new();
        for (k, v) in &c.headers {
            let name = http::HeaderName::from_bytes(k.as_bytes()).map_err(|_| invalid())?;
            if !names.insert(name.clone())
                || v.is_empty()
                || v.len() > 256
                || matches!(
                    name.as_str(),
                    "host"
                        | "content-type"
                        | "content-length"
                        | "content-encoding"
                        | "transfer-encoding"
                        | "connection"
                )
            {
                return Err(invalid());
            }
        }
        c.signal_endpoint(true)?;
        c.signal_endpoint(false)?;
        Ok(())
    }
    pub(crate) fn signal_endpoint(&self, traces: bool) -> Result<reqwest::Url> {
        let full = if traces {
            &self.traces_endpoint
        } else {
            &self.metrics_endpoint
        };
        let mut url = reqwest::Url::parse(
            full.as_deref()
                .unwrap_or(self.endpoint.as_deref().unwrap_or("http://127.0.0.1:4318")),
        )
        .map_err(|_| invalid())?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || url.host_str().is_none()
        {
            return Err(invalid());
        }
        let loopback = url
            .host_str()
            .and_then(|h| h.trim_matches(['[', ']']).parse::<std::net::IpAddr>().ok())
            .is_some_and(|ip| ip.is_loopback());
        if url.scheme() == "http" && !loopback && !self.allow_insecure {
            return Err(invalid());
        }
        if full.is_none() {
            let path = format!(
                "{}/v1/{}",
                url.path().trim_end_matches('/'),
                if traces { "traces" } else { "metrics" }
            );
            url.set_path(&path);
        }
        Ok(url)
    }
}
