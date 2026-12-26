use super::{StopReason, Usage};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum Delta {
    Start {
        id: String,
        model: String,
        usage: Usage,
    },
    Text(String),
    /// Alternative tokens belong to this exact text segment, never to a later chunk.
    TextWithLogprobs {
        text: String,
        logprobs: Vec<serde_json::Value>,
    },
    /// Provider annotations carried separately from answer text.
    Annotations(Vec<serde_json::Value>),
    Refusal(String),
    Reasoning(String),
    ReasoningSignature(String),
    ReasoningEnd,
    RedactedThinking(String),
    ReasoningDetails(Vec<serde_json::Value>),
    ToolStart {
        index: usize,
        id: String,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thought_signature: Option<String>,
    },
    ToolArguments {
        index: usize,
        json: String,
    },
    OpenaiMetadata(Box<super::OpenaiResponseMetadata>),
    Usage(Usage),
    Finish(StopReason),
    End,
    Heartbeat,
}
