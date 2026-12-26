use super::Content;
use serde::{Deserialize, Serialize};
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Usage {
    /// Total input tokens, including cache reads and writes.
    pub input: u64,
    pub output: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_input: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_output: Option<u64>,
}
impl Usage {
    pub const fn new(input: u64, output: u64) -> Self {
        Self {
            input,
            output,
            cached_input: None,
            cache_write_input: None,
            reasoning_output: None,
        }
    }
    pub fn total(self) -> u64 {
        self.input.saturating_add(self.output)
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    Stop,
    Length,
    ToolCalls,
    ContentFilter,
    PauseTurn,
    MaxMessages,
    Steered,
    ReasoningDeadlineExceeded,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Completion {
    /// Only provider-reported values. Never infer a served tier from the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openai_metadata: Option<Box<OpenaiResponseMetadata>>,
    pub id: String,
    pub model: String,
    pub content: Vec<Content>,
    pub reason: StopReason,
    pub usage: Usage,
}

/// Both OpenAI APIs report serving metadata. Moderation uses the single-result
/// Responses representation for each side of a single-choice completion.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenaiResponseMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moderation: Option<serde_json::Value>,
}
