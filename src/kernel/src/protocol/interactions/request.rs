use super::super::{
    Content, GenerateRequest, Message, OutputFormat,
    media::{Media, MediaKind, MediaSource},
    request_support::*,
};
use crate::{Error, Result, json::Ref};
use serde_json::{Value, json};
pub(super) fn metadata(v: Ref<'_>) -> Result<super::RequestMetadata> {
    if v.get("model").is_some() == v.get("agent").is_some() {
        return Err(Error::Invalid(
            "Interactions requires exactly one of model or agent".into(),
        ));
    }
    let model = string(
        v,
        if v.get("agent").is_some() {
            "agent"
        } else {
            "model"
        },
    )?;
    if model.is_empty() || model.len() > 256 {
        return Err(Error::Invalid("invalid Interactions model/agent".into()));
    }
    if v.get("stream").is_some_and(|v| !v.is_boolean()) {
        return Err(Error::Invalid("stream must be boolean".into()));
    }
    Ok(super::RequestMetadata {
        model,
        stream: v.at("stream").as_bool().unwrap_or(false),
        include_usage: true,
    })
}
fn part(v: Ref<'_>) -> Result<Content> {
    let kind = match v.at("type").as_str() {
        Some("text") => {
            allowed(v, &["type", "text", "annotations"])?;
            return Ok(Content::Text(super::super::media::cited_text(
                &string(v, "text")?,
                v.at("annotations"),
            )?));
        }
        Some("image") => MediaKind::Image,
        Some("audio") => MediaKind::Audio,
        Some("video") => MediaKind::Video,
        Some("document") => MediaKind::Document,
        _ => return Err(unsupported("Interactions content type")),
    };
    allowed(v, &["type", "mime_type", "data", "uri"])?;
    let mime = string(v, "mime_type")?;
    let medium = match (v.get("data"), v.get("uri")) {
        (Some(_), None) => Media {
            kind,
            mime_type: mime,
            source: MediaSource::Base64 {
                data: string(v, "data")?,
            },
            filename: None,
            detail: None,
        },
        (None, Some(_)) => Media::url(kind, &string(v, "uri")?, &mime)?,
        _ => {
            return Err(Error::Invalid(
                "Interactions media requires one source".into(),
            ));
        }
    };
    medium.validate()?;
    Ok(Content::Media(medium))
}
fn parts(v: Ref<'_>) -> Result<Vec<Content>> {
    v.as_array()
        .ok_or_else(|| Error::Invalid("Interactions content must be array".into()))?
        .iter()
        .map(part)
        .collect()
}
pub(super) fn decode(v: Ref<'_>) -> Result<GenerateRequest> {
    allowed(v, super::super::request_fields::INTERACTIONS)?;
    if !v.at("previous_interaction_id").is_null() {
        return Err(unsupported(
            "previous_interaction_id requires native Interactions",
        ));
    }
    for key in ["store", "background"] {
        if let Some(flag) = v.get(key) {
            if !flag.is_boolean() {
                return Err(Error::Invalid(format!("{key} must be boolean")));
            }
            if flag.as_bool() == Some(true) {
                return Err(unsupported(
                    "stateful/background Interactions require native passthrough",
                ));
            }
        }
    }
    let mut r = base(v);
    r.generation_options = super::super::generation::decode(v, "gemini-interactions")?;
    r.model = metadata(v)?.model;
    r.include_usage = true;
    if let Some(s) = v.get("system_instruction").filter(|x| !x.is_null()) {
        r.messages.push(Message {
            role: "system".into(),
            content: vec![Content::Text(
                s.as_str()
                    .ok_or_else(|| Error::Invalid("system_instruction must be string".into()))?
                    .into(),
            )],
        });
    }
    let input = v.at("input");
    if let Some(s) = input.as_str() {
        r.messages.push(Message {
            role: "user".into(),
            content: vec![Content::Text(s.into())],
        });
    } else if input.is_object() {
        r.messages.push(Message {
            role: "user".into(),
            content: vec![part(input)?],
        });
    } else {
        let mut content_only = None;
        let mut content_parts = Vec::new();
        for item in input.as_array().ok_or_else(|| {
            Error::Invalid("Interactions input must be string/object/array".into())
        })? {
            let is_content = matches!(
                item.at("type").as_str(),
                Some("text" | "image" | "audio" | "video" | "document")
            );
            if content_only.is_some_and(|c| c != is_content) {
                return Err(unsupported("mixed Interactions content and steps"));
            }
            content_only = Some(is_content);
            match item.at("type").as_str() {
                _ if is_content => content_parts.push(part(item)?),
                Some("user_input" | "model_output") => {
                    allowed(item, &["type", "content"])?;
                    r.messages.push(Message {
                        role: if item.at("type") == "user_input" {
                            "user"
                        } else {
                            "assistant"
                        }
                        .into(),
                        content: parts(item.at("content"))?,
                    });
                }
                Some("function_call") => {
                    allowed(item, &["type", "id", "name", "arguments"])?;
                    r.messages.push(Message {
                        role: "assistant".into(),
                        content: vec![Content::ToolCall {
                            thought_signature: None,
                            id: string(item, "id")?,
                            name: string(item, "name")?,
                            arguments: item.at("arguments").to_owned(),
                        }],
                    });
                }
                Some("function_result") => {
                    allowed(item, &["type", "call_id", "name", "result", "is_error"])?;
                    let is_error = opt_bool(item, "is_error")?.unwrap_or(false);
                    let result = item.at("result");
                    if !result.is_string() && !result.is_object() {
                        return Err(unsupported(
                            "structured media function result requires native Interactions",
                        ));
                    }
                    r.messages.push(Message {
                        role: "tool".into(),
                        content: vec![Content::ToolResult {
                            id: string(item, "call_id")?,
                            name: item.get("name").map(|_| string(item, "name")).transpose()?,
                            result: result.to_owned(),
                            is_error,
                        }],
                    });
                }
                _ => return Err(unsupported("Interactions step requires native passthrough")),
            }
        }
        if !content_parts.is_empty() {
            r.messages.push(Message {
                role: "user".into(),
                content: content_parts,
            });
        }
    }
    let mut tool_subset = None;
    let mut strict_tools = false;
    if let Some(g) = v.get("generation_config").filter(|x| !x.is_null()) {
        allowed(g, super::super::request_fields::INTERACTIONS_GENERATION)?;
        r.reasoning = super::super::reasoning::interactions(g)?;
        r.max_tokens = opt_u64(g, "max_output_tokens")?;
        r.temperature = opt_f64(g, "temperature")?;
        r.top_p = opt_f64(g, "top_p")?;
        if let Some(stop) = g.get("stop_sequences") {
            r.stop = crate::json::string_vec(stop)?;
        }
        if let Some(choice) = g.get("tool_choice") {
            if let Some(mode) = choice.as_str() {
                strict_tools = mode == "validated";
                r.tool_choice = Some(match mode {
                    "auto" | "none" => json!(mode),
                    "any" => json!("required"),
                    "validated" => json!("auto"),
                    _ => return Err(unsupported("Interactions tool choice mode")),
                });
            } else {
                allowed(choice, &["allowed_tools"])?;
                let allowed = choice.at("allowed_tools");
                super::super::request_support::allowed(allowed, &["mode", "tools"])?;
                let mut mode = string(allowed, "mode")?;
                if mode == "validated" {
                    strict_tools = true;
                    mode = "auto".into();
                }
                tool_subset = Some((mode, crate::json::string_vec(allowed.at("tools"))?));
            }
        }
    }
    if let Some(format) = v.get("response_format").filter(|f| !f.is_null()) {
        let format = if let Some(list) = format.as_array() {
            if list.len() != 1 {
                return Err(unsupported("expected a single text response format"));
            }
            list.iter().next().unwrap()
        } else {
            format
        };
        if !v.at("response_mime_type").is_null() || !v.at("response_modalities").is_null() {
            return Err(Error::Invalid(
                "cannot mix response_format with legacy output fields".into(),
            ));
        }
        allowed(format, &["type", "mime_type", "schema"])?;
        if format.at("type") != "text" {
            return Err(unsupported("Interactions response format"));
        }
        r.output_format = text_format(format.at("mime_type"), format.at("schema"))?;
    } else {
        r.output_format = text_format(v.at("response_mime_type"), Ref::Compat(&Value::Null))?;
    }
    if let Some(tools) = v.get("tools").filter(|x| !x.is_null()) {
        for t in tools
            .as_array()
            .ok_or_else(|| Error::Invalid("tools must be array".into()))?
        {
            allowed(t, &["type", "name", "description", "parameters"])?;
            if t.at("type") != "function" {
                return Err(unsupported(
                    "Interactions hosted tools require native passthrough",
                ));
            }
            r.tools.push(tool(t, "parameters")?);
        }
    }
    if let Some((mode, names)) = tool_subset {
        restrict_tools(&mut r, &mode, &names)?;
    }
    if strict_tools {
        for tool in &mut r.tools {
            tool.strict = Some(true);
        }
    }
    if let Some(choice) = &r.tool_choice {
        validate_choice(choice)?;
    }
    validate(r, v)
}
fn text_format(mime: Ref<'_>, schema: Ref<'_>) -> Result<Option<OutputFormat>> {
    match mime.as_str() {
        Some("application/json") if schema.is_null() => Ok(Some(OutputFormat::JsonObject)),
        Some("application/json") => schema_format(schema, Ref::Compat(&Value::Null)).map(Some),
        Some("text/plain") if schema.is_null() => Ok(None),
        None if mime.is_null() && schema.is_null() => Ok(None),
        _ => Err(unsupported("Interactions text MIME type or schema")),
    }
}

