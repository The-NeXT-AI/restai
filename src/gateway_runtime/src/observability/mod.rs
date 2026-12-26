//! Optional observation, bounded reports and asynchronous file export.
//! No per-token exporter I/O or additional shared quota work.
mod billing;
pub(crate) use billing::PreparedBilling;
pub use billing::{BillingBinding, BillingPreview, Estimate};
mod config;
#[cfg(feature = "otel")]
pub(crate) mod otel;
mod otel_config;
#[cfg(feature = "otel")]
pub use otel::{OtelSignalStatus, OtelStatus};
pub use otel_config::{
    IncomingContext, OtelConfig, OtelMetricsConfig, OtelPerformanceConfig, OtelTracesConfig,
    TtftMode,
};
mod file;
pub mod logging;
mod metrics;
mod reports;
mod trace;

pub use config::{ObservabilityConfig, OperationPrice};
pub(crate) use file::FileReporter;
pub use metrics::ExporterStatus;
pub(crate) use metrics::{Metrics, Observation, Series};
pub use reports::{ReportQueue, RequestReport};
pub use trace::TraceContext;

#[cfg(test)]
mod tests;
