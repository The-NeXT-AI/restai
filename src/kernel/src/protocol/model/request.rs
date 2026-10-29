use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum Content {
    Text(String),
    Media(super::media::Media),
    Refusal(String),
    /// Visible provider reasoning, never ordinary answer text. Signatures are
    /// opaque Anthropic state and must not be invented or dropped.
    Reasoning {
        text: String,
        signature: Option<String>,
    },
    RedactedThinking(String),
    /// OpenRouter's structured, potentially encrypted reasoning sequence.
    ReasoningDetails(Vec<Value>),
    ToolCall {
        id: String,
        name: String,
        arguments: Value,
    },
    ToolResult {
        id: String,
        name: Option<String>,
        result: Value,
    },
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Message {
    pub role: String,
    pub content: Vec<Content>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tool {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenerateRequest {
    /// Exact validated controls, tagged with their originating wire protocol.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<super::super::reasoning::ReasoningConfig>,
    pub model: String,
    pub messages: Vec<Message>,
    #[serde(default)]
    pub stream: bool,
    pub max_tokens: Option<u64>,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    #[serde(default)]
    pub stop: Vec<String>,
    #[serde(default)]
    pub tools: Vec<Tool>,
    pub tool_choice: Option<Value>,
    #[serde(default)]
    pub include_usage: bool,
}
