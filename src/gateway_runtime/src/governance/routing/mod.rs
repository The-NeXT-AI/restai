//! Compiled model/deployment routing with bounded admission and no dispatch replay.
mod binding;
pub mod binding_cache;
mod binding_store;
mod config;
mod execution;
mod policy;
mod selector;
mod traffic;
pub(crate) use execution::tiered::{RoutingRequest, Schedule};
pub use traffic::*;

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
