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
