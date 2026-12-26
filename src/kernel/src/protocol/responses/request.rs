use super::super::{Content, GenerateRequest, Message, media, request_support::*};
use crate::{Error, Result, json::Ref};
use serde_json::{Value, json};
pub(super) fn decode(v: Ref<'_>) -> Result<GenerateRequest> {
    // Stateful IDs, provider tools and unknown options cannot silently become stateless messages.
    allowed(v, super::super::request_fields::RESPONSES)?;
    for field in [
        "previous_response_id",
        "conversation",
        "prompt",
        "storage_routing",
        "context_management",
    ] {
        if !v.at(field).is_null() {
            return Err(unsupported(format!("{field} requires native Responses")));
        }
    }
    if let Some(image) = v.get("image").filter(|v| !v.is_null()) {
        allowed(image, &["context_compression"])?;
        if image
            .get("context_compression")
            .is_some_and(|m| m != "auto")
        {
            return Err(unsupported(
                "image.context_compression requires native Responses",
            ));
        }
    }
    // Only built-in tools consume this quota. The conversion path below
    // accepts custom functions exclusively and rejects every hosted tool.
    if opt_u64(v, "max_tool_calls")? == Some(0) {
        return Err(Error::Invalid("max_tool_calls must be positive".into()));
    }
    if v.at("store").as_bool() == Some(true) || v.at("background").as_bool() == Some(true) {
        return Err(unsupported(
            "Responses storage/background requires native Responses endpoint",
        ));
    }
    if v.get("truncation")
        .is_some_and(|t| !t.is_null() && t != "disabled")
    {
        return Err(unsupported(
            "automatic truncation requires native Responses",
        ));
    }
    let options = openai_options(v)?;
    if let Some(opts) = v.get("stream_options").filter(|v| !v.is_null()) {
        allowed(opts, &["include_obfuscation"])?;
        opt_bool(opts, "include_obfuscation")?;
        if v.at("stream").as_bool() != Some(true) {
            return Err(Error::Invalid("stream_options requires stream=true".into()));
        }
    }
    for key in ["store", "background"] {
        opt_bool(v, key)?;
    }
    let mut r = base(v);
    r.generation_options = super::super::generation::decode(v, "openai-responses")?;
    r.openai_options = options;
    r.reasoning = super::super::reasoning::decode(v, "openai-responses", &["reasoning"])?;
    r.model = string(v, "model")?;
    r.parallel_tool_calls = opt_bool(v, "parallel_tool_calls")?;
    if let Some(text) = v.get("text").filter(|text| !text.is_null()) {
        allowed(text, &["format", "verbosity"])?;
        r.output_format = decode_format(text.at("format"), false)?;
        r.verbosity = verbosity(text.at("verbosity"))?;
    }
    r.max_tokens = opt_u64(v, "max_output_tokens")?;
    r.temperature = opt_f64(v, "temperature")?;
    r.top_p = opt_f64(v, "top_p")?;
    r.include_usage = true;
    if let Some(s) = v.get("instructions").filter(|s| !s.is_null()) {
        r.messages.push(Message {
            role: "system".into(),
            content: vec![Content::Text(
                s.as_str()
                    .ok_or_else(|| Error::Invalid("instructions must be string".into()))?
                    .into(),
            )],
        });
    }
    if let Some(text) = v.at("input").as_str() {
        r.messages.push(Message {
            role: "user".into(),
            content: vec![Content::Text(text.into())],
        });
    } else {
        for item in array(v, "input")? {
            match item.at("type").as_str().unwrap_or("message") {
                "message" => {
                    allowed(item, &["type", "role", "content", "id", "status"])?;
                    let role = string(item, "role")?;
                    if !["user", "assistant", "system", "developer"].contains(&role.as_str()) {
                        return Err(unsupported("Responses message role"));
                    }
                    let content = if let Some(text) = item.at("content").as_str() {
                        vec![Content::Text(text.into())]
                    } else {
                        openai_parts(array(item, "content")?, &role)?
                    };
                    r.messages.push(Message { role, content });
                }
                "function_call" => {
                    allowed(
                        item,
                        &["type", "id", "call_id", "name", "arguments", "status"],
                    )?;
                    r.messages.push(Message {
                        role: "assistant".into(),
                        content: vec![Content::ToolCall {
                            thought_signature: None,
                            id: string(item, "call_id")?,
                            name: string(item, "name")?,
                            arguments: crate::json::from_str(&string(item, "arguments")?)?,
                        }],
                    });
                }
                "function_call_output" => {
                    allowed(item, &["type", "call_id", "output", "id", "status"])?;
                    let output = item.at("output");
                    if let Some(parts) = output.as_array() {
                        for part in parts {
                            media::decode_openai(part)?;
                        }
                    } else if !output.is_string() {
                        return Err(Error::Invalid(
                            "tool output must be text or content parts".into(),
                        ));
                    }
                    r.messages.push(Message {
                        role: "tool".into(),
                        content: vec![Content::ToolResult {
                            id: string(item, "call_id")?,
                            name: None,
                            result: output.to_owned(),
                            is_error: false,
                        }],
                    });
                }
                "reasoning" => {
                    // Reasoning history echoed back by clients: visible
                    // summaries become assistant reasoning and ride chat
                    // upstreams as reasoning_content. Encrypted provider state
                    // stays native-only (rejected by the field allowlist).
                    allowed(
                        item,
                        &["type", "id", "summary", "status", "encrypted_content"],
                    )?;
                    if !item.at("encrypted_content").is_null()
                        || item
                            .get("status")
                            .is_some_and(|s| !s.is_null() && s != "completed")
                    {
                        return Err(unsupported(
                            "encrypted or unfinished reasoning requires native Responses",
                        ));
                    }
                    let summary = array(item, "summary")?;
                    if summary.is_empty() {
                        return Err(unsupported(
                            "encrypted/empty reasoning history needs native Responses items",
                        ));
                    }
                    let mut content = Vec::new();
                    for part in summary.iter() {
                        allowed(part, &["type", "text"])?;
                        if part.at("type") != "summary_text" || !part.at("text").is_string() {
                            return Err(unsupported(
                                "reasoning summary part needs native Responses items",
                            ));
                        }
                        content.push(Content::Reasoning {
                            text: string(part, "text")?.into(),
                            signature: None,
                        });
                    }
                    r.messages.push(Message {
                        role: "assistant".into(),
                        content,
                    });
                }
                _ => {
                    return Err(unsupported(
                        "Responses item requires native Responses endpoint",
                    ));
                }
            }
        }
    }
    if let Some(tools) = v.get("tools").filter(|t| !t.is_null()) {
        for t in tools
            .as_array()
            .ok_or_else(|| Error::Invalid("tools must be array".into()))?
        {
            allowed(t, &["type", "name", "description", "parameters", "strict"])?;
            if t.at("type") != "function" {
                return Err(unsupported(
                    "provider tool requires native Responses endpoint",
                ));
            }
            let mut definition = tool(t, "parameters")?;
            if definition.strict.is_none() && strict_tool_schema(&definition.parameters) {
                definition.strict = Some(true);
            }
            r.tools.push(definition);
        }
    }
    set_openai_tool_choice(&mut r, v.at("tool_choice"), false)?;
    validate(r, v)
}
// An omitted Responses tool strict flag opts into strict decoding when the
// schema already fits the common closed-object subset. Other schemas retain
// best-effort behavior when translated to a protocol with no automatic detection.
fn strict_tool_schema(schema: &Value) -> bool {
    fn compatible(schema: &Value) -> bool {
        let Some(fields) = schema.as_object() else {
            return false;
        };
        if fields.keys().any(|key| {
            !matches!(
                key.as_str(),
                "type"
                    | "title"
                    | "description"
                    | "properties"
                    | "required"
                    | "additionalProperties"
                    | "items"
                    | "enum"
                    | "anyOf"
            )
        }) {
            return false;
        }
        if let Some(variants) = schema["anyOf"].as_array() {
            return !variants.is_empty() && variants.iter().all(compatible);
        }
        match schema["type"].as_str() {
            Some("object") => {
                let Some(properties) = schema["properties"].as_object() else {
                    return false;
                };
                let Some(required) = schema["required"].as_array() else {
                    return properties.is_empty() && schema["additionalProperties"] == false;
                };
                schema["additionalProperties"] == false
                    && properties.len() == required.len()
                    && properties.iter().all(|(key, value)| {
                        required.iter().any(|name| name == key) && compatible(value)
                    })
            }
            Some("array") => compatible(&schema["items"]),
            Some("string" | "integer" | "number" | "boolean" | "null") => true,
            _ => false,
        }
    }
    schema["type"] == "object" && compatible(schema)
}

