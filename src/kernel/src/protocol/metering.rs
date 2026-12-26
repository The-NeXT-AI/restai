//! Allocation-free conservative eligibility proof for text/function-tool APIs.
//! This is NOT token estimation. Input bounds come from a verified model limit;
//! every field which can add an unbounded/non-token charge is rejected. Every
//! rejection names the offending field or rule so callers can fix the request.
use crate::{Error, Result, json::Ref};
#[derive(Debug, Clone, Copy, Default)]
pub struct MeteringCapabilities {
    pub bounded_text_tools: bool,
    pub trusted_usage: bool,
}
#[derive(Debug, Clone, Copy)]
pub struct MeteredRequest {
    pub model_matches: bool,
    /// Client-declared output cap; None means the caller sent none and the
    /// caller side must fall back to the verified model output limit.
    pub output_cap: Option<u64>,
}
/// The output-cap field name for a client protocol dialect, used when a
/// bound must come from the request after all.
pub fn output_cap_field(protocol: &str) -> &'static str {
    match protocol {
        "openai" => "\"max_tokens\"/\"max_completion_tokens\"",
        "openai-responses" => "\"max_output_tokens\"",
        "anthropic" => "\"max_tokens\"",
        "gemini" => "\"generationConfig.maxOutputTokens\"",
        _ => "an output token cap",
    }
}
fn invalid(reason: impl Into<String>) -> Error {
    Error::Invalid(reason.into())
}
fn fields(v: Ref<'_>, allowed: &[&str]) -> Result<()> {
    let mut seen = 0u64;
    for (name, _) in v
        .as_object()
        .ok_or_else(|| invalid("metered requests require a JSON object field set"))?
        .iter()
    {
        let index = allowed
            .iter()
            .position(|n| *n == name)
            .ok_or_else(|| invalid(format!("metered requests do not support field \"{name}\"")))?;
        let mask = 1u64 << index;
        if seen & mask != 0 {
            return Err(invalid(format!("duplicate request field \"{name}\"")));
        }
        seen |= mask;
    }
    Ok(())
}
fn nonempty<'a>(v: Ref<'a>, field: &str) -> Result<crate::json::Array<'a>> {
    let a = v
        .as_array()
        .ok_or_else(|| invalid(format!("metered requests require {field} to be an array")))?;
    if a.is_empty() {
        return Err(invalid(format!(
            "metered requests require {field} to be a non-empty array"
        )));
    }
    Ok(a)
}
fn text(v: Ref<'_>) -> Result<()> {
    if v.is_string() {
        return Ok(());
    }
    for part in v
        .as_array()
        .ok_or_else(|| {
            invalid("metered requests require content to be a string or an array of parts")
        })?
        .iter()
    {
        fields(part, &["type", "text"])?;
        if part.at("type") != "text" || !part.at("text").is_string() {
            return Err(invalid(
                "metered requests only support content parts of type \"text\"",
            ));
        }
    }
    Ok(())
}
fn name(v: Ref<'_>, key: &str) -> Result<()> {
    if v.at(key)
        .as_str()
        .is_none_or(|s| s.is_empty() || s.len() > 512)
    {
        return Err(invalid(format!(
            "metered requests require \"{key}\" to be a non-empty string of at most 512 characters"
        )));
    }
    Ok(())
}
fn anthropic_content(v: Ref<'_>) -> Result<()> {
    if v.is_string() {
        return Ok(());
    }
    for p in v
        .as_array()
        .ok_or_else(|| invalid("metered messages content must be a string or an array of parts"))?
        .iter()
    {
        match p.at("type").as_str() {
            Some("text") => {
                fields(p, &["type", "text"])?;
                if !p.at("text").is_string() {
                    return Err(invalid(
                        "metered messages text parts require a string \"text\"",
                    ));
                }
            }
            Some("thinking") => {
                fields(p, &["type", "thinking", "signature"])?;
                if !p.at("thinking").is_string()
                    || p.get("signature").is_some_and(|s| !s.is_string())
                {
                    return Err(invalid(
                        "metered messages thinking parts require a string \"thinking\" and optional string \"signature\"",
                    ));
                }
            }
            Some("redacted_thinking") => {
                fields(p, &["type", "data"])?;
                if !p.at("data").is_string() {
                    return Err(invalid(
                        "metered messages redacted_thinking parts require a string \"data\"",
                    ));
                }
            }
            Some("tool_use") => {
                fields(p, &["type", "id", "name", "input"])?;
                name(p, "id")?;
                name(p, "name")?;
                if !p.at("input").is_object() {
                    return Err(invalid(
                        "metered messages tool_use parts require an object \"input\"",
                    ));
                }
            }
            Some("tool_result") => {
                fields(p, &["type", "tool_use_id", "content", "is_error"])?;
                name(p, "tool_use_id")?;
                text(p.at("content"))?;
                if p.get("is_error").is_some_and(|v| !v.is_boolean()) {
                    return Err(invalid(
                        "metered messages tool_result \"is_error\" must be boolean",
                    ));
                }
            }
            other => {
                return Err(invalid(format!(
                    "metered messages do not support content part type {other:?}"
                )));
            }
        }
    }
    Ok(())
}
fn gemini_parts(v: Ref<'_>) -> Result<()> {
    for p in v
        .as_array()
        .ok_or_else(|| invalid("metered Gemini parts must be an array"))?
        .iter()
    {
        fields(
            p,
            &[
                "text",
                "functionCall",
                "functionResponse",
                "thought",
                "thoughtSignature",
            ],
        )?;
        if p.get("thoughtSignature").is_some() {
            if !p.at("functionCall").is_object() {
                return Err(invalid(
                    "metered Gemini thoughtSignature requires a functionCall",
                ));
            }
            super::model::request::thought_signature(p.at("thoughtSignature"))?;
        }
        if p.get("thought").is_some_and(|b| !b.is_boolean())
            || (p.at("thought").as_bool() == Some(true) && !p.at("text").is_string())
        {
            return Err(invalid(
                "metered Gemini \"thought\" must be boolean, and thought parts require string \"text\"",
            ));
        }
        let n = u8::from(p.get("text").is_some())
            + u8::from(p.get("functionCall").is_some())
            + u8::from(p.get("functionResponse").is_some());
        if n != 1 {
            return Err(invalid(
                "metered Gemini parts must carry exactly one of \"text\", \"functionCall\" or \"functionResponse\"",
            ));
        }
        if let Some(t) = p.get("text")
            && !t.is_string()
        {
            return Err(invalid("metered Gemini \"text\" must be a string"));
        }
        for (key, arg) in [("functionCall", "args"), ("functionResponse", "response")] {
            if let Some(f) = p.get(key) {
                fields(f, &["id", "name", arg])?;
                name(f, "name")?;
                if !f.at(arg).is_object() {
                    return Err(invalid(format!(
                        "metered Gemini {key} requires an object \"{arg}\""
                    )));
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
    let normalized = if protocol == "gemini" {
        super::google_fields::normalized(v)?
    } else {
        None
    };
    let v = normalized.as_ref().map(Ref::Compat).unwrap_or(v);
    let cap: Option<u64>;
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
                    "logprobs",
                    "top_logprobs",
                    "frequency_penalty",
                    "presence_penalty",
                    "metadata",
                    "safety_identifier",
                    "store",
                    "modalities",
                    "n",
                    "tools",
                    "tool_choice",
                    "parallel_tool_calls",
                    "response_format",
                    "verbosity",
                    "thinking",
                    "reasoning_effort",
                    "reasoning_split",
                    "enable_thinking",
                    "thinking_budget",
                    "reasoning",
                ],
            )?;
            super::generation::decode(v, "openai")?;
            super::request_support::openai_options(v)?;
            super::request_support::decode_format(v.at("response_format"), true)?;
            super::request_support::verbosity(v.at("verbosity"))?;
            super::request_support::opt_bool(v, "parallel_tool_calls")?;
            super::reasoning::decode(
                v,
                "openai",
                &[
                    "thinking",
                    "reasoning_effort",
                    "reasoning_split",
                    "enable_thinking",
                    "thinking_budget",
                    "reasoning",
                ],
            )?;
            if v.get("max_tokens").is_some() && v.get("max_completion_tokens").is_some() {
                return Err(invalid(
                    "metered chat completions requests accept only one of \"max_tokens\" or \"max_completion_tokens\"",
                ));
            }
            cap = v
                .at("max_tokens")
                .as_u64()
                .or(v.at("max_completion_tokens").as_u64());
            model_matches = v.at("model").as_str() == Some(effective_model);
            if v.get("n").is_some() && v.at("n").as_u64() != Some(1) {
                return Err(invalid(
                    "metered chat completions requests require \"n\" to be 1",
                ));
            }
            if let Some(opts) = v.get("stream_options") {
                fields(opts, &["include_usage", "include_obfuscation"])?;
                if opts.get("include_usage").is_some_and(|v| !v.is_boolean()) {
                    return Err(invalid(
                        "metered chat completions \"stream_options.include_usage\" must be boolean",
                    ));
                }
            }
            if stream && v.at("stream_options").at("include_usage").as_bool() != Some(true) {
                return Err(Error::Invalid(
                    "metered OpenAI streaming requires upstream include_usage=true".into(),
                ));
            }
            for m in nonempty(v.at("messages"), "messages")?.iter() {
                fields(
                    m,
                    &[
                        "role",
                        "content",
                        "name",
                        "tool_calls",
                        "tool_call_id",
                        "reasoning_content",
                        "reasoning",
                        "reasoning_details",
                    ],
                )?;
                if !matches!(
                    m.at("role").as_str(),
                    Some("system" | "developer" | "user" | "assistant" | "tool")
                ) {
                    return Err(invalid(format!(
                        "metered chat completions messages do not support role {:?}",
                        m.at("role").as_str().unwrap_or("<missing>")
                    )));
                }
                for key in ["reasoning_content", "reasoning"] {
                    if m.get(key).is_some_and(|s| {
                        !s.is_null() && (!s.is_string() || m.at("role") != "assistant")
                    }) {
                        return Err(invalid(format!(
                            "metered chat completions \"{key}\" is only allowed as a string on assistant messages"
                        )));
                    }
                }
                // Encrypted/structured reasoning requires its own financial proof.
                if m.get("reasoning_details").is_some_and(|d| !d.is_null()) {
                    return Err(invalid(
                        "metered chat completions do not support \"reasoning_details\" history (no financial proof)",
                    ));
                }
                if !m.at("content").is_null() {
                    text(m.at("content"))?;
                }
                if m.at("role") == "tool" {
                    name(m, "tool_call_id")?;
                }
                if let Some(calls) = m.get("tool_calls") {
                    if m.at("role") != "assistant" {
                        return Err(invalid(
                            "metered chat completions \"tool_calls\" are only allowed on assistant messages",
                        ));
                    }
                    for call in calls
                        .as_array()
                        .ok_or_else(|| {
                            invalid("metered chat completions \"tool_calls\" must be an array")
                        })?
                        .iter()
                    {
                        fields(call, &["id", "type", "function", "extra_content"])?;
                        if let Some(extra) =
                            call.get("extra_content").filter(|extra| !extra.is_null())
                        {
                            fields(extra, &["google"])?;
                            fields(extra.at("google"), &["thought_signature"])?;
                            super::model::request::thought_signature(
                                extra.at("google").at("thought_signature"),
                            )?;
                        }
                        name(call, "id")?;
                        if call.at("type") != "function" {
                            return Err(invalid(
                                "metered chat completions only support function \"tool_calls\"",
                            ));
                        }
                        let f = call.at("function");
                        fields(f, &["name", "arguments"])?;
                        name(f, "name")?;
                        if !f.at("arguments").is_string() {
                            return Err(invalid(
                                "metered chat completions tool_call \"function.arguments\" must be a string",
                            ));
                        }
                    }
                }
            }
            if let Some(tools) = v.get("tools") {
                for t in tools
                    .as_array()
                    .ok_or_else(|| invalid("metered chat completions \"tools\" must be an array"))?
                    .iter()
                {
                    fields(t, &["type", "function"])?;
                    if t.at("type") != "function" {
                        return Err(invalid(
                            "metered chat completions only support function \"tools\"",
                        ));
                    }
                    let f = t.at("function");
                    fields(f, &["name", "description", "parameters", "strict"])?;
                    name(f, "name")?;
                    if f.get("parameters").is_some_and(|p| !p.is_object())
                        || f.get("strict").is_some_and(|s| !s.is_boolean())
                    {
                        return Err(invalid(
                            "metered chat completions function tools require an object \"parameters\" and boolean \"strict\"",
                        ));
                    }
                }
            }
            if let Some(t) = v.get("tool_choice").filter(|t| !t.is_string()) {
                fields(t, &["type", "function"])?;
                if t.at("type") != "function" {
                    return Err(invalid(
                        "metered chat completions \"tool_choice\" must be a string or {\"type\":\"function\"}",
                    ));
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
                    "thinking",
                    "output_config",
                ],
            )?;
            super::reasoning::decode(v, "anthropic", &["thinking", "output_config"])?;
            if let Some(format) = v
                .at("output_config")
                .get("format")
                .filter(|format| !format.is_null())
            {
                fields(format, &["type", "schema"])?;
                if format.at("type") != "json_schema" || !format.at("schema").is_object() {
                    return Err(invalid(
                        "metered Messages output_format requires an object JSON schema",
                    ));
                }
            }
            cap = v.at("max_tokens").as_u64();
            model_matches = v.at("model").as_str() == Some(effective_model);
            if let Some(s) = v.get("system") {
                text(s)?;
            }
            for m in nonempty(v.at("messages"), "messages")?.iter() {
                fields(m, &["role", "content"])?;
                match m.at("role").as_str() {
                    Some("system") => {
                        text(m.at("content"))?;
                        continue;
                    }
                    Some("user" | "assistant") => {}
                    role => {
                        return Err(invalid(format!(
                            "metered messages role must be user, assistant or text-only system, got {:?}",
                            role.unwrap_or("<missing>")
                        )));
                    }
                }
                if m.at("role") != "assistant"
                    && m.at("content").as_array().is_some_and(|parts| {
                        parts.iter().any(|p| {
                            matches!(
                                p.at("type").as_str(),
                                Some("thinking" | "redacted_thinking")
                            )
                        })
                    })
                {
                    return Err(invalid(
                        "metered messages thinking parts are only allowed on assistant messages",
                    ));
                }
                anthropic_content(m.at("content"))?;
            }
            if let Some(tools) = v.get("tools") {
                for t in tools
                    .as_array()
                    .ok_or_else(|| invalid("metered messages \"tools\" must be an array"))?
                    .iter()
                {
                    fields(t, &["name", "description", "input_schema", "strict"])?;
                    super::request_support::opt_bool(t, "strict")?;
                    name(t, "name")?;
                    if !t.at("input_schema").is_object() {
                        return Err(invalid(
                            "metered messages tools require an object \"input_schema\"",
                        ));
                    }
                }
            }
            if let Some(t) = v.get("tool_choice") {
                fields(t, &["type", "name", "disable_parallel_tool_use"])?;
                if !matches!(
                    t.at("type").as_str(),
                    Some("auto" | "any" | "none" | "tool")
                ) {
                    return Err(invalid(
                        "metered messages \"tool_choice.type\" must be auto/any/none/tool",
                    ));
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
                    "safetySettings",
                    "labels",
                    "cacheControl",
                    "store",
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
                    "topK",
                    "frequencyPenalty",
                    "presencePenalty",
                    "seed",
                    "responseModalities",
                    "stopSequences",
                    "candidateCount",
                    "thinkingConfig",
                    "responseMimeType",
                    "responseSchema",
                    "responseJsonSchema",
                ],
            )?;
            super::generation::decode(v, "gemini")?;
            super::reasoning::decode(g, "gemini", &["thinkingConfig"])?;
            let legacy_schema = g.at("responseSchema");
            let json_schema = g.at("responseJsonSchema");
            let has_schema = !legacy_schema.is_null() || !json_schema.is_null();
            if (has_schema && g.at("responseMimeType") != "application/json")
                || (!legacy_schema.is_null() && !json_schema.is_null())
                || [legacy_schema, json_schema]
                    .iter()
                    .any(|schema| !schema.is_null() && !schema.is_object())
                || (!g.at("responseMimeType").is_null()
                    && !matches!(
                        g.at("responseMimeType").as_str(),
                        Some("application/json" | "text/plain")
                    ))
            {
                return Err(invalid(
                    "metered Gemini response format requires text or JSON",
                ));
            }
            cap = g.at("maxOutputTokens").as_u64();
            if g.get("candidateCount").is_some() && g.at("candidateCount").as_u64() != Some(1) {
                return Err(invalid(
                    "metered Gemini requests require \"candidateCount\" to be 1",
                ));
            }
            if let Some(s) = v.get("systemInstruction") {
                fields(s, &["parts", "role"])?;
                for p in s
                    .at("parts")
                    .as_array()
                    .ok_or_else(|| {
                        invalid("metered Gemini \"systemInstruction.parts\" must be an array")
                    })?
                    .iter()
                {
                    fields(p, &["text"])?;
                    if !p.at("text").is_string() {
                        return Err(invalid(
                            "metered Gemini systemInstruction parts require a string \"text\"",
                        ));
                    }
                }
            }
            for c in nonempty(v.at("contents"), "contents")?.iter() {
                fields(c, &["role", "parts"])?;
                gemini_parts(c.at("parts"))?;
            }
            if let Some(tools) = v.get("tools") {
                for group in tools
                    .as_array()
                    .ok_or_else(|| invalid("metered Gemini \"tools\" must be an array"))?
                    .iter()
                {
                    fields(group, &["functionDeclarations"])?;
                    for f in group
                        .at("functionDeclarations")
                        .as_array()
                        .ok_or_else(|| {
                            invalid("metered Gemini \"functionDeclarations\" must be an array")
                        })?
                        .iter()
                    {
                        fields(
                            f,
                            &["name", "description", "parameters", "parametersJsonSchema"],
                        )?;
                        name(f, "name")?;
                        let classic = f.at("parameters");
                        let json_schema = f.at("parametersJsonSchema");
                        if (!classic.is_null() && !json_schema.is_null())
                            || [classic, json_schema]
                                .iter()
                                .any(|p| !p.is_null() && !p.is_object())
                        {
                            return Err(invalid(
                                "metered Gemini functionDeclarations require an object \"parameters\"",
                            ));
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
    if cap == Some(0) {
        return Err(invalid(
            "metered requests require the output token cap to be greater than zero",
        ));
    }
    Ok(MeteredRequest {
        model_matches,
        output_cap: cap,
    })
}

/// Explicit v3-only eligibility proof. Reuse the text/tool safety rules after replacing
/// verified inline media with inert placeholders in a private validation copy.
/// This does not transform the real request or estimate tokens from media bytes.
pub fn inspect_modalities(
    protocol: &str,
    v: Ref<'_>,
    stream: bool,
    model: &str,
) -> Result<MeteredRequest> {
    use serde_json::{Value, json};
    let mut copy = serde_json::to_value(v)?;
    if protocol == "gemini" {
        super::normalize_generate_content(&mut copy)?;
    }
    let bad = || invalid("unsupported v3 modality request");
    let inline = |v: &Value| {
        v.as_str().is_some_and(|s| {
            !s.is_empty()
                && s.len().is_multiple_of(4)
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b))
        })
    };
    match protocol {
        "openai" => {
            if let Some(modes) = copy.get("modalities") {
                let modes = modes.as_array().ok_or_else(bad)?;
                if modes.is_empty()
                    || modes.len() > 2
                    || modes
                        .iter()
                        .any(|m| !matches!(m.as_str(), Some("text" | "audio")))
                {
                    return Err(bad());
                }
            }
            if let Some(audio) = copy.get("audio") {
                fields(Ref::Compat(audio), &["voice", "format"])?;
                if audio["voice"].as_str().is_none_or(|s| {
                    s.is_empty()
                        || s.len() > 64
                        || !s
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
                }) || !matches!(
                    audio["format"].as_str(),
                    Some("wav" | "mp3" | "flac" | "opus" | "pcm16" | "aac")
                ) {
                    return Err(bad());
                }
            }
            let object = copy.as_object_mut().ok_or_else(bad)?;
            object.remove("modalities");
            object.remove("audio");
            for message in object
                .get_mut("messages")
                .and_then(Value::as_array_mut)
                .ok_or_else(bad)?
            {
                if let Some(parts) = message.get_mut("content").and_then(Value::as_array_mut) {
                    for part in parts {
                        match part["type"].as_str() {
                            Some("input_audio") => {
                                fields(Ref::Compat(part), &["type", "input_audio"])?;
                                fields(Ref::Compat(&part["input_audio"]), &["data", "format"])?;
                                if !inline(&part["input_audio"]["data"])
                                    || !matches!(
                                        part["input_audio"]["format"].as_str(),
                                        Some("wav" | "mp3")
                                    )
                                {
                                    return Err(bad());
                                }
                                *part = json!({"type":"text","text":"[inline audio]"});
                            }
                            Some("image_url") => {
                                return Err(invalid(
                                    "OpenAI Chat does not provide disjoint image token evidence; use Gemini or the image API",
                                ));
                            }
                            _ => {} // The original text/tool inspector validates everything else.
                        }
                    }
                }
            }
        }
        "gemini" => {
            let contents = copy
                .get_mut("contents")
                .and_then(Value::as_array_mut)
                .ok_or_else(bad)?;
            for content in contents {
                let parts = content
                    .get_mut("parts")
                    .and_then(Value::as_array_mut)
                    .ok_or_else(bad)?;
                for part in parts {
                    if part.get("inlineData").is_some() {
                        fields(Ref::Compat(part), &["inlineData"])?;
                        let data = &part["inlineData"];
                        fields(Ref::Compat(data), &["mimeType", "data"])?;
                        if !inline(&data["data"])
                            || !matches!(
                                data["mimeType"].as_str(),
                                Some(
                                    "image/png"
                                        | "image/jpeg"
                                        | "image/webp"
                                        | "audio/wav"
                                        | "audio/mpeg"
                                        | "audio/pcm"
                                        | "audio/flac"
                                        | "video/mp4"
                                        | "video/webm"
                                )
                            )
                        {
                            return Err(bad());
                        }
                        *part = json!({"text":"[inline media]"});
                    }
                }
            }
            if let Some(config) = copy
                .get_mut("generationConfig")
                .and_then(Value::as_object_mut)
            {
                if let Some(modes) = config.remove("responseModalities") {
                    let modes = modes.as_array().ok_or_else(bad)?;
                    if modes.is_empty()
                        || modes.len() > 3
                        || modes
                            .iter()
                            .any(|m| !matches!(m.as_str(), Some("TEXT" | "AUDIO" | "IMAGE")))
                    {
                        return Err(bad());
                    }
                }
                if let Some(speech) = config.remove("speechConfig") {
                    fields(Ref::Compat(&speech), &["voiceConfig"])?;
                    fields(
                        Ref::Compat(&speech["voiceConfig"]),
                        &["prebuiltVoiceConfig"],
                    )?;
                    fields(
                        Ref::Compat(&speech["voiceConfig"]["prebuiltVoiceConfig"]),
                        &["voiceName"],
                    )?;
                    name(
                        Ref::Compat(&speech["voiceConfig"]["prebuiltVoiceConfig"]),
                        "voiceName",
                    )?;
                }
                if let Some(image) = config.remove("imageConfig") {
                    fields(Ref::Compat(&image), &["aspectRatio", "imageSize"])?;
                    for (k, v) in image.as_object().ok_or_else(bad)? {
                        let s = v.as_str().ok_or_else(bad)?;
                        if s.is_empty()
                            || s.len() > 16
                            || !s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b':')
                            || (k == "imageSize" && !["512", "1K", "2K", "4K"].contains(&s))
                        {
                            return Err(bad());
                        }
                    }
                }
            }
        }
        _ => return Err(bad()),
    }
    inspect_metered(protocol, Ref::Compat(&copy), stream, model)
}
