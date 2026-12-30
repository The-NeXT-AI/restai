use super::{Content, GenerateRequest, OutputFormat, Tool};
use crate::json::{Array, Ref};
use crate::{Error, Result};
use serde_json::Value;
use serde_json::json;

/// Closed subset requiring neither compatibility rewrites nor optional Chat
/// features. Keep extensions, alternate limits and structured history on the
/// general path. This is called only on an already parsed, unique-key map.
pub(super) fn plain_chat(body: &serde_json::Map<String, Value>) -> bool {
    body.keys().all(|k| {
        matches!(
            k.as_str(),
            "model" | "messages" | "stream" | "max_tokens" | "temperature" | "top_p"
        )
    }) && body.get("model").is_some_and(Value::is_string)
        && body
            .get("max_tokens")
            .is_none_or(|v| v.as_u64().is_some_and(|n| n > 0))
        && body
            .get("messages")
            .and_then(Value::as_array)
            .is_some_and(|messages| {
                messages.iter().all(|m| {
                    m.as_object().is_some_and(|o| o.len() == 2)
                        && matches!(
                            m["role"].as_str(),
                            Some("user" | "assistant" | "system" | "developer")
                        )
                        && m["content"].is_string()
                })
            })
}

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
        parallel_tool_calls: None,
        output_format: None,
        legacy_function_calls: false,
        verbosity: None,
        include_usage: false,
        openai_options: None,
        generation_options: Default::default(),
        reasoning: None,
    }
}

