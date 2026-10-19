//! Allocation-free conservative eligibility proof for text/function-tool APIs.
//! This is NOT token estimation. Input bounds come from a verified model limit;
//! every field which can add an unbounded/non-token charge is rejected.
use crate::{Error, Result, json::Ref};
#[derive(Debug, Clone, Copy, Default)]
pub struct MeteringCapabilities {
    pub bounded_text_tools: bool,
    pub trusted_usage: bool,
}
#[derive(Debug, Clone, Copy)]
pub struct MeteredRequest {
    pub model_matches: bool,
    pub output_cap: u64,
}
fn invalid() -> Error {
    Error::Invalid("unsupported metered request capability".into())
}
fn fields(v: Ref<'_>, allowed: &[&str]) -> Result<()> {
    let mut seen = 0u64;
    for (name, _) in v.as_object().ok_or_else(invalid)?.iter() {
        let index = allowed
            .iter()
            .position(|n| *n == name)
            .ok_or_else(invalid)?;
        let mask = 1u64 << index;
        if seen & mask != 0 {
            return Err(invalid());
        }
        seen |= mask;
    }
    Ok(())
}
fn nonempty(v: Ref<'_>) -> Result<crate::json::Array<'_>> {
    let a = v.as_array().ok_or_else(invalid)?;
    if a.is_empty() {
        return Err(invalid());
    }
    Ok(a)
}
fn text(v: Ref<'_>) -> Result<()> {
    if v.is_string() {
        return Ok(());
    }
    for part in v.as_array().ok_or_else(invalid)?.iter() {
        fields(part, &["type", "text"])?;
        if part.at("type") != "text" || !part.at("text").is_string() {
            return Err(invalid());
        }
    }
    Ok(())
}
fn name(v: Ref<'_>, key: &str) -> Result<()> {
    if v.at(key)
        .as_str()
        .is_none_or(|s| s.is_empty() || s.len() > 512)
    {
        return Err(invalid());
    }
    Ok(())
}
fn anthropic_content(v: Ref<'_>) -> Result<()> {
    if v.is_string() {
        return Ok(());
    }
    for p in v.as_array().ok_or_else(invalid)?.iter() {
        match p.at("type").as_str() {
            Some("text") => {
                fields(p, &["type", "text"])?;
                if !p.at("text").is_string() {
                    return Err(invalid());
                }
            }
            Some("tool_use") => {
                fields(p, &["type", "id", "name", "input"])?;
                name(p, "id")?;
                name(p, "name")?;
                if !p.at("input").is_object() {
                    return Err(invalid());
                }
            }
            Some("tool_result") => {
                fields(p, &["type", "tool_use_id", "content", "is_error"])?;
                name(p, "tool_use_id")?;
                text(p.at("content"))?;
                if p.get("is_error").is_some_and(|v| !v.is_boolean()) {
                    return Err(invalid());
                }
            }
            _ => return Err(invalid()),
        }
    }
    Ok(())
}
fn gemini_parts(v: Ref<'_>) -> Result<()> {
    for p in v.as_array().ok_or_else(invalid)?.iter() {
        fields(p, &["text", "functionCall", "functionResponse"])?;
        let n = u8::from(p.get("text").is_some())
            + u8::from(p.get("functionCall").is_some())
            + u8::from(p.get("functionResponse").is_some());
        if n != 1 {
            return Err(invalid());
        }
        if let Some(t) = p.get("text")
            && !t.is_string()
        {
            return Err(invalid());
        }
        for (key, arg) in [("functionCall", "args"), ("functionResponse", "response")] {
            if let Some(f) = p.get(key) {
                fields(f, &["id", "name", arg])?;
                name(f, "name")?;
                if !f.at(arg).is_object() {
                    return Err(invalid());
                }
            }
        }
    }
    Ok(())
}
pub fn inspect_metered(
    protocol: &str,
    v: Ref<'_>,
    stream: bool,
    effective_model: &str,
) -> Result<MeteredRequest> {
    let cap;
    let model_matches;
    match protocol {
        "openai" => {
            fields(
                v,
                &[
                    "model",
                    "messages",
                    "max_tokens",
                    "max_completion_tokens",
                    "stream",
                    "stream_options",
                    "temperature",
                    "top_p",
                    "stop",
                    "user",
                    "seed",
                    "n",
                    "tools",
                    "tool_choice",
                    "parallel_tool_calls",
                ],
            )?;
            if v.get("max_tokens").is_some() && v.get("max_completion_tokens").is_some() {
                return Err(invalid());
            }
            cap = v
                .at("max_tokens")
                .as_u64()
                .or(v.at("max_completion_tokens").as_u64())
                .ok_or_else(invalid)?;
            model_matches = v.at("model").as_str() == Some(effective_model);
            if v.get("n").is_some() && v.at("n").as_u64() != Some(1) {
                return Err(invalid());
            }
            if let Some(opts) = v.get("stream_options") {
                fields(opts, &["include_usage"])?;
                if opts.get("include_usage").is_some_and(|v| !v.is_boolean()) {
                    return Err(invalid());
                }
            }
            if stream && v.at("stream_options").at("include_usage").as_bool() != Some(true) {
                return Err(Error::Invalid(
                    "metered OpenAI streaming requires upstream include_usage=true".into(),
                ));
            }
            for m in nonempty(v.at("messages"))?.iter() {
                fields(
                    m,
                    &["role", "content", "name", "tool_calls", "tool_call_id"],
                )?;
                if !matches!(
                    m.at("role").as_str(),
                    Some("system" | "developer" | "user" | "assistant" | "tool")
                ) {
                    return Err(invalid());
                }
                if !m.at("content").is_null() {
                    text(m.at("content"))?;
                }
                if m.at("role") == "tool" {
                    name(m, "tool_call_id")?;
                }
                if let Some(calls) = m.get("tool_calls") {
                    if m.at("role") != "assistant" {
                        return Err(invalid());
                    }
                    for call in calls.as_array().ok_or_else(invalid)?.iter() {
                        fields(call, &["id", "type", "function"])?;
                        name(call, "id")?;
                        if call.at("type") != "function" {
                            return Err(invalid());
                        }
                        let f = call.at("function");
                        fields(f, &["name", "arguments"])?;
                        name(f, "name")?;
                        if !f.at("arguments").is_string() {
                            return Err(invalid());
                        }
                    }
                }
            }
            if let Some(tools) = v.get("tools") {
                for t in tools.as_array().ok_or_else(invalid)?.iter() {
                    fields(t, &["type", "function"])?;
                    if t.at("type") != "function" {
                        return Err(invalid());
                    }
                    let f = t.at("function");
                    fields(f, &["name", "description", "parameters", "strict"])?;
                    name(f, "name")?;
                    if f.get("parameters").is_some_and(|p| !p.is_object())
                        || f.get("strict").is_some_and(|s| !s.is_boolean())
                    {
                        return Err(invalid());
                    }
                }
            }
            if let Some(t) = v.get("tool_choice").filter(|t| !t.is_string()) {
                fields(t, &["type", "function"])?;
                if t.at("type") != "function" {
                    return Err(invalid());
                }
                fields(t.at("function"), &["name"])?;
                name(t.at("function"), "name")?;
            }
        }
        "anthropic" => {
            fields(
                v,
                &[
                    "model",
                    "messages",
                    "system",
                    "max_tokens",
                    "stream",
                    "temperature",
                    "top_p",
                    "top_k",
                    "stop_sequences",
                    "metadata",
                    "tools",
                    "tool_choice",
                ],
            )?;
            cap = v.at("max_tokens").as_u64().ok_or_else(invalid)?;
            model_matches = v.at("model").as_str() == Some(effective_model);
            if let Some(s) = v.get("system") {
                text(s)?;
            }
            for m in nonempty(v.at("messages"))?.iter() {
                fields(m, &["role", "content"])?;
                if !matches!(m.at("role").as_str(), Some("user" | "assistant")) {
                    return Err(invalid());
                }
                anthropic_content(m.at("content"))?;
            }
            if let Some(tools) = v.get("tools") {
                for t in tools.as_array().ok_or_else(invalid)?.iter() {
                    fields(t, &["name", "description", "input_schema"])?;
                    name(t, "name")?;
                    if !t.at("input_schema").is_object() {
                        return Err(invalid());
                    }
                }
            }
            if let Some(t) = v.get("tool_choice") {
                fields(t, &["type", "name", "disable_parallel_tool_use"])?;
                if !matches!(
                    t.at("type").as_str(),
                    Some("auto" | "any" | "none" | "tool")
                ) {
                    return Err(invalid());
                }
            }
        }
        "gemini" => {
            fields(
                v,
                &[
                    "model",
                    "contents",
                    "systemInstruction",
                    "generationConfig",
                    "tools",
                    "toolConfig",
                    "stream",
                ],
            )?;
            model_matches = v
                .get("model")
                .is_none_or(|m| m.as_str() == Some(effective_model));
            let g = v.at("generationConfig");
            fields(
                g,
                &[
                    "maxOutputTokens",
                    "temperature",
                    "topP",
                    "stopSequences",
                    "candidateCount",
                ],
            )?;
            cap = g.at("maxOutputTokens").as_u64().ok_or_else(invalid)?;
            if g.get("candidateCount").is_some() && g.at("candidateCount").as_u64() != Some(1) {
                return Err(invalid());
            }
            if let Some(s) = v.get("systemInstruction") {
                fields(s, &["parts", "role"])?;
                for p in s.at("parts").as_array().ok_or_else(invalid)?.iter() {
                    fields(p, &["text"])?;
                    if !p.at("text").is_string() {
                        return Err(invalid());
                    }
                }
            }
            for c in nonempty(v.at("contents"))?.iter() {
                fields(c, &["role", "parts"])?;
                gemini_parts(c.at("parts"))?;
            }
            if let Some(tools) = v.get("tools") {
                for group in tools.as_array().ok_or_else(invalid)?.iter() {
                    fields(group, &["functionDeclarations"])?;
                    for f in group
                        .at("functionDeclarations")
                        .as_array()
                        .ok_or_else(invalid)?
                        .iter()
                    {
                        fields(f, &["name", "description", "parameters"])?;
                        name(f, "name")?;
                        if f.get("parameters").is_some_and(|p| !p.is_object()) {
                            return Err(invalid());
                        }
                    }
                }
            }
            if let Some(t) = v.get("toolConfig") {
                fields(t, &["functionCallingConfig"])?;
                fields(
                    t.at("functionCallingConfig"),
                    &["mode", "allowedFunctionNames"],
                )?;
            }
        }
        _ => {
            return Err(Error::Unsupported(
                "adapter has no conservative metering proof".into(),
            ));
        }
    }
    if cap == 0 {
        return Err(invalid());
    }
    Ok(MeteredRequest {
        model_matches,
        output_cap: cap,
    })
}
