use super::super::request_support::*;
use super::super::{Content, GenerateRequest, Message, OutputFormat};
use crate::json::Ref;
use crate::{Error, Result};
use serde_json::{Value, json};

fn tool_search_requires_native() -> Error {
    unsupported(
        "Anthropic Tool Search requires a native Messages upstream; set ENABLE_TOOL_SEARCH=false in Claude Code to send complete tool definitions",
    )
}

pub(super) fn decode_ref(v: Ref<'_>) -> Result<GenerateRequest> {
    if !v.at("safeguards").is_null() {
        return Err(unsupported(
            "Anthropic safeguards require a native Messages upstream; the gateway cannot enforce the permission classifier through protocol conversion",
        ));
    }
    let mut r = base(v);
    r.generation_options = super::super::generation::decode(v, "anthropic")?;
    allowed(v, super::super::request_fields::MESSAGES)?;
    if !v.at("speed").is_null() && v.at("speed") != "standard" {
        return Err(unsupported("nonstandard speed requires native Messages"));
    }
    for key in ["container", "diagnostics", "inference_geo"] {
        if !v.at(key).is_null() {
            return Err(unsupported(format!("{key} requires native Messages")));
        }
    }
    r.reasoning = super::super::reasoning::decode(v, "anthropic", &["thinking", "output_config"])?;
    r.output_format = decode_format(v.at("output_config").at("format"), false)?;
    check_cache_control(v)?;
    check_metadata(v)?;
    if let Some(metadata) = v.get("metadata").filter(|m| !m.is_null()) {
        allowed(metadata, &["user_id"])?;
        if !metadata.at("user_id").is_null() {
            let user_id = string(metadata, "user_id")?;
            if user_id.chars().count() > 512 {
                return Err(Error::Invalid("metadata.user_id too long".into()));
            }
            r.openai_options = Some(json!({"metadata":{"user_id":user_id}}));
        }
    }
    if !v.at("service_tier").is_null() {
        let tier = match v.at("service_tier").as_str() {
            Some("auto") => "auto",
            Some("standard_only") => "default",
            _ => return Err(Error::Invalid("invalid Messages service_tier".into())),
        };
        r.openai_options.get_or_insert_with(|| json!({}))["service_tier"] = json!(tier);
    }
    r.model = string(v, "model")?;
    r.max_tokens = opt_u64(v, "max_tokens")?;
    if r.max_tokens.is_none() {
        return Err(Error::Invalid("Anthropic max_tokens is required".into()));
    }
    if let Some(tokens) = v.at("thinking").at("budget_tokens").as_u64()
        && (tokens < 1024
            || v.at("thinking").at("type").as_str() != Some("enabled")
            || (r.model.starts_with("claude-") && r.max_tokens.is_some_and(|max| tokens >= max)))
    {
        return Err(Error::Invalid(
            "manual thinking requires at least 1024 tokens and room for the answer".into(),
        ));
    }
    r.temperature = opt_f64(v, "temperature")?;
    r.top_p = opt_f64(v, "top_p")?;
    if let Some(s) = v.get("system") {
        r.messages.push(Message {
            role: "system".into(),
            content: texts(s)?,
        });
    }
    for m in array(v, "messages")? {
        allowed(m, &["role", "content"])?;
        let role = string(m, "role")?;
        let content = match role.as_str() {
            "user" | "assistant" => anthropic_content(m.at("content"))?,
            // Keep inline system instructions in sequence rather than merging
            // them into the top-level instruction before the conversation.
            "system" if !m.at("content").is_null() => texts(m.at("content"))?,
            "system" => {
                return Err(Error::Invalid(
                    "Anthropic system message requires text content".into(),
                ));
            }
            _ => return Err(unsupported(format!("Anthropic role {role}"))),
        };
        r.messages.push(Message { role, content });
    }
    if let Some(stop) = v.get("stop_sequences") {
        r.stop = crate::json::string_vec(stop)?;
    }
    if let Some(tools) = v.get("tools") {
        for t in tools
            .as_array()
            .ok_or_else(|| Error::Invalid("tools must be array".into()))?
        {
            if t.at("type")
                .as_str()
                .is_some_and(|kind| kind.starts_with("tool_search_tool_"))
            {
                return Err(tool_search_requires_native());
            }
            allowed(
                t,
                &[
                    "type",
                    "name",
                    "description",
                    "input_schema",
                    "strict",
                    "cache_control",
                    "defer_loading",
                ],
            )?;
            if !t.at("type").is_null() && t.at("type") != "custom" {
                return Err(unsupported("Anthropic hosted tool requires native support"));
            }
            check_cache_control(t)?;
            if let Some(flag) = t.get("defer_loading") {
                match flag.as_bool() {
                    // False is equivalent to an ordinary, eagerly declared function.
                    Some(false) => {}
                    Some(true) => return Err(tool_search_requires_native()),
                    None => {
                        return Err(Error::Invalid(
                            "Anthropic defer_loading must be boolean".into(),
                        ));
                    }
                }
            }
            r.tools.push(tool(t, "input_schema")?);
        }
    }
    if let Some(t) = v.get("tool_choice") {
        allowed(t, &["type", "name", "disable_parallel_tool_use"])?;
        r.parallel_tool_calls = opt_bool(t, "disable_parallel_tool_use")?.map(|disabled| !disabled);
        r.tool_choice = Some(match t.at("type").as_str() {
            Some("auto") => json!("auto"),
            Some("any") => json!("required"),
            Some("none") => json!("none"),
            Some("tool") => {
                json!({"type":"function","function":{"name":string(t,"name")?}})
            }
            _ => return Err(unsupported("tool_choice")),
        });
    }

    validate(r, v)
}

