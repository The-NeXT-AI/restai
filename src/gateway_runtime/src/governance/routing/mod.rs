//! Compiled model/deployment routing with bounded admission and no dispatch replay.
mod config;
mod execution;
mod selector;

pub use config::{DeploymentConfig, DeploymentTokenLimit, ModelRoute, QuotaConfig, RoutingConfig};
pub use execution::DeploymentStatus;
pub(crate) use execution::{Lease, PreparedRouting, StateBank};
pub use selector::{Candidate, DeploymentSelector};

#[cfg(all(test, feature = "protocol-openai"))]
mod tests;