pub(super) fn encode(r: &GenerateRequest) -> Result<Value> {
    let mut input = Vec::new();
    let mut system = Vec::new();
    for m in &r.messages {
        if matches!(m.role.as_str(), "system" | "developer") {
            if !input.is_empty() {
                return Err(unsupported(
                    "Gemini Interactions cannot preserve an inline system message",
                ));
            }
            for c in &m.content {
                if let Content::Text(t) = c {
                    system.push(t.as_str());
                } else {
                    return Err(unsupported("Interactions system instruction must be text"));
                }
            }
            continue;
        }
        if !["user", "assistant", "tool"].contains(&m.role.as_str()) {
            return Err(unsupported("Interactions message role"));
        }
        let mut parts = Vec::new();
        let flush = |input: &mut Vec<Value>, parts: &mut Vec<Value>| {
            if !parts.is_empty() {
                input.push(json!({"type":if m.role == "assistant" { "model_output" } else { "user_input" },"content":std::mem::take(parts)}));
            }
        };
        for c in &m.content {
            match c {
                Content::CacheBreakpoint { .. } => {
                    return Err(unsupported(
                        "prompt_cache_breakpoint requires an OpenAI target",
                    ));
                }
                Content::Annotations(_) => continue,
                Content::Text(t) => parts.push(json!({"type":"text","text":t})),
                Content::Media(m)
                    if m.detail.is_none() && m.filename.is_none() && !m.mime_type.is_empty() =>
                {
                    let kind = match m.kind {
                        MediaKind::Image => "image",
                        MediaKind::Audio => "audio",
                        MediaKind::Video => "video",
                        MediaKind::Document => "document",
                    };
                    let mut value = json!({"type":kind,"mime_type":m.mime_type});
                    match &m.source {
                        MediaSource::Url { url } => value["uri"] = json!(url),
                        MediaSource::Base64 { data } => value["data"] = json!(data),
                        _ => return Err(unsupported("provider-local Interactions file")),
                    }
                    parts.push(value);
                }
                Content::ToolCall {
                    id,
                    name,
                    arguments,
                    ..
                } => {
                    if m.role != "assistant" || !arguments.is_object() {
                        return Err(unsupported("invalid Interactions tool call"));
                    }
                    flush(&mut input, &mut parts);
                    input.push(
                        json!({"type":"function_call","id":id,"name":name,"arguments":arguments}),
                    );
                }
                Content::ToolResult {
                    id,
                    name,
                    result,
                    is_error,
                } => {
                    if !["tool", "user"].contains(&m.role.as_str())
                        || (!result.is_object() && !result.is_string())
                    {
                        return Err(unsupported("Interactions tool result mapping"));
                    }
                    flush(&mut input, &mut parts);
                    let mut v = json!({"type":"function_result","call_id":id,"result":result});
                    if let Some(name) = name {
                        v["name"] = json!(name);
                    }
                    if *is_error {
                        v["is_error"] = json!(true);
                    }
                    input.push(v);
                }
                _ => {
                    return Err(unsupported(
                        "Interactions media/refusal conversion requires native passthrough",
                    ));
                }
            }
        }
        flush(&mut input, &mut parts);
    }
    if input.is_empty() {
        return Err(Error::Invalid(
            "Interactions input must not be empty".into(),
        ));
    }
    let mut v = json!({"model":r.model,"input":input,"stream":r.stream,"store":false});
    if !system.is_empty() {
        v["system_instruction"] = json!(system.join("\n"));
    }
    let mut g = json!({});
    if let Some(n) = r.max_tokens {
        g["max_output_tokens"] = json!(n);
    }
    if let Some(n) = r.temperature {
        g["temperature"] = json!(n);
    }
    if let Some(n) = r.top_p {
        g["top_p"] = json!(n);
    }
    if !r.stop.is_empty() {
        g["stop_sequences"] = json!(r.stop);
    }
    let strict = r.tools.iter().any(|tool| tool.strict == Some(true));
    if let Some(c) = &r.tool_choice {
        validate_choice(c)?;
        g["tool_choice"] = if let Some(mode) = c.as_str() {
            json!(match mode {
                "required" => "any",
                "auto" if strict => "validated",
                mode => mode,
            })
        } else {
            json!({"allowed_tools":{"mode":"any","tools":[c["function"]["name"]]}})
        };
    }
    if strict && g.get("tool_choice").is_none() {
        g["tool_choice"] = json!("validated");
    }
    if !g.as_object().expect("object").is_empty() {
        v["generation_config"] = g;
    }
    if let Some(format) = &r.output_format {
        v["response_format"] = json!({"type":"text","mime_type":"application/json"});
        if let OutputFormat::JsonSchema { schema, .. } = format {
            v["response_format"]["schema"] = schema.clone();
        }
    }
    if !r.tools.is_empty() {
        if r.parallel_tool_calls == Some(false)
            && !r.tool_choice.as_ref().is_some_and(|c| c == "none")
        {
            return Err(unsupported(
                "Interactions route cannot enforce the requested tool constraints",
            ));
        }
        v["tools"] = json!(r.tools.iter().map(|t| json!({"type":"function","name":t.name,"description":t.description,"parameters":t.parameters})).collect::<Vec<_>>());
    }
    super::super::reasoning::encode(&r.reasoning, "gemini-interactions", &mut v)?;
    super::super::generation::write(r, "gemini-interactions", &mut v)?;
    Ok(v)
}
