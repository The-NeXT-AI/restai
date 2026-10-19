//! Portable request/response and cumulative billing snapshots.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    Created,
    Prepared,
    Receiving,
    Completed,
    Failed,
    Cancelled,
}
impl SessionState {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreparedRequest {
    pub method: String,
    pub url: String,
    /// Protocol headers only; no API keys, Authorization, cookies or user headers.
    pub headers: BTreeMap<String, String>,
    pub body: String,
    pub stream: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponseHead {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub stream: bool,
}
/// String counters preserve u64 precision across JavaScript and JSON FFI.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct UsageSnapshot {
    pub input_tokens: Option<String>,
    pub output_tokens: Option<String>,
    pub cached_input_tokens: Option<String>,
    pub cache_creation_input_tokens: Option<String>,
    pub total_tokens: Option<String>,
    pub estimated_amount: Option<String>,
    pub currency: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BillingSnapshot {
    pub request_id: String,
    pub upstream_protocol: String,
    pub state: SessionState,
    pub usage: UsageSnapshot,
    pub usage_observed: bool,
    pub stream_terminated: bool,
    /// Always false. Browser/device observations are not trusted charge records.
    pub authoritative: bool,
    pub revision: String,
}