pub(super) fn encode(r: &GenerateRequest) -> Result<Value> {
    if !r.stop.is_empty() {
        return Err(unsupported("Responses has no equivalent stop parameter"));
    }
    let mut input = Vec::new();
    for m in &r.messages {
        let mut parts = Vec::new();
        let flush = |input: &mut Vec<Value>, parts: &mut Vec<Value>| {
            if !parts.is_empty() {
                input.push(json!({"type":"message","role":m.role,"content":std::mem::take(parts)}));
            }
        };
        for c in &m.content {
            match c{
            Content::TextWithLogprobs { .. } => return Err(unsupported("token probabilities require an OpenAI output")),
            Content::Annotations(_) => continue,
            Content::Reasoning{signature:None,text}=>{flush(&mut input,&mut parts);input.push(json!({"type":"reasoning","id":format!("rs_{}",input.len()),"summary":[{"type":"summary_text","text":text}]}));},
            Content::Reasoning{signature:Some(_),..}|Content::RedactedThinking(_)|Content::ReasoningDetails(_)=>return Err(unsupported("reasoning history requires native Responses items")),
            Content::Text(text)=>parts.push(json!({"type":if m.role=="assistant"{"output_text"}else{"input_text"},"text":text})),
            Content::CacheBreakpoint { ttl } => mark_prefix(&mut parts, ttl.as_deref())?,
            Content::Media(media)=>parts.push(media::encode_openai(media,true)?),
            Content::Refusal(text)=>parts.push(json!({"type":"refusal","refusal":text})),
            Content::ToolCall{id,name,arguments, ..}=>{flush(&mut input,&mut parts);input.push(json!({"type":"function_call","call_id":id,"name":name,"arguments":crate::json::to_string(arguments)?}));},
            Content::ToolResult{id,result,is_error,..}=>{
                flush(&mut input,&mut parts);
                let output = if !is_error && (result.is_string() || result.as_array().is_some_and(|parts|
                    parts.iter().all(|part| media::decode_openai(Ref::Compat(part)).is_ok()))) {
                    result.clone()
                } else { json!(tool_result_text(result, *is_error)?) };
                input.push(json!({"type":"function_call_output","call_id":id,"output":output}));
            }
        }
        }
        flush(&mut input, &mut parts);
    }
    let mut v = json!({"model":r.model,"input":input,"stream":r.stream,"store":false});
    if let Some(n) = r.max_tokens {
        if n < 16 {
            return Err(Error::Invalid(
                "Responses requires max_output_tokens >= 16; refusing to raise the requested cap"
                    .into(),
            ));
        }
        v["max_output_tokens"] = json!(n);
    }
    if let Some(n) = r.temperature {
        v["temperature"] = json!(n);
    }
    if let Some(n) = r.top_p {
        v["top_p"] = json!(n);
    }
    if !r.tools.is_empty() {
        v["tools"]=json!(r.tools.iter().map(|t|json!({"type":"function","name":t.name,"description":t.description,"parameters":t.parameters,"strict":t.strict.unwrap_or(false)})).collect::<Vec<_>>());
    }
    if let Some(t) = &r.tool_choice {
        validate_choice(t)?;
        v["tool_choice"] = if t.is_string() {
            t.clone()
        } else {
            json!({"type":"function","name":t["function"]["name"]})
        };
    }
    if let Some(parallel) = r.parallel_tool_calls {
        v["parallel_tool_calls"] = json!(parallel);
    }
    if let Some(format) = &r.output_format {
        v["text"] = json!({"format":encode_openai_format(format, false)});
    }
    if let Some(verbosity) = &r.verbosity {
        v["text"]["verbosity"] = json!(verbosity);
    }
    super::super::reasoning::encode(&r.reasoning, "openai-responses", &mut v)?;
    super::super::generation::write(r, "openai-responses", &mut v)?;
    write_openai_options(r, &mut v)?;
    super::super::reasoning::normalize_openai_sampling(&r.model, "openai-responses", &mut v);
    Ok(v)
}
