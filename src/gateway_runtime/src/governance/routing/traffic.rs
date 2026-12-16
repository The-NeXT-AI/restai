//! Bounded request-level routing API. Only the gateway can admit or dispatch a target.
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    Order,
    Subset,
    Reject,
    RetryLimit,
    Observe,
}

pub struct PolicyScope<'a> {
    pub path: &'a str,
    pub model: &'a str,
    pub deployments: &'a [String],
    pub tiers: &'a [u8],
    pub capabilities: &'a [Capability],
}
pub trait TrafficPolicyFactory: Send + Sync {
    fn name(&self) -> &str;
    fn capabilities(&self) -> &[Capability];
    fn prepare(
        &self,
        scope: &PolicyScope<'_>,
        options: &serde_json::Value,
    ) -> Result<Arc<dyn TrafficPolicy>>;
}

#[derive(Clone, Copy, Serialize)]
pub struct PlanCandidate<'a> {
    pub id: &'a str,
    pub tier: u8,
    pub protocol: &'a str,
    pub weight: u32,
    pub inflight: usize,
    pub max_inflight: usize,
    pub circuit: &'static str,
}

/// Candidates are already in default order. Return indices into this slice only.
#[derive(Serialize)]
pub struct PlanInput<'a> {
    pub model: &'a str,
    pub path: &'a str,
    pub stream: bool,
    pub bucket: u16,
    pub session_bucket: bool,
    pub remaining_ms: u64,
    pub max_attempts: u16,
    pub candidates: &'a [PlanCandidate<'a>],
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectKind {
    Maintenance,
    Throttled,
}
#[derive(Debug, Clone, Copy)]
pub enum Decision {
    UseDefault,
    Apply,
    Reject(RejectKind),
}

#[derive(Default)]
pub struct PlanBuilder {
    pub(crate) order: super::CandidateOrder,
    pub(crate) attempts: Option<u16>,
    pub(crate) invalid: bool,
}
impl PlanBuilder {
    pub fn push(&mut self, index: usize) -> Result<()> {
        let result = self.order.push(index);
        self.invalid |= result.is_err();
        result
    }
    pub fn max_attempts(&mut self, limit: u16) -> Result<()> {
        if limit == 0 || self.attempts.replace(limit).is_some() {
            self.invalid = true;
            return Err(Error::Plugin("invalid attempt cap".into()));
        }
        Ok(())
    }
}

pub trait TrafficPolicy: Send + Sync {
    /// Trusted synchronous code, called once. Must not block.
    fn plan(&self, input: &PlanInput<'_>, out: &mut PlanBuilder) -> Result<Decision>;
    fn observe(&self, _event: &TrafficEvent) {}
    /// Isolated runtimes may instead submit owned work to their bounded executor.
    #[doc(hidden)]
    fn deferred(
        &self,
        _input: &PlanInput<'_>,
    ) -> Option<futures_util::future::BoxFuture<'static, Result<(Decision, PlanBuilder)>>> {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrafficStage {
    Decision,
    AttemptEnd,
    RequestEnd,
}
#[derive(Debug, Clone)]
pub struct TrafficEvent {
    pub policy: Arc<str>,
    pub model: Arc<str>,
    pub generation: u64,
    pub sequence: u64,
    pub stage: TrafficStage,
    pub deployment: Option<Arc<str>>,
    pub tier: Option<u8>,
    pub outcome: &'static str,
    pub attempt: u16,
    pub skipped: u8,
    pub elapsed: std::time::Duration,
}