pub(super) fn anthropic_content(v: Ref<'_>) -> Result<Vec<Content>> {
    if v.is_string() {
        return texts(v);
    }
    let mut content = Vec::new();
    for p in v
        .as_array()
        .ok_or_else(|| Error::Invalid("content must be array".into()))?
    {
        let block = match p.at("type").as_str() {
            Some("thinking") => {
                allowed(p, &["type", "thinking", "signature"])?;
                Ok(Content::Reasoning {
                    text: string(p, "thinking")?,
                    // Some clients echo unsigned thinking with an empty placeholder.
                    // Preserve opaque nonempty signatures exactly.
                    signature: p
                        .get("signature")
                        .map(|s| {
                            s.as_str().ok_or_else(|| {
                                Error::Invalid("thinking signature must be string".into())
                            })
                        })
                        .transpose()?
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                })
            }
            Some("redacted_thinking") => {
                allowed(p, &["type", "data"])?;
                Ok(Content::RedactedThinking(string(p, "data")?))
            }
            Some("text") => {
                allowed(p, &["type", "text", "cache_control", "citations"])?;
                check_cache_control(p)?;
                Ok(Content::Text(string(p, "text")?))
            }
            Some("image" | "document") => super::super::media::decode_anthropic(p),
            Some("tool_use") => {
                allowed(p, &["type", "id", "name", "input", "cache_control"])?;
                check_cache_control(p)?;
                Ok(Content::ToolCall {
                    thought_signature: None,
                    id: string(p, "id")?,
                    name: string(p, "name")?,
                    arguments: p.at("input").to_owned(),
                })
            }
            Some("tool_result") => {
                allowed(
                    p,
                    &[
                        "type",
                        "tool_use_id",
                        "content",
                        "is_error",
                        "cache_control",
                    ],
                )?;
                check_cache_control(p)?;
                Ok(Content::ToolResult {
                    id: string(p, "tool_use_id")?,
                    name: None,
                    is_error: opt_bool(p, "is_error")?.unwrap_or(false),
                    result: if p.at("content").is_null() {
                        json!("")
                    } else if let Some(parts) = p.at("content").as_array() {
                        let mut wire = Vec::new();
                        let mut all_text = String::new();
                        let mut has_media = false;
                        for part in parts {
                            if part.at("type") == "text" {
                                allowed(part, &["type", "text", "cache_control"])?;
                                check_cache_control(part)?;
                                let text = string(part, "text")?;
                                all_text.push_str(&text);
                                wire.push(json!({"type":"input_text","text":text}));
                            } else if part.at("type") == "tool_reference" {
                                return Err(tool_search_requires_native());
                            } else {
                                let Content::Media(media) =
                                    super::super::media::decode_anthropic(part)?
                                else {
                                    return Err(unsupported("Anthropic tool result part"));
                                };
                                has_media = true;
                                wire.push(super::super::media::encode_openai(&media, true)?);
                            }
                        }
                        if has_media {
                            json!(wire)
                        } else {
                            json!(all_text)
                        }
                    } else if p.at("content").is_string() {
                        p.at("content").to_owned()
                    } else {
                        return Err(Error::Invalid("tool_result content must be text".into()));
                    },
                })
            }
            Some("tool_reference" | "tool_search_tool_result") => {
                Err(tool_search_requires_native())
            }
            _ => Err(unsupported("unsupported Anthropic content block")),
        }?;
        content.push(block);
        if p.at("type") == "text" {
            let citations = citations(p.at("citations"))?;
            if !citations.is_empty() {
                content.push(Content::Annotations(citations));
            }
        }
    }
    Ok(content)
}

