use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum Content {
    Text(String),
    /// Input-only boundary attached to the immediately preceding OpenAI part.
    CacheBreakpoint {
        ttl: Option<String>,
    },
    /// Alternative tokens belong to this exact text segment, never to a later chunk.
    TextWithLogprobs {
        text: String,
        logprobs: Vec<serde_json::Value>,
    },
    /// Provider annotations carried separately from answer text.
    Annotations(Vec<serde_json::Value>),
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thought_signature: Option<String>,
    },
    ToolResult {
        id: String,
        name: Option<String>,
        result: Value,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        is_error: bool,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strict: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OutputFormat {
    JsonObject,
    JsonSchema {
        name: Option<String>,
        description: Option<String>,
        schema: Value,
        strict: Option<bool>,
    },
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenerateRequest {
    /// Additional sampling and provider controls checked on both sides of conversion.
    #[serde(
        default,
        skip_serializing_if = "super::super::GenerationOptions::is_empty"
    )]
    pub generation_options: super::super::GenerationOptions,
    /// Validated shared Chat/Responses controls. Never forward arbitrary extra keys.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openai_options: Option<Value>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel_tool_calls: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_format: Option<OutputFormat>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub legacy_function_calls: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verbosity: Option<String>,
    #[serde(default)]
    pub include_usage: bool,
}

pub(crate) fn thought_signature(value: crate::json::Ref<'_>) -> crate::Result<Option<String>> {
    if value.is_null() {
        return Ok(None);
    }
    let signature = value
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 65_536)
        .filter(|s| {
            s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_'))
        })
        .ok_or_else(|| crate::Error::Invalid("invalid Google thought signature".into()))?;
    Ok(Some(signature.into()))
}
