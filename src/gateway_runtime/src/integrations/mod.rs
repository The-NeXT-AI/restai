//! In-process lifecycle and native/Tower host integration.
pub(crate) mod control;
pub mod native;
pub(crate) mod tasks;
#[cfg(feature = "tower")]
pub mod tower;

use crate::{plugin, telemetry};
use serde_json::Value;
use std::collections::HashMap;
#[derive(Debug, Default, Clone)]
pub struct HostContext {
    pub metadata: HashMap<String, Value>,
}
/// Trusted extension supplied only by an authenticated in-process host, never HTTP headers.
#[derive(Debug, Clone, Copy)]
pub struct RoutingIdentity {
    pub tenant_id: u64,
    pub credential_id: u64,
}
/// Nonblocking observation; persistence and exactly-once delivery belong to the host.
pub trait Observer: Send + Sync {
    /// Select a request-local sink at admission. The sink follows the full
    /// response lifetime, including streaming after the handler has returned.
    fn for_request(&self, _extensions: &http::Extensions) -> Option<std::sync::Arc<dyn Observer>> {
        None
    }
    /// Opt into bounded per-decision and per-attempt tiered routing metadata.
    /// Like on_report, callbacks must not block.
    fn traffic_enabled(&self) -> bool {
        false
    }
    fn on_traffic(&self, _event: &crate::routing::TrafficEvent) {}
    /// Explicit opt-in avoids constructing reports for legacy finish-only observers.
    fn reports_enabled(&self) -> bool {
        false
    }
    fn on_finish(&self, _context: &plugin::RequestContext) {}
    /// Called exactly once for engine-entered requests, including early rejections. Must not block.
    fn on_report(&self, _report: telemetry::RequestReport) {}
}
pub(crate) struct NoopObserver;
impl Observer for NoopObserver {}
pub(crate) fn epoch_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
