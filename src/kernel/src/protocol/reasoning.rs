//! Reasoning is not answer text. Native controls round-trip exactly.
//! Cross-protocol conversion carries portable preferences and leaves unsupported
//! tuning to the upstream default.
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
#[cfg(feature = "protocol-gemini")]
pub(super) fn interactions(g: Ref<'_>) -> Result<Option<ReasoningConfig>> {
    // Both Google APIs use the same levels. Use GenerateContent as the
    // canonical spelling so visibility survives a round trip.
    let mut config = json!({});
    if let Some(level) = g.get("thinking_level").filter(|v| !v.is_null()) {
        let Some(level @ ("minimal" | "low" | "medium" | "high" | "xhigh")) = level.as_str() else {
            return Err(invalid("invalid thinking_level"));
        };
        config["thinkingConfig"]["thinkingLevel"] = json!(level.to_ascii_uppercase());
    }
    if let Some(summary) = g.get("thinking_summaries").filter(|v| !v.is_null()) {
        config["thinkingConfig"]["includeThoughts"] = match summary.as_str() {
            Some("auto") => json!(true),
            Some("none") => json!(false),
            _ => return Err(invalid("invalid thinking_summaries")),
        };
    }
    decode(Ref::Compat(&config), "gemini", &["thinkingConfig"])
}

pub(super) fn decode(v: Ref<'_>, protocol: &str, keys: &[&str]) -> Result<Option<ReasoningConfig>> {
    let mut options = serde_json::Map::new();
    for &key in keys {
        let Some(value) = v.get(key).filter(|v| !v.is_null()) else {
            continue;
        };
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
                    !matches!(
                        d.as_str(),
                        Some("summarized" | "omitted" | "updates" | "titles")
                    )
                }) {
                    return Err(invalid("invalid thinking.display"));
                }
            }
            "output_config" => {
                allowed(value, &["effort", "format"])?;
                if let Some(e) = value.get("effort").filter(|v| !v.is_null()) {
                    effort(e)?;
                    options.insert(key.into(), serde_json::json!({"effort":e.to_owned()}));
                }
                continue;
            }
            "reasoning" => {
                let keys: &[&str] = if protocol == "openai-responses" {
                    &["effort", "summary", "generate_summary", "context"]
                } else {
                    &["effort", "max_tokens", "enabled", "exclude"]
                };
                allowed(value, keys)?;
                if let Some(e) = value.get("effort").filter(|v| !v.is_null()) {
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
                for key in ["summary", "generate_summary"] {
                    if value.get(key).is_some_and(|s| {
                        !s.is_null() && !matches!(s.as_str(), Some("auto" | "concise" | "detailed"))
                    }) {
                        return Err(invalid("invalid reasoning summary"));
                    }
                }
                if !value.at("summary").is_null() && !value.at("generate_summary").is_null() {
                    return Err(invalid("conflicting summary and generate_summary"));
                }
                if value
                    .get("context")
                    .filter(|s| !s.is_null())
                    .is_some_and(|s| {
                        !matches!(s.as_str(), Some("auto" | "current_turn" | "all_turns"))
                    })
                {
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
                                | "XHIGH"
                                | "xhigh"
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
        let mut field = value.to_owned();
        if key == "reasoning" && protocol == "openai-responses" {
            if let Some(old) = field
                .as_object_mut()
                .unwrap()
                .remove("generate_summary")
                .filter(|s| !s.is_null())
            {
                field["summary"] = old;
            }
        }
        options.insert(key.into(), field);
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
    let options = &config.options;
    let thinking = &options["thinking"];
    let reasoning = &options["reasoning"];
    let gemini = &options["thinkingConfig"];
    let shared_thinking = matches!(config.protocol.as_str(), "openai" | "anthropic")
        && matches!(target, "openai" | "anthropic");

    // Context scope and retention controls cannot become ordinary effort hints.
    if thinking.get("clear_thinking").is_some()
        || thinking.get("keep").is_some()
        || reasoning
            .get("context")
            .is_some_and(|c| !c.is_null() && c != "auto")
        || reasoning.get("summary").is_some_and(|s| {
            !s.is_null()
                && !(s == "auto"
                    && matches!(target, "gemini" | "gemini-interactions" | "anthropic"))
        })
        || thinking["display"] == "titles"
    {
        return Err(unsupported());
    }

    let level = options["reasoning_effort"]
        .as_str()
        .or_else(|| options["output_config"]["effort"].as_str())
        .or_else(|| reasoning["effort"].as_str())
        .or_else(|| match gemini["thinkingLevel"].as_str()? {
            "MINIMAL" | "minimal" => Some("minimal"),
            "LOW" | "low" => Some("low"),
            "MEDIUM" | "medium" => Some("medium"),
            "HIGH" | "high" => Some("high"),
            "XHIGH" | "xhigh" => Some("xhigh"),
            _ => None,
        });
    let disabled = thinking["type"] == "disabled"
        || options["enable_thinking"] == false
        || reasoning["enabled"] == false
        || gemini["thinkingBudget"] == 0;
    let budget = thinking["budget_tokens"]
        .as_u64()
        .or_else(|| options["thinking_budget"].as_u64())
        .or_else(|| reasoning["max_tokens"].as_u64())
        .or_else(|| gemini["thinkingBudget"].as_u64())
        .filter(|budget| *budget > 0);
    let level = if disabled {
        None
    } else {
        level.or_else(|| {
            if shared_thinking && thinking.get("budget_tokens").is_some() {
                return None;
            }
            budget.map(effort_for_budget)
        })
    };

    let summarized = gemini["includeThoughts"] == true
        || reasoning["summary"] == "auto"
        || thinking["display"] == "summarized";
    let hidden = matches!(thinking["display"].as_str(), Some("omitted"))
        || reasoning["exclude"] == true
        || gemini["includeThoughts"] == false;
    match target {
        "openai" | "anthropic" => {
            if target == "anthropic" && level == Some("none") {
                v["thinking"] = json!({"type": "disabled"});
            } else if shared_thinking && !thinking.is_null() {
                v["thinking"] = thinking.clone();
            } else if target == "anthropic" && disabled {
                v["thinking"] = json!({"type": "disabled"});
            }
            if target == "anthropic" && !disabled && level != Some("none") && (hidden || summarized)
            {
                if v["thinking"].is_null() {
                    v["thinking"] = json!({"type":"adaptive"});
                }
                v["thinking"]["display"] = json!(if hidden { "omitted" } else { "summarized" });
            }
            if hidden && !disabled && level != Some("none") && v["thinking"]["display"] != "omitted"
            {
                return Err(unsupported());
            }
            if let Some(level) = level {
                if target == "openai" {
                    v["reasoning_effort"] = json!(level);
                } else if let Some(level) = anthropic_effort(level) {
                    v["output_config"] = json!({"effort": level});
                }
            }
        }
        "openai-responses" => {
            // Legacy off switches are optional hints. Responses deployments can
            // require reasoning and reject "none"; an explicit effort remains
            // available to clients and provider-specific routing policies.
            // Responses returns no reasoning summary unless explicitly requested.
            if summarized && !hidden && !disabled && level != Some("none") {
                v["reasoning"]["summary"] = json!("auto");
            }
            if let Some(level) = level.filter(|level| *level != "auto") {
                let level = if level == "ultra" { "max" } else { level };
                v["reasoning"]["effort"] = json!(level);
            }
        }
        "gemini" | "gemini-interactions" => {
            let visible = if hidden {
                Some(false)
            } else if summarized {
                Some(true)
            } else {
                None
            };
            if target == "gemini-interactions" {
                if gemini.get("thinkingBudget").is_some_and(|b| b != -1) {
                    return Err(unsupported());
                }
                if let Some(level) = level.and_then(gemini_effort) {
                    v["generation_config"]["thinking_level"] = json!(level.to_ascii_lowercase());
                }
                if let Some(show) = visible {
                    v["generation_config"]["thinking_summaries"] =
                        json!(if show { "auto" } else { "none" });
                }
            } else {
                if let Some(level) = level.and_then(gemini_effort) {
                    v["generationConfig"]["thinkingConfig"]["thinkingLevel"] = json!(level);
                }
                if let Some(show) = visible {
                    v["generationConfig"]["thinkingConfig"]["includeThoughts"] = json!(show);
                }
            }
        }
        _ => return Err(unsupported()),
    }
    Ok(())
}

pub(super) fn effort_for_budget(budget: u64) -> &'static str {
    // Effort is a hint, not an output-token cap. Keep the caller's separate cap.
    match budget {
        0..=4_095 => "low",
        4_096..=16_383 => "medium",
        16_384..=32_767 => "high",
        _ => "xhigh",
    }
}

#[cfg(any(
    feature = "protocol-openai",
    feature = "protocol-anthropic",
    feature = "protocol-gemini"
))]
fn anthropic_effort(level: &str) -> Option<&str> {
    match level {
        "minimal" | "low" => Some("low"),
        "medium" | "high" => Some(level),
        "xhigh" | "max" | "ultra" => Some("max"),
        _ => None,
    }
}

