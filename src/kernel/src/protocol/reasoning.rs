//! Reasoning is not answer text. Native controls round-trip exactly; only
//! explicitly equivalent controls cross wire protocols. No inferred budgets.
use crate::{Error, Result, json::Ref};
use serde::{Deserialize, Serialize};
use serde_json::Value;
#[cfg(any(
    feature = "protocol-openai",
    feature = "protocol-anthropic",
    feature = "protocol-gemini"
))]
use serde_json::json;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReasoningConfig {
    pub protocol: String,
    pub options: Value,
}
// Keep capability validation independent of compiled adapters: paid-request
// proof must not accept malformed controls in a single/no-protocol build.
fn allowed(v: Ref<'_>, keys: &[&str]) -> Result<()> {
    let object = v
        .as_object()
        .ok_or_else(|| invalid("reasoning controls must be object"))?;
    if object.keys().any(|key| !keys.contains(&key)) {
        return Err(unsupported());
    }
    Ok(())
}
fn invalid(s: &str) -> Error {
    Error::Invalid(s.into())
}
fn unsupported() -> Error {
    Error::Unsupported("reasoning controls have no lossless target mapping; use native protocol or a provider adapter".into())
}
pub(super) fn decode(v: Ref<'_>, protocol: &str, keys: &[&str]) -> Result<Option<ReasoningConfig>> {
    let mut options = serde_json::Map::new();
    for &key in keys {
        let Some(value) = v.get(key) else { continue };
        match key {
            "reasoning_effort" => {
                effort(value)?;
            }
            "reasoning_split" | "enable_thinking" => {
                if !value.is_boolean() {
                    return Err(invalid("reasoning switch must be boolean"));
                }
            }
            "thinking_budget" => {
                if value.as_u64().is_none() {
                    return Err(invalid("thinking_budget must be unsigned integer"));
                }
            }
            "thinking" => {
                allowed(
                    value,
                    &["type", "budget_tokens", "display", "clear_thinking", "keep"],
                )?;
                if !matches!(
                    value.at("type").as_str(),
                    Some("enabled" | "disabled" | "adaptive" | "between_tools")
                ) {
                    return Err(invalid("invalid thinking.type"));
                }
                if value
                    .get("budget_tokens")
                    .is_some_and(|n| n.as_u64().is_none_or(|n| n == 0))
                {
                    return Err(invalid("thinking.budget_tokens must be positive"));
                }
                if value.get("clear_thinking").is_some_and(|b| !b.is_boolean()) {
                    return Err(invalid("thinking.clear_thinking must be boolean"));
                }
                if value
                    .get("keep")
                    .is_some_and(|s| !s.is_null() && s.as_str() != Some("all"))
                {
                    return Err(invalid("thinking.keep must be null or all"));
                }
                if value.get("display").is_some_and(|d| {
                    !matches!(d.as_str(), Some("summarized" | "omitted" | "updates"))
                }) {
                    return Err(invalid("invalid thinking.display"));
                }
            }
            "output_config" => {
                allowed(value, &["effort"])?;
                if let Some(e) = value.get("effort") {
                    effort(e)?;
                }
            }
            "reasoning" => {
                let keys: &[&str] = if protocol == "openai-responses" {
                    &["effort", "summary", "context"]
                } else {
                    &["effort", "max_tokens", "enabled", "exclude"]
                };
                allowed(value, keys)?;
                if let Some(e) = value.get("effort") {
                    effort(e)?;
                }
                for k in ["enabled", "exclude"] {
                    if value.get(k).is_some_and(|b| !b.is_boolean()) {
                        return Err(invalid("reasoning flag must be boolean"));
                    }
                }
                if value
                    .get("max_tokens")
                    .is_some_and(|n| n.as_u64().is_none_or(|n| n == 0))
                {
                    return Err(invalid("reasoning.max_tokens must be positive"));
                }
                if value
                    .get("summary")
                    .is_some_and(|s| !matches!(s.as_str(), Some("auto" | "concise" | "detailed")))
                {
                    return Err(invalid("invalid reasoning.summary"));
                }
                if value.get("context").is_some_and(|s| {
                    !matches!(s.as_str(), Some("auto" | "current_turn" | "all_turns"))
                }) {
                    return Err(invalid("invalid reasoning.context"));
                }
            }
            "thinkingConfig" => {
                allowed(
                    value,
                    &["includeThoughts", "thinkingBudget", "thinkingLevel"],
                )?;
                if value
                    .get("includeThoughts")
                    .is_some_and(|b| !b.is_boolean())
                {
                    return Err(invalid("includeThoughts must be boolean"));
                }
                if value
                    .get("thinkingBudget")
                    .is_some_and(|n| n.to_owned().as_i64().is_none_or(|n| n < -1))
                {
                    return Err(invalid("invalid thinkingBudget"));
                }
                if value.get("thinkingLevel").is_some_and(|s| {
                    !matches!(
                        s.as_str(),
                        Some(
                            "THINKING_LEVEL_UNSPECIFIED"
                                | "MINIMAL"
                                | "LOW"
                                | "MEDIUM"
                                | "HIGH"
                                | "minimal"
                                | "low"
                                | "medium"
                                | "high"
                        )
                    )
                }) {
                    return Err(invalid("invalid thinkingLevel"));
                }
            }
            _ => return Err(unsupported()),
        }
        options.insert(key.into(), value.to_owned());
    }
    if options.is_empty() {
        Ok(None)
    } else {
        Ok(Some(ReasoningConfig {
            protocol: protocol.into(),
            options: Value::Object(options),
        }))
    }
}
fn effort(v: Ref<'_>) -> Result<()> {
    if v.as_str().is_none_or(|s| {
        ![
            "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra", "auto",
        ]
        .contains(&s)
    }) {
        return Err(invalid("invalid reasoning effort"));
    }
    Ok(())
}
#[cfg(any(
    feature = "protocol-openai",
    feature = "protocol-anthropic",
    feature = "protocol-gemini"
))]
pub(super) fn encode(config: &Option<ReasoningConfig>, target: &str, v: &mut Value) -> Result<()> {
    let Some(config) = config else { return Ok(()) };
    let keys: &[&str] = match config.protocol.as_str() {
        "openai" => &[
            "thinking",
            "reasoning_effort",
            "reasoning_split",
            "enable_thinking",
            "thinking_budget",
            "reasoning",
        ],
        "anthropic" => &["thinking", "output_config"],
        "openai-responses" => &["reasoning"],
        "gemini" => &["thinkingConfig"],
        _ => return Err(unsupported()),
    };
    // Validate custom canonical/JS adapter data too, not just decoded requests.
    allowed(Ref::Compat(&config.options), keys)?;
    decode(Ref::Compat(&config.options), &config.protocol, keys)?;
    if config.protocol == target {
        let destination = if target == "gemini" {
            &mut v["generationConfig"]
        } else {
            v
        };
        let destination = destination.as_object_mut().ok_or_else(unsupported)?;
        destination.extend(config.options.as_object().ok_or_else(unsupported)?.clone());
        return Ok(());
    }
    if ["openai", "anthropic"].contains(&config.protocol.as_str())
        && ["openai", "anthropic"].contains(&target)
    {
        let options = config.options.as_object().ok_or_else(unsupported)?;
        if options
            .keys()
            .all(|k| ["thinking", "reasoning_effort", "output_config"].contains(&k.as_str()))
        {
            if let Some(thinking) = options.get("thinking") {
                if thinking.as_object().is_none_or(|o| {
                    o.keys()
                        .any(|k| ["clear_thinking", "keep"].contains(&k.as_str()))
                }) {
                    return Err(unsupported());
                }
                v["thinking"] = thinking.clone();
            }
            let effort = options
                .get("reasoning_effort")
                .or_else(|| options.get("output_config").and_then(|c| c.get("effort")));
            if let Some(e) = effort {
                if target == "anthropic"
                    && !["low", "medium", "high", "max"].contains(&e.as_str().unwrap_or(""))
                {
                    return Err(unsupported());
                }
                if target == "anthropic" {
                    v["output_config"] = json!({"effort":e});
                } else {
                    v["reasoning_effort"] = e.clone();
                }
            }
            return Ok(());
        }
    }
    // Effort is shared by Chat, Messages output_config, and Responses. Budget,
    // display, retention, and encrypted reasoning controls are NOT equivalent.
    let options = config.options.as_object().ok_or_else(unsupported)?;
    let effort = match config.protocol.as_str() {
        "openai" if options.len() == 1 => options.get("reasoning_effort"),
        "anthropic" if options.len() == 1 => {
            options.get("output_config").and_then(|v| v.get("effort"))
        }
        "openai-responses" if options.len() == 1 => options
            .get("reasoning")
            .filter(|v| v.as_object().is_some_and(|o| o.len() == 1))
            .and_then(|v| v.get("effort")),
        _ => None,
    }
    .ok_or_else(unsupported)?;
    match target {
        "openai" => v["reasoning_effort"] = effort.clone(),
        "anthropic" => {
            if !["low", "medium", "high", "max"].contains(&effort.as_str().unwrap_or("")) {
                return Err(unsupported());
            }
            v["output_config"] = json!({"effort":effort});
        }
        "openai-responses" => v["reasoning"] = json!({"effort":effort}),
        _ => return Err(unsupported()),
    }
    Ok(())
}

