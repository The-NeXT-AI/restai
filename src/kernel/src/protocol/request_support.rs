use super::{Content, GenerateRequest, Tool};
use crate::json::{Array, Ref};
use crate::{Error, Result};
use serde_json::Value;
use serde_json::json;

pub(super) fn base(v: Ref<'_>) -> GenerateRequest {
    GenerateRequest {
        model: v.at("model").as_str().unwrap_or_default().to_owned(),
        messages: Vec::new(),
        stream: v.at("stream").as_bool().unwrap_or(false),
        max_tokens: None,
        temperature: None,
        top_p: None,
        stop: Vec::new(),
        tools: Vec::new(),
        tool_choice: None,
        include_usage: false,
        reasoning: None,
    }
}

pub(super) fn validate(r: GenerateRequest, v: Ref<'_>) -> Result<GenerateRequest> {
    if r.max_tokens == Some(0) {
        return Err(Error::Invalid("token limit must be positive".into()));
    }
    for m in &r.messages {
        for c in &m.content {
            match c {
                Content::ToolCall {
                    id,
                    name,
                    arguments,
                } => {
                    if m.role != "assistant" {
                        return Err(Error::Invalid(
                            "tool calls must be in assistant messages".into(),
                        ));
                    }
                    if id.is_empty()
                        || id.len() > 512
                        || name.is_empty()
                        || name.len() > 256
                        || !arguments.is_object()
                    {
                        return Err(Error::Invalid(
                            "invalid tool identity/arguments (object required)".into(),
                        ));
                    }
                }
                Content::Reasoning { .. }
                | Content::RedactedThinking(_)
                | Content::ReasoningDetails(_)
                    if m.role != "assistant" =>
                {
                    return Err(Error::Invalid(
                        "reasoning must be in assistant messages".into(),
                    ));
                }
                Content::ToolResult { .. } if !["tool", "user"].contains(&m.role.as_str()) => {
                    return Err(Error::Invalid(
                        "tool results must be in tool/user messages".into(),
                    ));
                }
                _ => {}
            }
        }
    }
    if r.messages.is_empty() {
        return Err(Error::Invalid("messages must not be empty".into()));
    }
    if v.get("stream").is_some_and(|s| !s.is_boolean()) {
        return Err(Error::Invalid("stream must be boolean".into()));
    }
    Ok(r)
}

pub(super) fn tool(v: Ref<'_>, key: &str) -> Result<Tool> {
    let name = string(v, "name")?;
    if name.is_empty() || name.len() > 256 {
        return Err(Error::Invalid("tool name must have 1..=256 bytes".into()));
    }
    let description = v
        .get("description")
        .map(|v| {
            v.as_str()
                .map(str::to_owned)
                .ok_or_else(|| Error::Invalid("tool description must be string".into()))
        })
        .transpose()?
        .unwrap_or_default();
    let parameters = v
        .get(key)
        .map(Ref::to_owned)
        .unwrap_or_else(|| json!({"type":"object","properties":{}}));
    if !parameters.is_object() {
        return Err(Error::Invalid(
            "tool parameters/schema must be object".into(),
        ));
    }
    Ok(Tool {
        name,
        description,
        parameters,
    })
}
pub(super) fn unsupported(s: impl Into<String>) -> Error {
    Error::Unsupported(s.into())
}
pub(super) fn allowed(v: Ref<'_>, keys: &[&str]) -> Result<()> {
    let obj = v
        .as_object()
        .ok_or_else(|| Error::Invalid("expected JSON object".into()))?;
    for key in obj.keys() {
        if !keys.contains(&key) {
            return Err(unsupported(format!(
                "field {key}; use same-protocol passthrough or a custom adapter"
            )));
        }
    }
    Ok(())
}
#[cfg(any(feature = "protocol-openai", feature = "protocol-anthropic"))]
pub(super) fn texts(v: Ref<'_>) -> Result<Vec<Content>> {
    if let Some(s) = v.as_str() {
        return Ok(vec![Content::Text(s.to_owned())]);
    }
    if v.is_null() {
        return Ok(Vec::new());
    }
    v.as_array()
        .ok_or_else(|| Error::Invalid("content must be string/array".into()))?
        .iter()
        .map(|p| {
            if p.at("type") != "text" {
                return Err(unsupported(
                    "only text/tool content is supported for cross-protocol conversion",
                ));
            }
            allowed(p, &["type", "text"])?;
            Ok(Content::Text(string(p, "text")?))
        })
        .collect()
}
pub(super) fn opt_u64(v: Ref<'_>, key: &str) -> Result<Option<u64>> {
    v.get(key)
        .map(|n| {
            n.as_u64()
                .ok_or_else(|| Error::Invalid(format!("{key} must be unsigned integer")))
        })
        .transpose()
}
pub(super) fn opt_f64(v: Ref<'_>, key: &str) -> Result<Option<f64>> {
    v.get(key)
        .map(|n| {
            n.as_f64()
                .ok_or_else(|| Error::Invalid(format!("{key} must be number")))
        })
        .transpose()
}
pub(super) fn string(v: Ref<'_>, field: &str) -> Result<String> {
    v.at(field)
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| Error::Invalid(format!("missing/string field {field}")))
}
pub(super) fn array<'a>(v: Ref<'a>, field: &str) -> Result<Array<'a>> {
    v.at(field)
        .as_array()
        .ok_or_else(|| Error::Invalid(format!("missing/array field {field}")))
}
pub(super) fn validate_choice(v: &Value) -> Result<()> {
    if [json!("auto"), json!("none"), json!("required")].contains(v) {
        return Ok(());
    }
    allowed_owned(v, &["type", "function"])?;
    allowed_owned(&v["function"], &["name"])?;
    if v["type"] != "function" || !v["function"]["name"].is_string() {
        return Err(unsupported("tool_choice"));
    }
    Ok(())
}

pub(super) fn allowed_owned(v: &Value, keys: &[&str]) -> Result<()> {
    allowed(Ref::Compat(v), keys)
}
