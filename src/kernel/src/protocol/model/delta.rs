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
    },
    ToolArguments {
        index: usize,
        json: String,
    },
    Usage(Usage),
    Finish(StopReason),
    End,
    Heartbeat,
}
