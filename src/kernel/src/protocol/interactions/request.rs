use super::super::{Content, GenerateRequest, Message, request_support::*};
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
fn text(v: Ref<'_>) -> Result<Content> {
    allowed(v, &["type", "text", "annotations"])?;
    if v.at("type") != "text"
        || v.get("annotations")
            .is_some_and(|a| a.as_array().is_none_or(|a| !a.is_empty()))
    {
        return Err(unsupported(
            "Interactions media/annotations require native passthrough",
        ));
    }
    Ok(Content::Text(string(v, "text")?))
}
fn parts(v: Ref<'_>) -> Result<Vec<Content>> {
    v.as_array()
        .ok_or_else(|| Error::Invalid("Interactions content must be array".into()))?
        .iter()
        .map(text)
        .collect()
}
pub(super) fn decode(v: Ref<'_>) -> Result<GenerateRequest> {
    allowed(
        v,
        &[
            "model",
            "input",
            "system_instruction",
            "generation_config",
            "tools",
            "stream",
            "store",
            "background",
        ],
    )?;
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
    r.model = metadata(v)?.model;
    r.include_usage = true;
    if let Some(s) = v.get("system_instruction") {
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
            content: vec![text(input)?],
        });
    } else {
        let mut content_only = None;
        let mut content_parts = Vec::new();
        for item in input.as_array().ok_or_else(|| {
            Error::Invalid("Interactions input must be string/object/array".into())
        })? {
            let is_content = item.at("type") == "text";
            if content_only.is_some_and(|c| c != is_content) {
                return Err(unsupported("mixed Interactions content and steps"));
            }
            content_only = Some(is_content);
            match item.at("type").as_str() {
                Some("text") => content_parts.push(text(item)?),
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
                            id: string(item, "id")?,
                            name: string(item, "name")?,
                            arguments: item.at("arguments").to_owned(),
                        }],
                    });
                }
                Some("function_result") => {
                    allowed(item, &["type", "call_id", "name", "result", "is_error"])?;
                    if item
                        .get("is_error")
                        .is_some_and(|e| e.as_bool() != Some(false))
                    {
                        return Err(unsupported("Interactions error tool result"));
                    }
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
    if let Some(g) = v.get("generation_config") {
        allowed(
            g,
            &[
                "max_output_tokens",
                "temperature",
                "top_p",
                "stop_sequences",
                "tool_choice",
            ],
        )?;
        r.max_tokens = opt_u64(g, "max_output_tokens")?;
        r.temperature = opt_f64(g, "temperature")?;
        r.top_p = opt_f64(g, "top_p")?;
        if let Some(stop) = g.get("stop_sequences") {
            r.stop = crate::json::string_vec(stop)?;
        }
        if let Some(choice) = g.get("tool_choice") {
            r.tool_choice = Some(if let Some(mode) = choice.as_str() {
                match mode {
                    "auto" | "none" => json!(mode),
                    "any" => json!("required"),
                    _ => return Err(unsupported("Interactions tool choice mode")),
                }
            } else {
                allowed(choice, &["allowed_tools"])?;
                let a = choice.at("allowed_tools");
                allowed(a, &["mode", "tools"])?;
                let names = array(a, "tools")?;
                if a.at("mode") != "any" || names.len() != 1 {
                    return Err(unsupported(
                        "Interactions allowed_tools choice has no exact mapping",
                    ));
                }
                let name = names
                    .get(0)
                    .and_then(|n| n.as_str())
                    .ok_or_else(|| Error::Invalid("tool name must be string".into()))?;
                json!({"type":"function","function":{"name":name}})
            });
        }
    }
    if let Some(tools) = v.get("tools") {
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
    if let Some(choice) = &r.tool_choice {
        validate_choice(choice)?;
    }
    validate(r, v)
}
pub(super) fn encode(r: &GenerateRequest) -> Result<Value> {
    if r.reasoning.is_some() {
        return Err(unsupported(
            "reasoning controls require native Interactions",
        ));
    }
    let mut input = Vec::new();
    let mut system = Vec::new();
    for m in &r.messages {
        if m.role == "system" {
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
                Content::Text(t) => parts.push(json!({"type":"text","text":t})),
                Content::ToolCall {
                    id,
                    name,
                    arguments,
                } => {
                    if m.role != "assistant" || !arguments.is_object() {
                        return Err(unsupported("invalid Interactions tool call"));
                    }
                    flush(&mut input, &mut parts);
                    input.push(
                        json!({"type":"function_call","id":id,"name":name,"arguments":arguments}),
                    );
                }
                Content::ToolResult { id, name, result } => {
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
    if let Some(c) = &r.tool_choice {
        validate_choice(c)?;
        g["tool_choice"] = if let Some(mode) = c.as_str() {
            json!(if mode == "required" { "any" } else { mode })
        } else {
            json!({"allowed_tools":{"mode":"any","tools":[c["function"]["name"]]}})
        };
    }
    if !g.as_object().expect("object").is_empty() {
        v["generation_config"] = g;
    }
    if !r.tools.is_empty() {
        v["tools"] = json!(r.tools.iter().map(|t| json!({"type":"function","name":t.name,"description":t.description,"parameters":t.parameters})).collect::<Vec<_>>());
    }
    Ok(v)
}