pub(super) fn citation(value: Ref<'_>) -> Result<Value> {
    if !matches!(
        value.at("type").as_str(),
        Some(
            "char_location"
                | "page_location"
                | "content_block_location"
                | "web_search_result_location"
                | "search_result_location"
        )
    ) {
        return Err(unsupported("unrecognized Messages citation"));
    }
    if value.at("type") == "web_search_result_location" {
        let url = value
            .at("url")
            .as_str()
            .ok_or_else(|| Error::Protocol("missing citation URL".into()))?;
        let parsed =
            url::Url::parse(url).map_err(|_| Error::Protocol("invalid citation URL".into()))?;
        if !matches!(parsed.scheme(), "https" | "http")
            || parsed.host_str().is_none()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
        {
            return Err(Error::Protocol("invalid citation URL".into()));
        }
    }
    Ok(value.to_owned())
}

pub(super) fn citations(v: Ref<'_>) -> Result<Vec<Value>> {
    if v.is_null() {
        return Ok(Vec::new());
    }
    let items = v
        .as_array()
        .ok_or_else(|| Error::Protocol("citations must be an array".into()))?;
    if items.len() > 128 {
        return Err(Error::Limit("Messages citations"));
    }
    items.iter().map(citation).collect()
}

pub(super) fn anthropic_blocks(content: &[Content]) -> Result<Vec<Value>> {
    let mut blocks: Vec<Value> = Vec::new();
    for c in content {
        let block = match c {
            Content::TextWithLogprobs { .. } => {
                return Err(unsupported("token probabilities require an OpenAI output"));
            }
            Content::CacheBreakpoint { .. } => {
                return Err(unsupported(
                    "prompt_cache_breakpoint requires an OpenAI target",
                ));
            }
            Content::Annotations(annotations) => {
                if annotations
                    .iter()
                    .all(|a| a["type"].as_str().is_some_and(|s| s.ends_with("_location")))
                {
                    let last = blocks
                        .last_mut()
                        .filter(|b| b["type"] == "text")
                        .ok_or_else(|| unsupported("Messages citation without text"))?;
                    last["citations"] = json!(citations(Ref::Compat(&json!(annotations)))?);
                    continue;
                }
                if let Some(last) = blocks.last_mut().filter(|block| block["type"] == "text")
                    && let Some(text) = last["text"].as_str()
                    && !matches!(
                        crate::json::from_str::<Value>(text),
                        Ok(Value::Object(_) | Value::Array(_))
                    )
                {
                    last["text"] = json!(super::super::media::cited_text(
                        text,
                        Ref::Compat(&json!(annotations))
                    )?);
                }
                continue;
            }
            Content::Reasoning { text, signature } => {
                let mut b = json!({"type":"thinking","thinking":text});
                if let Some(s) = signature {
                    b["signature"] = json!(s);
                }
                b
            }
            Content::RedactedThinking(data) => json!({"type":"redacted_thinking","data":data}),
            Content::ReasoningDetails(items) => {
                // Some Chat responses repeat the same unsigned text in both
                // reasoning_content and adjacent reasoning.text fragments.
                // Only the exact duplicate has a lossless Messages mapping.
                let plain = items.iter().all(|item| {
                    item["type"] == "reasoning.text"
                        && item["text"].is_string()
                        && item.as_object().is_some_and(|fields| {
                            fields.keys().all(|key| {
                                matches!(key.as_str(), "type" | "text" | "format" | "index")
                            })
                        })
                });
                if plain
                    && let Some(previous) = blocks.last()
                    && previous["type"] == "thinking"
                    && previous.get("signature").is_none()
                {
                    let joined: String = items
                        .iter()
                        .filter_map(|item| item["text"].as_str())
                        .collect();
                    if previous["thinking"].as_str() == Some(joined.as_str()) {
                        continue;
                    }
                }
                return Err(unsupported(
                    "structured Chat reasoning has no lossless Messages mapping",
                ));
            }
            Content::Text(t) => json!({"type":"text","text":t}),
            Content::Media(m) => super::super::media::encode_anthropic(m)?,
            Content::Refusal(text) => json!({"type":"text","text":text}),
            Content::ToolCall {
                id,
                name,
                arguments,
                ..
            } => json!({"type":"tool_use","id":id,"name":name,"input":arguments}),
            Content::ToolResult {
                id,
                result,
                is_error,
                ..
            } => {
                let output = if let Some(parts) = result.as_array().filter(|parts| {
                    parts.iter().all(|part| {
                        matches!(
                            part["type"].as_str(),
                            Some("input_text" | "input_image" | "input_file")
                        )
                    })
                }) {
                    let mut blocks = Vec::new();
                    for part in parts {
                        blocks.push(
                            match super::super::media::decode_openai(Ref::Compat(part))? {
                                Content::Text(text) => json!({"type":"text","text":text}),
                                Content::Media(media) => {
                                    super::super::media::encode_anthropic(&media)?
                                }
                                _ => {
                                    return Err(unsupported(
                                        "unsupported Responses tool result part",
                                    ));
                                }
                            },
                        );
                    }
                    json!(blocks)
                } else {
                    json!(tool_result_text(result, false)?)
                };
                let mut content = json!({"type":"tool_result","tool_use_id":id,"content":output});
                if *is_error {
                    content["is_error"] = json!(true);
                }
                content
            }
        };
        blocks.push(block);
    }
    Ok(blocks)
}

