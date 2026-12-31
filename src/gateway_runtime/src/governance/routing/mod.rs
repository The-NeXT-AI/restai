//! Compiled model/deployment routing with bounded admission and no dispatch replay.
mod binding;
pub mod binding_cache;
mod binding_store;
mod config;
mod credentials;
pub use credentials::{CredentialAttempt, CredentialAttempts, CredentialRank};
mod execution;
mod policy;
mod selector;
mod traffic;
pub(crate) use execution::tiered::{RoutingRequest, Schedule};
pub use traffic::*;

/// Trusted embed request extension. Restrict an unbound priority group to
/// these deployment IDs in this order. No ID can escape the model group.
/// Rotation is opt-in and only valid for interchangeable static credentials
/// on the exact same HTTP endpoint, without a separate retry policy.
#[derive(Clone, Debug)]
pub struct CredentialOrder {
    pub deployments: Vec<String>,
    pub rotate: bool,
}

pub use config::{
    BindingConfig, DeploymentConfig, DeploymentTokenLimit, ModelRoute, QuotaConfig, RoutingConfig,
    RoutingPolicyConfig,
};
pub use execution::DeploymentStatus;
pub(crate) use execution::{Lease, PreparedRouting, StateBank};
pub use selector::{Candidate, DeploymentSelector};

#[cfg(all(test, feature = "protocol-openai"))]
mod tests;

pub use policy::{
    CandidateOrder, RoutingCandidate, RoutingContext, RoutingStrategy, RoutingStrategyFactory,
};

#[cfg(all(test, feature = "protocol-openai"))]
mod binding_bench;
#[cfg(all(test, feature = "protocol-openai"))]
mod binding_tests;