pub(super) fn validate(r: GenerateRequest, v: Ref<'_>) -> Result<GenerateRequest> {
    if r.max_tokens == Some(0) {
        return Err(Error::Invalid("token limit must be positive".into()));
    }
    if r.stop.len() > 64
        || r.stop
            .iter()
            .any(|stop| stop.is_empty() || stop.len() > 4096)
    {
        return Err(Error::Invalid("invalid stop sequences".into()));
    }
    for m in &r.messages {
        for c in &m.content {
            match c {
                Content::ToolCall {
                    id,
                    name,
                    arguments,
                    ..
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
        .filter(|v| !v.is_null())
        .map(|v| {
            v.as_str()
                .map(str::to_owned)
                .ok_or_else(|| Error::Invalid("tool description must be string".into()))
        })
        .transpose()?
        .unwrap_or_default();
    let parameters = v
        .get(key)
        .filter(|v| !v.is_null())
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
        strict: opt_bool(v, "strict")?,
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
            allowed(p, &["type", "text", "cache_control"])?;
            check_cache_control(p)?;
            Ok(Content::Text(string(p, "text")?))
        })
        .collect()
}
pub(super) fn opt_u64(v: Ref<'_>, key: &str) -> Result<Option<u64>> {
    v.get(key)
        .filter(|v| !v.is_null())
        .map(|n| {
            n.as_u64()
                .ok_or_else(|| Error::Invalid(format!("{key} must be unsigned integer")))
        })
        .transpose()
}
pub(super) fn opt_f64(v: Ref<'_>, key: &str) -> Result<Option<f64>> {
    v.get(key)
        .filter(|v| !v.is_null())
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

pub(super) fn opt_bool(v: Ref<'_>, key: &str) -> Result<Option<bool>> {
    v.get(key)
        .filter(|flag| !flag.is_null())
        .map(|flag| {
            flag.as_bool()
                .ok_or_else(|| Error::Invalid(format!("{key} must be boolean")))
        })
        .transpose()
}

pub(super) fn check_metadata(v: Ref<'_>) -> Result<()> {
    if v.get("metadata")
        .is_some_and(|m| !m.is_null() && !m.is_object())
    {
        return Err(Error::Invalid("metadata must be an object".into()));
    }
    Ok(())
}

pub(super) fn check_cache_control(v: Ref<'_>) -> Result<()> {
    let Some(cache) = v.get("cache_control").filter(|v| !v.is_null()) else {
        return Ok(());
    };
    allowed(cache, &["type", "ttl"])?;
    if cache.at("type") != "ephemeral"
        || cache
            .get("ttl")
            .is_some_and(|ttl| !matches!(ttl.as_str(), Some("5m" | "1h")))
    {
        return Err(Error::Invalid("invalid cache_control".into()));
    }
    Ok(())
}

pub(super) fn verbosity(v: Ref<'_>) -> Result<Option<String>> {
    if v.is_null() {
        return Ok(None);
    }
    v.as_str()
        .filter(|s| matches!(*s, "low" | "medium" | "high"))
        .map(|s| Some(s.to_owned()))
        .ok_or_else(|| Error::Invalid("verbosity must be low, medium or high".into()))
}

pub(super) fn schema_format(schema: Ref<'_>, descriptor: Ref<'_>) -> Result<OutputFormat> {
    if !schema.is_object() {
        return Err(Error::Invalid(
            "output JSON schema must be an object".into(),
        ));
    }
    let optional_string = |key| {
        descriptor
            .get(key)
            .filter(|v| !v.is_null())
            .map(|_| string(descriptor, key))
            .transpose()
    };
    Ok(OutputFormat::JsonSchema {
        name: optional_string("name")?,
        description: optional_string("description")?,
        schema: schema.to_owned(),
        strict: opt_bool(descriptor, "strict")?,
    })
}

pub(super) fn decode_format(v: Ref<'_>, chat: bool) -> Result<Option<OutputFormat>> {
    if v.is_null() {
        return Ok(None);
    }
    match v.at("type").as_str() {
        Some("text" | "json_object") => {
            allowed(v, &["type"])?;
            Ok((v.at("type") == "json_object").then_some(OutputFormat::JsonObject))
        }
        Some("json_schema") => {
            let descriptor = if chat {
                allowed(v, &["type", "json_schema"])?;
                allowed(
                    v.at("json_schema"),
                    &["name", "description", "schema", "strict"],
                )?;
                v.at("json_schema")
            } else {
                allowed(v, &["type", "name", "description", "schema", "strict"])?;
                v
            };
            schema_format(descriptor.at("schema"), descriptor).map(Some)
        }
        _ => Err(unsupported("unknown structured output format")),
    }
}

pub(super) fn encode_openai_format(format: &OutputFormat, chat: bool) -> Value {
    match format {
        OutputFormat::JsonObject => json!({"type":"json_object"}),
        OutputFormat::JsonSchema {
            name,
            description,
            schema,
            strict,
        } => {
            let mut descriptor = json!({
                "name": name.as_deref().unwrap_or("response"),
                "schema": schema,
            });
            if let Some(description) = description {
                descriptor["description"] = json!(description);
            }
            if let Some(strict) = strict {
                descriptor["strict"] = json!(strict);
            }
            if chat {
                json!({"type":"json_schema","json_schema":descriptor})
            } else {
                descriptor["type"] = json!("json_schema");
                descriptor
            }
        }
    }
}

pub(super) fn restrict_tools(r: &mut GenerateRequest, mode: &str, names: &[String]) -> Result<()> {
    if names.is_empty()
        || !matches!(mode, "auto" | "required" | "any")
        || names
            .iter()
            .any(|name| !r.tools.iter().any(|tool| tool.name == *name))
    {
        return Err(Error::Invalid("invalid allowed tools".into()));
    }
    r.tools.retain(|tool| names.contains(&tool.name));
    r.tool_choice = Some(match (mode, names) {
        ("auto", _) => json!("auto"),
        (_, [name]) => json!({"type":"function","function":{"name":name}}),
        _ => json!("required"),
    });
    Ok(())
}

pub(super) fn set_openai_tool_choice(
    r: &mut GenerateRequest,
    choice: Ref<'_>,
    chat: bool,
) -> Result<()> {
    if choice.is_null() {
        return Ok(());
    }
    if choice.at("type") == "allowed_tools" {
        let subset = if chat {
            allowed(choice, &["type", "allowed_tools"])?;
            allowed(choice.at("allowed_tools"), &["mode", "tools"])?;
            choice.at("allowed_tools")
        } else {
            allowed(choice, &["type", "mode", "tools"])?;
            choice
        };
        let names = array(subset, "tools")?
            .iter()
            .map(|tool| {
                allowed(tool, &["type", "name"])?;
                if tool.at("type") != "function" {
                    return Err(unsupported("allowed provider tool"));
                }
                string(tool, "name")
            })
            .collect::<Result<Vec<_>>>()?;
        return restrict_tools(r, &string(subset, "mode")?, &names);
    }
    let canonical = if !chat && choice.is_object() {
        allowed(choice, &["type", "name"])?;
        if choice.at("type") != "function" {
            return Err(unsupported("non-function tool choice"));
        }
        json!({"type":"function","function":{"name":string(choice, "name")?}})
    } else {
        choice.to_owned()
    };
    validate_choice(&canonical)?;
    r.tool_choice = Some(canonical);
    Ok(())
}

pub(super) fn render_tool_result(value: &Value, is_error: bool) -> Value {
    if is_error {
        json!({"status":"error","output":value})
    } else {
        value.clone()
    }
}

pub(super) fn tool_result_text(value: &Value, is_error: bool) -> Result<String> {
    let plain = value.as_str().map(str::to_owned).or_else(|| {
        let parts = value.as_array()?;
        parts
            .iter()
            .map(|part| {
                if !matches!(
                    part.get("type").and_then(Value::as_str),
                    Some("text" | "input_text" | "output_text")
                ) {
                    return None;
                }
                part.get("text").and_then(Value::as_str)
            })
            .collect::<Option<Vec<_>>>()
            .map(|parts| parts.join("\n"))
    });
    if let Some(text) = plain {
        if is_error {
            return crate::json::to_string(&render_tool_result(&Value::String(text), true));
        }
        return Ok(text);
    }
    crate::json::to_string(&render_tool_result(value, is_error))
}

const OPENAI_OPTIONS: &[&str] = &[
    "metadata",
    "safety_identifier",
    "user",
    "prompt_cache_key",
    "prompt_cache_retention",
    "prompt_cache_options",
    "service_tier",
    "store",
    "stream_options",
    "moderation",
];

pub(super) fn openai_options(v: Ref<'_>) -> Result<Option<Value>> {
    check_metadata(v)?;
    let mut options = serde_json::Map::new();
    for &key in OPENAI_OPTIONS {
        let Some(value) = v.get(key).filter(|v| !v.is_null()) else {
            continue;
        };
        let valid = match key {
            "metadata" => {
                let map = value.as_object().expect("checked metadata");
                map.iter().take(17).count() <= 16
                    && map.iter().all(|(key, val)| {
                        key.chars().count() <= 64
                            && val.as_str().is_some_and(|s| s.chars().count() <= 512)
                    })
            }
            "moderation" => {
                allowed(value, &["model", "policy"])?;
                string(value, "model")?;
                if let Some(policy) = value.get("policy").filter(|p| !p.is_null()) {
                    allowed(policy, &["input", "output"])?;
                    for key in ["input", "output"] {
                        if let Some(side) = policy.get(key).filter(|s| !s.is_null()) {
                            allowed(side, &["mode"])?;
                            if !matches!(side.at("mode").as_str(), Some("score" | "block")) {
                                return Err(Error::Invalid(
                                    "invalid moderation policy mode".into(),
                                ));
                            }
                        }
                    }
                }
                true
            }
            "prompt_cache_retention" => matches!(value.as_str(), Some("in_memory" | "24h")),
            "prompt_cache_options" => {
                allowed(value, &["mode", "ttl", "prewarm", "comparison_response_id"])?;
                if opt_bool(value, "prewarm")? == Some(true)
                    || !value.at("comparison_response_id").is_null()
                {
                    return Err(unsupported(
                        "cache prewarming and comparisons require native Responses",
                    ));
                }
                let mut cache = json!({});
                if let Some(mode) = value.get("mode") {
                    if !matches!(mode.as_str(), Some("implicit" | "explicit")) {
                        return Err(Error::Invalid("invalid prompt_cache_options.mode".into()));
                    }
                    cache["mode"] = mode.to_owned();
                }
                if let Some(ttl) = value.get("ttl") {
                    if !matches!(ttl.as_str(), Some("30m" | "12h")) {
                        return Err(Error::Invalid("invalid prompt_cache_options.ttl".into()));
                    }
                    cache["ttl"] = ttl.to_owned();
                }
                options.insert(key.into(), cache);
                continue;
            }
            "service_tier" => matches!(
                value.as_str(),
                Some("auto" | "default" | "flex" | "scale" | "priority" | "fast")
            ),
            "store" => {
                if opt_bool(v, key)? == Some(true) {
                    return Err(unsupported("storage requires a native OpenAI endpoint"));
                }
                true
            }
            "stream_options" => {
                if let Some(flag) = opt_bool(value, "include_obfuscation")? {
                    options.insert(key.into(), json!({"include_obfuscation":flag}));
                }
                continue;
            }
            _ => value.as_str().is_some_and(|s| !s.is_empty()),
        };
        if !valid {
            return Err(Error::Invalid(format!("invalid OpenAI {key}")));
        }
        options.insert(key.into(), value.to_owned());
    }
    Ok((!options.is_empty()).then_some(Value::Object(options)))
}

#[cfg(feature = "protocol-openai")]
pub(super) fn write_openai_options(r: &GenerateRequest, output: &mut Value) -> Result<()> {
    let Some(options) = &r.openai_options else {
        return Ok(());
    };
    let options = Ref::Compat(options);
    allowed(options, OPENAI_OPTIONS)?;
    if let Some(stream) = options.get("stream_options") {
        allowed(stream, &["include_obfuscation"])?;
    }
    if let Some(Value::Object(options)) = openai_options(options)? {
        for (key, value) in options {
            if key == "stream_options" {
                if r.stream {
                    output["stream_options"]["include_obfuscation"] =
                        value["include_obfuscation"].clone();
                }
            } else {
                if key == "prompt_cache_options"
                    && value["ttl"] == "12h"
                    && output.get("messages").is_some()
                {
                    return Err(unsupported("12h cache TTL requires Responses"));
                }
                output[key] = value;
            }
        }
    }
    Ok(())
}

#[cfg(feature = "protocol-openai")]
pub(super) fn openai_parts(parts: crate::json::Array<'_>, role: &str) -> Result<Vec<Content>> {
    let mut result = Vec::new();
    for part in parts.iter() {
        let mut copy;
        let breakpoint = part.get("prompt_cache_breakpoint");
        let history = role == "assistant"
            && part.at("type") == "output_text"
            && !part.at("logprobs").is_null();
        let value = if breakpoint.is_some() || history {
            copy = part.to_owned();
            let obj = copy.as_object_mut().expect("part with fields");
            obj.remove("prompt_cache_breakpoint");
            if history {
                // Observations on a completed turn are not input tokens.
                super::response_support::token_probs(part.at("logprobs"))?;
                obj.remove("logprobs");
            }
            Ref::Compat(&copy)
        } else {
            part
        };
        let content = super::media::decode_openai(value)?;
        result.push(content);
        if let Some(cache) = breakpoint.filter(|c| !c.is_null()) {
            if !matches!(role, "user" | "system" | "developer")
                || !matches!(
                    part.at("type").as_str(),
                    Some(
                        "text" | "input_text" | "image_url" | "input_image" | "file" | "input_file"
                    )
                )
            {
                return Err(unsupported(
                    "prompt_cache_breakpoint requires a shared input part",
                ));
            }
            allowed(cache, &["mode", "ttl"])?;
            if cache.get("mode").is_some_and(|m| m != "explicit") {
                return Err(Error::Invalid(
                    "invalid prompt_cache_breakpoint.mode".into(),
                ));
            }
            let ttl = cache.get("ttl").map(|_| string(cache, "ttl")).transpose()?;
            if ttl.as_deref().is_some_and(|s| !matches!(s, "30m" | "12h")) {
                return Err(Error::Invalid("invalid prompt_cache_breakpoint.ttl".into()));
            }
            result.push(Content::CacheBreakpoint { ttl });
        }
    }
    Ok(result)
}

#[cfg(feature = "protocol-openai")]
pub(super) fn mark_prefix(parts: &mut [Value], ttl: Option<&str>) -> Result<()> {
    let part = parts
        .last_mut()
        .filter(|p| {
            p.get("prompt_cache_breakpoint").is_none()
                && matches!(
                    p["type"].as_str(),
                    Some(
                        "text" | "input_text" | "image_url" | "input_image" | "file" | "input_file"
                    )
                )
        })
        .ok_or_else(|| Error::Invalid("cache breakpoint needs one preceding input part".into()))?;
    let mut cache = json!({"mode":"explicit"});
    if let Some(ttl) = ttl {
        if !matches!(ttl, "30m" | "12h") {
            return Err(Error::Invalid("invalid prompt_cache_breakpoint.ttl".into()));
        }
        cache["ttl"] = json!(ttl);
    }
    part["prompt_cache_breakpoint"] = cache;
    Ok(())
}
