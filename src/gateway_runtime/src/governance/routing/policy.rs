//! Versioned native strategy contract; legacy selectors retain their start-index semantics.
use crate::{Error, Result};
use smallvec::SmallVec;
use std::sync::Arc;

pub struct RoutingContext<'a> {
    pub model: &'a str,
    pub identity: Option<(u64, u64)>,
    pub sequence: u64,
}
#[derive(Clone, Copy)]
pub struct RoutingCandidate<'a> {
    pub id: &'a str,
    pub weight: u32,
    pub inflight: usize,
    pub max_inflight: usize,
    pub protocol: &'a str,
}
#[derive(Default)]
pub struct CandidateOrder {
    indices: SmallVec<[usize; 64]>,
    seen: u64,
}
impl CandidateOrder {
    pub fn push(&mut self, index: usize) -> Result<()> {
        if index >= 64 || self.seen & (1u64 << index) != 0 {
            return Err(Error::Plugin("duplicate/oversized routing order".into()));
        }
        self.seen |= 1u64 << index;
        self.indices.push(index);
        Ok(())
    }
    pub(crate) fn indices(&self) -> &[usize] {
        &self.indices
    }
}
/// Trusted, bounded, nonblocking native code; no invocation on binding hits or SSE events.
pub trait RoutingStrategy: Send + Sync {
    fn rank(
        &self,
        context: &RoutingContext<'_>,
        candidates: &[RoutingCandidate<'_>],
        output: &mut CandidateOrder,
    ) -> Result<()>;
}
pub trait RoutingStrategyFactory: Send + Sync {
    fn name(&self) -> &str;
    fn prepare(&self, options: &serde_json::Value) -> Result<Arc<dyn RoutingStrategy>>;
}
