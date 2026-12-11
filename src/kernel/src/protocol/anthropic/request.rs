use super::super::request_support::*;
use super::super::{Content, GenerateRequest, Message, OutputFormat};
use crate::json::Ref;
use crate::{Error, Result};
use serde_json::{Value, json};

pub(super) fn decode_ref(v: Ref<'_>) -> Result<GenerateRequest> {
    let mut r = base(v);
    allowed(
        v,
        &[
            "model",
            "messages",
            "system",
            "max_tokens",
            "stream",
            "temperature",
            "top_p",
            "stop_sequences",
            "tools",
            "tool_choice",
            "thinking",
            "output_config",
            "metadata",
            "cache_control",
        ],
    )?;
    r.reasoning = super::super::reasoning::decode(v, "anthropic", &["thinking", "output_config"])?;
    r.output_format = decode_format(v.at("output_config").at("format"), false)?;
    check_cache_control(v)?;
    check_metadata(v)?;
    r.model = string(v, "model")?;
    r.max_tokens = opt_u64(v, "max_tokens")?;
    if r.max_tokens.is_none() {
        return Err(Error::Invalid("Anthropic max_tokens is required".into()));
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
        if !["user", "assistant"].contains(&role.as_str()) {
            return Err(unsupported(format!("Anthropic role {role}")));
        }
        let content = anthropic_content(m.at("content"))?;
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
            allowed(t, &["type", "name", "description", "input_schema", "strict", "cache_control"])?;
            if !t.at("type").is_null() && t.at("type") != "custom" {
                return Err(unsupported("Anthropic hosted tool requires native support"));
            }
            check_cache_control(t)?;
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
    v.as_array()
        .ok_or_else(|| Error::Invalid("content must be array".into()))?
        .iter()
        .map(|p| match p.at("type").as_str() {
            Some("thinking") => {
                allowed(p, &["type", "thinking", "signature"])?;
                Ok(Content::Reasoning {
                    text: string(p, "thinking")?,
                    signature: p
                        .get("signature")
                        .map(|s| {
                            s.as_str().map(str::to_owned).ok_or_else(|| {
                                Error::Invalid("thinking signature must be string".into())
                            })
                        })
                        .transpose()?,
                })
            }
            Some("redacted_thinking") => {
                allowed(p, &["type", "data"])?;
                Ok(Content::RedactedThinking(string(p, "data")?))
            }
            Some("text") => {
                allowed(p, &["type", "text", "cache_control"])?;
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
                allowed(p, &["type", "tool_use_id", "content", "is_error", "cache_control"])?;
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
                            } else {
                                let Content::Media(media) = super::super::media::decode_anthropic(part)? else {
                                    return Err(unsupported("Anthropic tool result part"));
                                };
                                has_media = true;
                                wire.push(super::super::media::encode_openai(&media, true)?);
                            }
                        }
                        if has_media { json!(wire) } else { json!(all_text) }
                    } else if p.at("content").is_string() {
                        p.at("content").to_owned()
                    } else {
                        return Err(Error::Invalid("tool_result content must be text".into()));
                    },
                })
            }
            _ => Err(unsupported("unsupported Anthropic content block")),
        })
        .collect()
}
pub(super) fn anthropic_blocks(content: &[Content]) -> Result<Vec<Value>> {
    let mut blocks: Vec<Value> = Vec::new();
    for c in content {
        let block = match c {
            Content::Annotations(annotations) => {
                if let Some(last) = blocks.last_mut().filter(|block| block["type"] == "text")
                    && let Some(text) = last["text"].as_str()
                    && !matches!(crate::json::from_str::<Value>(text), Ok(Value::Object(_) | Value::Array(_)))
                {
                    last["text"] = json!(super::super::media::cited_text(text, Ref::Compat(&json!(annotations)))?);
                }
                continue;
            }
            Content::Reasoning { text, signature } => {
                let mut b = json!({"type":"thinking","thinking":text});
                if let Some(s) = signature { b["signature"] = json!(s); }
                b
            },
            Content::RedactedThinking(data) => json!({"type":"redacted_thinking","data":data}),
            Content::ReasoningDetails(_) => return Err(unsupported("structured Chat reasoning has no lossless Messages mapping")),
            Content::Text(t) => json!({"type":"text","text":t}),
            Content::Media(m)=>super::super::media::encode_anthropic(m)?,
            Content::Refusal(text) => json!({"type":"text","text":text}),
            Content::ToolCall {
                id,
                name,
                arguments,
                ..
            } => json!({"type":"tool_use","id":id,"name":name,"input":arguments}),
            Content::ToolResult { id, result, is_error, .. } => {
                let output = if let Some(parts) = result.as_array().filter(|parts| parts.iter().all(|part| {
                    matches!(part["type"].as_str(), Some("input_text" | "input_image" | "input_file"))
                })) {
                    let mut blocks = Vec::new();
                    for part in parts {
                        blocks.push(match super::super::media::decode_openai(Ref::Compat(part))? {
                            Content::Text(text) => json!({"type":"text","text":text}),
                            Content::Media(media) => super::super::media::encode_anthropic(&media)?,
                            _ => return Err(unsupported("unsupported Responses tool result part")),
                        });
                    }
                    json!(blocks)
                } else { json!(tool_result_text(result, false)?) };
                let mut content = json!({"type":"tool_result","tool_use_id":id,"content":output});
                if *is_error { content["is_error"] = json!(true); }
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
            for c in &m.content {
                if let Content::Text(t) = c {
                    systems.push(json!({"type":"text","text":t}));
                } else {
                    return Err(unsupported("non-text system content"));
                }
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
                messages.push(json!({"role":role,"content":content}));
            }
        }
    }
    v = json!({"model":r.model,"messages":messages,"max_tokens":max,"stream":r.stream});
    if !systems.is_empty() {
        v["system"] = json!(systems);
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
        if v.get("tool_choice").is_none() { v["tool_choice"] = json!({"type":"auto"}); }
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
    Ok(v)
}