#[cfg(feature = "protocol-openai")]
pub(super) fn chat_content(v: Ref<'_>, out: &mut Vec<super::Content>) -> Result<()> {
    use super::Content;
    // Aliases must not silently duplicate or overwrite one another.
    let a = v.get("reasoning_content").filter(|v| !v.is_null());
    let b = v.get("reasoning").filter(|v| !v.is_null());
    if a.is_some() && b.is_some() && a.map(Ref::to_owned) != b.map(Ref::to_owned) {
        return Err(invalid("conflicting reasoning aliases"));
    }
    if let Some(text) = a.or(b) {
        out.push(Content::Reasoning {
            text: text
                .as_str()
                .ok_or_else(|| invalid("reasoning_content must be string"))?
                .into(),
            signature: None,
        });
    }
    if let Some(details) = v.get("reasoning_details").filter(|v| !v.is_null()) {
        let details = details
            .as_array()
            .ok_or_else(|| invalid("reasoning_details must be array"))?;
        if details.iter().any(|d| !d.is_object()) {
            return Err(invalid("reasoning detail must be object"));
        }
        out.push(Content::ReasoningDetails(
            details.iter().map(Ref::to_owned).collect(),
        ));
    }
    Ok(())
}
#[cfg(feature = "protocol-openai")]
pub(super) fn chat_fields(content: &[super::Content]) -> Result<Value> {
    let mut text: Option<String> = None;
    let mut details: Option<Vec<Value>> = None;
    for part in content {
        match part {
            super::Content::Reasoning { text: fragment, signature: None } => text.get_or_insert_with(String::new).push_str(fragment),
            super::Content::ReasoningDetails(items) => details.get_or_insert_with(Vec::new).extend(items.iter().cloned()),
            super::Content::Reasoning { signature: Some(_), .. } | super::Content::RedactedThinking(_) => return Err(Error::Unsupported("signed/redacted thinking requires native Messages; Chat has no equivalent signature field".into())),
            _ => {},
        }
    }
    let mut fields = json!({});
    if let Some(text) = text {
        fields["reasoning_content"] = json!(text);
    }
    if let Some(details) = details {
        fields["reasoning_details"] = json!(details);
    }
    Ok(fields)
}
