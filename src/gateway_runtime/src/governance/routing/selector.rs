//! Trusted native selection contract; invoked once per logical request.
/// One invocation per logical request, never per SSE event. A selector chooses
/// a starting point; the engine performs bounded admission/fallback itself.
/// Implementations are trusted, nonblocking native code. `candidates` is <=64.
pub trait DeploymentSelector: Send + Sync {
    fn name(&self) -> &str;
    fn select(&self, candidates: &[Candidate<'_>], sequence: u64) -> usize;
}
#[derive(Clone, Copy)]
pub struct Candidate<'a> {
    pub id: &'a str,
    pub weight: u32,
    pub inflight: usize,
}
