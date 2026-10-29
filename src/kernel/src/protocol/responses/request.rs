use super::super::{Content, GenerateRequest, Message, media, request_support::*};
use crate::{Error, Result, json::Ref};
use serde_json::{Value, json};
pub(super) fn decode(v: Ref<'_>) -> Result<GenerateRequest> {
    // Stateful IDs, provider tools and unknown options cannot silently become stateless messages.
    allowed(
        v,
        &[
            "model",
            "input",
            "instructions",
            "max_output_tokens",
            "stream",
            "temperature",
            "top_p",
            "tools",
            "tool_choice",
            "store",
            "background",
            "metadata",
            "reasoning",
        ],
    )?;
    if v.at("store").as_bool() == Some(true)
        || v.at("background").as_bool() == Some(true)
        || v.get("metadata").is_some()
    {
        return Err(unsupported(
            "Responses storage/background/metadata requires native Responses endpoint",
        ));
    }
    for key in ["store", "background"] {
        if v.get(key).is_some_and(|x| !x.is_boolean()) {
            return Err(Error::Invalid(format!("{key} must be boolean")));
        }
    }
    let mut r = base(v);
    r.reasoning = super::super::reasoning::decode(v, "openai-responses", &["reasoning"])?;
    r.model = string(v, "model")?;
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
                    let role = if role == "developer" {
                        "system".into()
                    } else {
                        role
                    };
                    if !["user", "assistant", "system"].contains(&role.as_str()) {
                        return Err(unsupported("Responses message role"));
                    }
                    let content = if let Some(text) = item.at("content").as_str() {
                        vec![Content::Text(text.into())]
                    } else {
                        array(item, "content")?
                            .iter()
                            .map(media::decode_openai)
                            .collect::<Result<Vec<_>>>()?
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
                            id: string(item, "call_id")?,
                            name: string(item, "name")?,
                            arguments: crate::json::from_str(&string(item, "arguments")?)?,
                        }],
                    });
                }
                "function_call_output" => {
                    allowed(item, &["type", "call_id", "output", "id", "status"])?;
                    if !item.at("output").is_string() {
                        return Err(unsupported(
                            "structured function output needs native Responses; it cannot be stringified losslessly",
                        ));
                    }
                    r.messages.push(Message {
                        role: "tool".into(),
                        content: vec![Content::ToolResult {
                            id: string(item, "call_id")?,
                            name: None,
                            result: item.at("output").to_owned(),
                        }],
                    });
                }
                "reasoning" => {
                    // Reasoning history echoed back by clients: visible
                    // summaries become assistant reasoning and ride chat
                    // upstreams as reasoning_content. Encrypted provider state
                    // stays native-only (rejected by the field allowlist).
                    allowed(item, &["type", "id", "summary"])?;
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
    if let Some(tools) = v.get("tools") {
        for t in tools
            .as_array()
            .ok_or_else(|| Error::Invalid("tools must be array".into()))?
        {
            allowed(t, &["type", "name", "description", "parameters", "strict"])?;
            if t.at("type") != "function" || t.at("strict").as_bool() == Some(true) {
                return Err(unsupported(
                    "provider/strict tool requires native Responses endpoint",
                ));
            }
            r.tools.push(tool(t, "parameters")?);
        }
    }
    if let Some(t) = v.get("tool_choice") {
        r.tool_choice = Some(if t.is_string() {
            t.to_owned()
        } else {
            allowed(t, &["type", "name"])?;
            if t.at("type") != "function" {
                return Err(unsupported("non-function tool choice"));
            }
            json!({"type":"function","function":{"name":string(t,"name")?}})
        });
    }
    validate(r, v)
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
            Content::Reasoning{signature:None,text}=>{flush(&mut input,&mut parts);input.push(json!({"type":"reasoning","id":format!("rs_{}",input.len()),"summary":[{"type":"summary_text","text":text}]}));},
            Content::Reasoning{signature:Some(_),..}|Content::RedactedThinking(_)|Content::ReasoningDetails(_)=>return Err(unsupported("reasoning history requires native Responses items")),
            Content::Text(text)=>parts.push(json!({"type":if m.role=="assistant"{"output_text"}else{"input_text"},"text":text})),
            Content::Media(media)=>parts.push(media::encode_openai(media,true)?),
            Content::Refusal(text)=>parts.push(json!({"type":"refusal","refusal":text})),
            Content::ToolCall{id,name,arguments}=>{flush(&mut input,&mut parts);input.push(json!({"type":"function_call","call_id":id,"name":name,"arguments":crate::json::to_string(arguments)?}));},
            Content::ToolResult{id,result,..}=>{flush(&mut input,&mut parts);input.push(json!({"type":"function_call_output","call_id":id,"output":if result.is_string(){result.clone()}else{json!(crate::json::to_string(result)?)}}));}
        }
        }
        flush(&mut input, &mut parts);
    }
    let mut v = json!({"model":r.model,"input":input,"stream":r.stream,"store":false});
    if let Some(n) = r.max_tokens {
        v["max_output_tokens"] = json!(n);
    }
    if let Some(n) = r.temperature {
        v["temperature"] = json!(n);
    }
    if let Some(n) = r.top_p {
        v["top_p"] = json!(n);
    }
    if !r.tools.is_empty() {
        v["tools"]=json!(r.tools.iter().map(|t|json!({"type":"function","name":t.name,"description":t.description,"parameters":t.parameters,"strict":false})).collect::<Vec<_>>());
    }
    if let Some(t) = &r.tool_choice {
        validate_choice(t)?;
        v["tool_choice"] = if t.is_string() {
            t.clone()
        } else {
            json!({"type":"function","name":t["function"]["name"]})
        };
    }
    super::super::reasoning::encode(&r.reasoning, "openai-responses", &mut v)?;
    Ok(v)
}
