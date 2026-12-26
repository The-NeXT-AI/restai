//! Bounded OTLP/HTTP transport. SDK resource/status conversions plus exact
//! gateway-owned cumulative aggregates, encoded with the official OTLP types.
//! Runs only on SDK export threads. Never reads OTEL_* or logs remote bodies.
use super::super::OtelConfig;
use crate::{Error, Result};
use opentelemetry::Context;
use opentelemetry_proto::{
    tonic::collector::{
        metrics::v1::{ExportMetricsServiceRequest, ExportMetricsServiceResponse},
        trace::v1::{ExportTraceServiceRequest, ExportTraceServiceResponse},
    },
    transform::{
        common::tonic::ResourceAttributesWithSchema,
        trace::tonic::group_spans_by_resource_and_scope,
    },
};
use opentelemetry_sdk::{
    Resource,
    error::{OTelSdkError, OTelSdkResult},
    metrics::{Temporality, data::ResourceMetrics, exporter::PushMetricExporter},
    trace::{BatchSpanProcessor, Span, SpanData, SpanExporter, SpanProcessor},
};
use prost::Message;
use std::{
    io::Read,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::SeqCst},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const MAX_REQUEST: usize = 4 * 1024 * 1024;
const MAX_RESPONSE: u64 = 64 * 1024;
fn failed() -> OTelSdkError {
    OTelSdkError::InternalFailure("OTLP export failed; inspect local OTel status".into())
}
#[derive(Debug, Default)]
pub(super) struct SignalStats {
    pub attempts: AtomicU64,
    pub succeeded: AtomicU64,
    pub failed: AtomicU64,
    pub rejected: AtomicU64,
    pub last_success: AtomicU64,
}
#[derive(Debug, Default)]
pub(super) struct Stats {
    pub pending: AtomicUsize,
    pub dropped_full: AtomicU64,
    pub dropped_closed: AtomicU64,
    pub dropped_export: AtomicU64,
    pub closed: AtomicBool,
    pub active: AtomicBool,
    pub writers: AtomicUsize,
    pub traces: SignalStats,
    pub metrics: SignalStats,
    pub deadline: Mutex<Option<Instant>>,
    pub shutdown_complete: AtomicBool,
}
impl Stats {
    pub fn signal(&self, traces: bool) -> &SignalStats {
        if traces { &self.traces } else { &self.metrics }
    }
    pub fn deadline(&self, timeout: Duration) -> Instant {
        let own = Instant::now() + timeout;
        self.deadline
            .lock()
            .ok()
            .and_then(|d| *d)
            .map_or(own, |d| d.min(own))
    }
}
struct Release {
    stats: Arc<Stats>,
    count: usize,
}
impl Drop for Release {
    fn drop(&mut self) {
        self.stats.pending.fetch_sub(self.count, SeqCst);
    }
}
#[derive(Debug)]
pub(super) struct Transport {
    client: reqwest::blocking::Client,
    traces: reqwest::Url,
    metrics: reqwest::Url,
    headers: http::HeaderMap,
    timeout: Duration,
    pub stats: Arc<Stats>,
}
impl Transport {
    pub fn build(
        c: &OtelConfig,
        secrets: &crate::config::secrets::ResolvedSecrets,
        stats: Arc<Stats>,
    ) -> Result<Self> {
        let timeout = Duration::from_millis(c.export_timeout_ms.unwrap_or(3000));
        let mut builder = reqwest::blocking::Client::builder()
            .timeout(timeout)
            .connect_timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .no_zstd();
        if let Some(path) = &c.ca_file {
            let meta = std::fs::metadata(path)
                .map_err(|_| Error::Config("cannot read OTel CA file".into()))?;
            if !meta.is_file() || meta.len() > 1024 * 1024 {
                return Err(Error::Config(
                    "OTel CA must be a regular file <= 1 MiB".into(),
                ));
            }
            let pem = std::fs::read(path)
                .map_err(|_| Error::Config("cannot read OTel CA file".into()))?;
            let certs = reqwest::Certificate::from_pem_bundle(&pem)
                .map_err(|_| Error::Config("invalid OTel CA file".into()))?;
            if certs.is_empty() {
                return Err(Error::Config("empty OTel CA file".into()));
            }
            for cert in certs {
                builder = builder.add_root_certificate(cert);
            }
        }
        let mut headers = http::HeaderMap::new();
        for (name, reference) in &c.headers {
            let name = http::HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| Error::Config("invalid OTel header".into()))?;
            let value = secrets.get(reference)?;
            if value.len() > 8192 {
                return Err(Error::Config("OTel credential too long".into()));
            }
            let mut value = http::HeaderValue::from_str(&value)
                .map_err(|_| Error::Config("invalid OTel credential".into()))?;
            value.set_sensitive(true);
            headers.insert(name, value);
        }
        let client = builder
            .build()
            .map_err(|_| Error::Config("cannot construct OTel HTTP client".into()))?;
        Ok(Self {
            client,
            traces: c.signal_endpoint(true)?,
            metrics: c.signal_endpoint(false)?,
            headers,
            timeout,
            stats,
        })
    }
    fn send<M: Message>(
        &self,
        message: &M,
        traces: bool,
        item_count: Option<u64>,
    ) -> OTelSdkResult {
        if !self.stats.active.load(SeqCst) {
            return Ok(());
        }
        let signal = self.stats.signal(traces);
        if message.encoded_len() > MAX_REQUEST {
            signal.failed.fetch_add(1, SeqCst);
            return Err(failed());
        }
        let body = bytes::Bytes::from(message.encode_to_vec());
        let deadline = self.stats.deadline(self.timeout);
        let endpoint = if traces { &self.traces } else { &self.metrics };
        for attempt in 0..3u32 {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            signal.attempts.fetch_add(1, SeqCst);
            let response = self
                .client
                .post(endpoint.clone())
                .headers(self.headers.clone())
                .header(http::header::CONTENT_TYPE, "application/x-protobuf")
                .header(http::header::ACCEPT_ENCODING, "identity")
                .timeout(remaining)
                .body(body.clone())
                .send();
            // Full jitter for connection failures and responses without Retry-After.
            // RandomState uses per-instance randomized keys without a separate RNG dependency.
            use std::hash::BuildHasher;
            let ceiling: u64 = 100 << attempt;
            let random = std::collections::hash_map::RandomState::new().hash_one(attempt);
            let mut delay = Duration::from_millis(1 + random % ceiling);
            if let Ok(response) = response {
                let status = response.status().as_u16();
                if status == 200 {
                    if !response
                        .headers()
                        .get(http::header::CONTENT_TYPE)
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(|v| {
                            v.split(';').next().is_some_and(|t| {
                                t.trim().eq_ignore_ascii_case("application/x-protobuf")
                            })
                        })
                    {
                        break;
                    }
                    if response
                        .headers()
                        .get(http::header::CONTENT_ENCODING)
                        .is_some_and(|v| v != "identity")
                        || response.content_length().is_some_and(|n| n > MAX_RESPONSE)
                    {
                        break;
                    }
                    let mut response_body = Vec::new();
                    if response
                        .take(MAX_RESPONSE + 1)
                        .read_to_end(&mut response_body)
                        .is_err()
                        || response_body.len() as u64 > MAX_RESPONSE
                    {
                        break;
                    }
                    let rejected = if traces {
                        ExportTraceServiceResponse::decode(response_body.as_slice())
                            .map(|v| v.partial_success.map_or(0, |p| p.rejected_spans))
                    } else {
                        ExportMetricsServiceResponse::decode(response_body.as_slice())
                            .map(|v| v.partial_success.map_or(0, |p| p.rejected_data_points))
                    };
                    let Ok(rejected) = rejected else {
                        break;
                    };
                    if rejected < 0 || item_count.is_some_and(|n| rejected as u64 > n) {
                        break;
                    }
                    signal.rejected.fetch_add(rejected as u64, SeqCst);
                    signal.succeeded.fetch_add(1, SeqCst);
                    signal.last_success.store(
                        SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_secs(),
                        SeqCst,
                    );
                    return Ok(()); // Partial success MUST NOT retry the accepted subset.
                }
                if !matches!(status, 429 | 502 | 503 | 504) {
                    break;
                }
                if let Some(value) = response
                    .headers()
                    .get(http::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                {
                    if let Ok(seconds) = value.parse::<u64>() {
                        delay = Duration::from_secs(seconds);
                    } else if let Ok(time) = httpdate::parse_http_date(value) {
                        delay = time.duration_since(SystemTime::now()).unwrap_or_default();
                    }
                }
            } // Network failures are retried within the same bounded deadline.
            if attempt == 2 || delay >= deadline.saturating_duration_since(Instant::now()) {
                break;
            }
            std::thread::sleep(delay);
        }
        signal.failed.fetch_add(1, SeqCst);
        Err(failed())
    }
}
#[derive(Debug)]
pub(super) struct TraceExporter {
    pub transport: Arc<Transport>,
    resource: ResourceAttributesWithSchema,
}
impl TraceExporter {
    pub fn new(transport: Arc<Transport>, resource: &Resource) -> Self {
        Self {
            transport,
            resource: resource.into(),
        }
    }
}
impl SpanExporter for TraceExporter {
    async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
        let _release = Release {
            stats: self.transport.stats.clone(),
            count: batch.len(),
        };
        let count = batch.len();
        let result = self.transport.send(
            &ExportTraceServiceRequest {
                resource_spans: group_spans_by_resource_and_scope(batch, &self.resource),
            },
            true,
            Some(count as u64),
        );
        if result.is_err() {
            self.transport
                .stats
                .dropped_export
                .fetch_add(count as u64, SeqCst);
        }
        result
    }
    fn set_resource(&mut self, resource: &Resource) {
        self.resource = resource.into();
    }
}
#[derive(Debug)]
pub(super) struct MetricExporter(pub Arc<Transport>, pub Arc<super::aggregate::Aggregates>);
impl PushMetricExporter for MetricExporter {
    async fn export(&self, metrics: &ResourceMetrics) -> OTelSdkResult {
        let mut request = ExportMetricsServiceRequest::from(metrics);
        self.1.append(&mut request);
        self.0.send(&request, false, None)
    }
    fn force_flush(&self) -> OTelSdkResult {
        Ok(())
    }
    fn shutdown_with_timeout(&self, _timeout: Duration) -> OTelSdkResult {
        Ok(())
    }
    fn temporality(&self) -> Temporality {
        Temporality::Cumulative
    }
}
#[derive(Debug)]
pub(super) struct BudgetedProcessor {
    pub inner: BatchSpanProcessor,
    pub stats: Arc<Stats>,
    pub capacity: usize,
}
impl SpanProcessor for BudgetedProcessor {
    fn on_start(&self, _span: &mut Span, _cx: &Context) {}
    fn on_end(&self, span: SpanData) {
        self.stats.writers.fetch_add(1, SeqCst);
        if self.stats.closed.load(SeqCst) {
            self.stats.dropped_closed.fetch_add(1, SeqCst);
        } else if self
            .stats
            .pending
            .fetch_update(SeqCst, SeqCst, |n| (n < self.capacity).then_some(n + 1))
            .is_err()
        {
            self.stats.dropped_full.fetch_add(1, SeqCst);
        } else {
            self.inner.on_end(span);
        }
        self.stats.writers.fetch_sub(1, SeqCst);
    }
    fn force_flush(&self) -> OTelSdkResult {
        self.inner.force_flush()
    }
    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.stats.closed.store(true, SeqCst);
        let deadline = Instant::now() + timeout;
        while self.stats.writers.load(SeqCst) != 0 {
            if Instant::now() >= deadline {
                return Err(failed());
            }
            std::thread::yield_now();
        }
        self.inner
            .shutdown_with_timeout(deadline.saturating_duration_since(Instant::now()))
    }
    fn set_resource(&mut self, resource: &Resource) {
        self.inner.set_resource(resource);
    }
}
