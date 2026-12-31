//! Privacy-bounded report data and nonblocking exporter handoff.
use super::TraceContext;
use crate::{Error, Result};
use serde::Serialize;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering::Relaxed},
};

#[derive(Debug, Default, Clone, Serialize)]
pub struct RequestReport {
    pub request_id: u64,
    pub route: Arc<str>,
    pub deployment: Option<Arc<str>>,
    pub client_model: Option<Arc<str>>,
    pub upstream_model: Option<Arc<str>>,
    pub metering_model: Option<Arc<str>>,
    pub tenant_id: Option<u64>,
    pub credential_id: Option<u64>,
    pub trace: Option<TraceContext>,
    pub upstream_request_id: Option<Arc<str>>,
    pub status: u16,
    pub phase: &'static str,
    pub error: Option<&'static str>,
    pub started_unix_nanos: u64,
    pub duration_micros: u64,
    pub upstream_headers_micros: Option<u64>,
    pub first_upstream_byte_micros: Option<u64>,
    pub first_content_micros: Option<u64>,
    pub request_bytes: u64,
    pub upstream_bytes: u64,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub usage_complete: bool,
    pub byok: bool,
    pub cached_input_tokens: Option<u64>,
    pub cache_creation_input_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write_5m_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write_1h_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    /// Decimal display estimate from configured prices, never a provider settlement.
    pub estimated_cost: Option<String>,
    pub cost_currency: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub billing_preview: Option<Box<super::BillingPreview>>,
}
/// A bounded handoff for OTLP/log/analytics exporters on a host-owned task.
/// Overflow drops reports and increments a counter; it never blocks requests.
pub struct ReportQueue {
    queue: crossbeam_queue::ArrayQueue<RequestReport>,
    dropped: AtomicU64,
}
impl ReportQueue {
    pub fn new(capacity: usize) -> Result<Self> {
        if !(1..=1_000_000).contains(&capacity) {
            return Err(Error::Config("invalid report queue capacity".into()));
        }
        Ok(Self {
            queue: crossbeam_queue::ArrayQueue::new(capacity),
            dropped: AtomicU64::new(0),
        })
    }
    pub(crate) fn try_report(&self, report: RequestReport) -> bool {
        if self.queue.push(report).is_err() {
            self.record_drop();
            false
        } else {
            true
        }
    }
    pub fn pop(&self) -> Option<RequestReport> {
        self.queue.pop()
    }
    pub(crate) fn record_drop(&self) {
        self.record_drops(1);
    }
    pub(crate) fn record_drops(&self, count: usize) {
        self.dropped.fetch_add(count as u64, Relaxed);
    }
    pub fn len(&self) -> usize {
        self.queue.len()
    }
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Relaxed)
    }
}
impl crate::Observer for ReportQueue {
    fn reports_enabled(&self) -> bool {
        true
    }
    fn on_report(&self, report: RequestReport) {
        self.try_report(report);
    }
}