#[cfg(any(
    feature = "protocol-openai",
    feature = "protocol-anthropic",
    feature = "protocol-gemini"
))]
fn gemini_effort(level: &str) -> Option<&'static str> {
    match level {
        "minimal" => Some("MINIMAL"),
        "low" => Some("LOW"),
        "medium" => Some("MEDIUM"),
        "high" => Some("HIGH"),
        "xhigh" | "max" | "ultra" => Some("XHIGH"),
        _ => None,
    }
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

#[cfg(feature = "protocol-openai")]
pub(super) fn modern_openai_token_limit(model: &str) -> bool {
    let model = model.rsplit('/').next().unwrap_or_default();
    matches!(model.split('-').next(), Some("o1" | "o3" | "o4"))
        || model.starts_with("gpt-5")
        || model.starts_with("gpt-6")
}

#[cfg(feature = "protocol-openai")]
pub(super) fn normalize_openai_sampling(model: &str, protocol: &str, body: &mut Value) {
    let model = model.rsplit('/').next().unwrap_or_default();
    let effort = if protocol == "openai-responses" {
        &body["reasoning"]["effort"]
    } else {
        &body["reasoning_effort"]
    };
    let requires_default_sampling = matches!(model.split('-').next(), Some("o1" | "o3" | "o4"))
        || ["gpt-5.1", "gpt-5.2", "gpt-5.4"].iter().any(|family| {
            model == *family
                || model
                    .strip_prefix(family)
                    .is_some_and(|rest| rest.starts_with('-'))
        });
    if requires_default_sampling && effort != "none" {
        let values = body.as_object_mut().expect("request object");
        values.remove("temperature");
        values.remove("top_p");
    }
}