pub(super) fn encode(r: &GenerateRequest) -> Result<Value> {
    let mut v;
    let max = r.max_tokens.unwrap_or(4096);
    let mut systems = Vec::new();
    let mut messages: Vec<Value> = Vec::new();
    for m in &r.messages {
        if matches!(m.role.as_str(), "system" | "developer") {
            if m.content
                .iter()
                .any(|part| !matches!(part, Content::Text(_)))
            {
                return Err(unsupported("non-text system content"));
            }
            let content = anthropic_blocks(&m.content)?;
            if messages.is_empty() || m.role == "developer" {
                systems.extend(content);
            } else {
                let mut message = json!({"role":"system","content":null});
                message["content"] = Value::Array(content);
                messages.push(message);
            }
        } else {
            let role = if m.role == "tool" { "user" } else { &m.role };
            let content = anthropic_blocks(&m.content)?;
            if let Some(last) = messages.last_mut().filter(|last| last["role"] == role) {
                last["content"]
                    .as_array_mut()
                    .expect("array")
                    .extend(content);
            } else {
                let mut message = json!({"role":role,"content":null});
                message["content"] = Value::Array(content);
                messages.push(message);
            }
        }
    }
    v = json!({"model":r.model,"messages":null,"max_tokens":max,"stream":r.stream});
    v["messages"] = Value::Array(messages);
    if !systems.is_empty() {
        v["system"] = Value::Array(systems);
    }
    if let Some(n) = r.temperature {
        v["temperature"] = json!(n);
    }
    if let Some(n) = r.top_p {
        v["top_p"] = json!(n);
    }
    if !r.stop.is_empty() {
        v["stop_sequences"] = json!(r.stop);
    }
    if !r.tools.is_empty() {
        v["tools"] = json!(r.tools.iter().map(|t| {
            let mut tool = json!({"name":t.name,"description":t.description,"input_schema":t.parameters});
            if let Some(strict) = t.strict { tool["strict"] = json!(strict); }
            tool
        }).collect::<Vec<_>>());
    }
    if let Some(t) = &r.tool_choice {
        validate_choice(t)?;
        v["tool_choice"] = match t.as_str() {
            Some("auto") => json!({"type":"auto"}),
            Some("required") => json!({"type":"any"}),
            Some("none") => json!({"type":"none"}),
            _ => json!({"type":"tool","name":t["function"]["name"]}),
        };
    }

    if let Some(parallel) = r.parallel_tool_calls
        && !r.tools.is_empty()
    {
        if v.get("tool_choice").is_none() {
            v["tool_choice"] = json!({"type":"auto"});
        }
        if v["tool_choice"]["type"] != "none" {
            v["tool_choice"]["disable_parallel_tool_use"] = json!(!parallel);
        }
    }
    super::super::reasoning::encode(&r.reasoning, "anthropic", &mut v)?;
    if let Some(format) = &r.output_format {
        match format {
            OutputFormat::JsonSchema { schema, .. } => {
                v["output_config"]["format"] = json!({"type":"json_schema","schema":schema});
            }
            OutputFormat::JsonObject => {
                let mut instructions = v["system"].as_array().cloned().unwrap_or_default();
                instructions.push(json!({"type":"text","text":"Return a single valid JSON object as the complete final answer, without Markdown or other text. Follow any requested keys and values."}));
                v["system"] = json!(instructions);
            }
        }
    }
    super::super::generation::write(r, "anthropic", &mut v)?;
    if r.model.starts_with("claude-") {
        super::validate_outbound(Ref::Compat(&v), "2023-06-01")?;
    }
    Ok(v)
}
