//! Optional observation, bounded reports and asynchronous file export.
//! No per-token exporter I/O or additional shared quota work.
mod config;
mod file;
pub mod logging;
mod metrics;
mod reports;
mod trace;

pub use config::ObservabilityConfig;
pub(crate) use file::FileReporter;
pub use metrics::ExporterStatus;
pub(crate) use metrics::{Metrics, Observation, Series};
pub use reports::{ReportQueue, RequestReport};
pub use trace::TraceContext;

#[cfg(test)]
mod tests;
