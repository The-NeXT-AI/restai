use super::super::request_support::*;
use super::super::{Content, GenerateRequest, Message};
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
            "stream",
            "max_tokens",
            "max_completion_tokens",
            "temperature",
            "top_p",
            "stop",
            "tools",
            "tool_choice",
            "stream_options",
            "n",
            "thinking",
            "reasoning_effort",
            "reasoning_split",
            "enable_thinking",
            "thinking_budget",
            "reasoning",
        ],
    )?;
    if v.get("n").is_some() && v.at("n") != 1 {
        return Err(unsupported("n != 1"));
    }
    r.reasoning = super::super::reasoning::decode(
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
    r.model = string(v, "model")?;
    if v.get("max_tokens").is_some() && v.get("max_completion_tokens").is_some() {
        return Err(Error::Invalid("specify only one token limit".into()));
    }
    r.max_tokens = opt_u64(v, "max_completion_tokens")?.or(opt_u64(v, "max_tokens")?);
    r.temperature = opt_f64(v, "temperature")?;
    r.top_p = opt_f64(v, "top_p")?;
    if let Some(opts) = v.get("stream_options") {
        allowed(opts, &["include_usage"])?;
        if opts.get("include_usage").is_some_and(|v| !v.is_boolean()) {
            return Err(Error::Invalid("include_usage must be boolean".into()));
        }
        r.include_usage = opts.at("include_usage").as_bool().unwrap_or(false);
    }
    if let Some(stop) = v.get("stop").filter(|x| !x.is_null()) {
        r.stop = if let Some(s) = stop.as_str() {
            vec![s.to_owned()]
        } else {
            crate::json::string_vec(stop)?
        };
    }
    for m in array(v, "messages")? {
        allowed(
            m,
            &[
                "role",
                "content",
                "tool_calls",
                "tool_call_id",
                "name",
                "reasoning_content",
                "reasoning",
                "reasoning_details",
            ],
        )?;
        let role = string(m, "role")?;
        if !["system", "user", "assistant", "tool"].contains(&role.as_str()) {
            return Err(unsupported(format!("role {role}")));
        }
        let tool_name = match m.get("name") {
            Some(_) if role == "tool" => Some(string(m, "name")?),
            Some(_) => {
                return Err(unsupported(
                    "field name; use same-protocol passthrough or a custom adapter",
                ));
            }
            None => None,
        };
        let mut reasoning = Vec::new();
        super::super::reasoning::chat_content(m, &mut reasoning)?;
        let cv = m.at("content");
        let mut content = if cv.is_array() {
            cv.as_array()
                .unwrap()
                .iter()
                .map(super::super::media::decode_openai)
                .collect::<Result<Vec<_>>>()?
        } else {
            texts(cv)?
        };
        if role == "tool" {
            content = vec![Content::ToolResult {
                id: string(m, "tool_call_id")?,
                name: tool_name,
                result: m.at("content").to_owned(),
            }];
        }
        if let Some(calls) = m.get("tool_calls") {
            for call in calls
                .as_array()
                .ok_or_else(|| Error::Invalid("tool_calls must be array".into()))?
            {
                if call.at("type") != "function" {
                    return Err(unsupported("non-function tool"));
                }
                allowed(call, &["id", "type", "function"])?;
                allowed(call.at("function"), &["name", "arguments"])?;
                content.push(Content::ToolCall {
                    id: string(call, "id")?,
                    name: string(call.at("function"), "name")?,
                    arguments: crate::json::from_str(
                        call.at("function")
                            .at("arguments")
                            .as_str()
                            .ok_or_else(|| {
                                Error::Invalid("tool arguments must be string".into())
                            })?,
                    )?,
                });
            }
        }
        reasoning.append(&mut content);
        r.messages.push(Message {
            role,
            content: reasoning,
        });
    }
    if let Some(tools) = v.get("tools") {
        for t in tools
            .as_array()
            .ok_or_else(|| Error::Invalid("tools must be array".into()))?
        {
            if t.at("type") != "function" {
                return Err(unsupported("non-function tool"));
            }
            allowed(t, &["type", "function"])?;
            let f = t.at("function");
            allowed(f, &["name", "description", "parameters"])?;
            r.tools.push(tool(f, "parameters")?);
        }
    }
    r.tool_choice = v.get("tool_choice").map(Ref::to_owned);

    validate(r, v)
}

pub(super) fn encode(r: &GenerateRequest) -> Result<Value> {
    let mut v = json!({});
    let mut messages = Vec::new();
    for m in &r.messages {
        let fields = super::super::reasoning::chat_fields(&m.content)?;
        if !fields.as_object().expect("object").is_empty() && m.role != "assistant" {
            return Err(Error::Invalid(
                "reasoning must be in assistant messages".into(),
            ));
        }
        let message_start = messages.len();
        let mut text = String::new();
        if m.content
            .iter()
            .any(|c| matches!(c, Content::Media(_) | Content::Refusal(_)))
        {
            let mut parts = Vec::new();
            for c in &m.content {
                parts.push(match c {
                    Content::Text(t) => json!({"type":"text","text":t}),
                    Content::Media(media) => super::super::media::encode_openai(media, false)?,
                    Content::Refusal(t) => json!({"type":"refusal","refusal":t}),
                    Content::Reasoning { .. }
                    | Content::RedactedThinking(_)
                    | Content::ReasoningDetails(_) => continue,
                    _ => {
                        return Err(Error::Unsupported(
                            "mixed media/tool message must use distinct messages".into(),
                        ));
                    }
                });
            }
            let mut msg = json!({"role":m.role,"content":parts});
            msg.as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            messages.push(msg);
            continue;
        }
        let mut calls = Vec::new();
        let flush = |messages: &mut Vec<Value>, text: &mut String, calls: &mut Vec<Value>| {
            if !text.is_empty() || !calls.is_empty() {
                let mut msg = json!({"role":if m.role=="tool"{"user"}else{&m.role},"content":std::mem::take(text)});
                if !calls.is_empty() {
                    msg["tool_calls"] = json!(std::mem::take(calls));
                }
                messages.push(msg);
            }
        };
        let before = messages.len();
        for c in &m.content {
            match c {
            Content::Reasoning{..}|Content::RedactedThinking(_)|Content::ReasoningDetails(_)=>{},
            Content::Text(t)=>text.push_str(t),
            Content::Media(_)|Content::Refusal(_)=>unreachable!("handled media branch"),
            Content::ToolCall{id,name,arguments}=>calls.push(json!({"id":id,"type":"function","function":{"name":name,"arguments":crate::json::to_string(arguments)?}})),
            Content::ToolResult{id,result,..}=>{flush(&mut messages,&mut text,&mut calls);messages.push(json!({"role":"tool","tool_call_id":id,"content":if let Some(s)=result.as_str(){s.to_owned()}else{crate::json::to_string(result)?}}));}
        }
        }
        flush(&mut messages, &mut text, &mut calls);
        if messages.len() == before {
            messages.push(json!({"role":m.role,"content":""}));
        }
        messages[message_start]
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
    }
    v["model"] = json!(r.model);
    v["messages"] = json!(messages);
    v["stream"] = json!(r.stream);
    if let Some(n) = r.max_tokens {
        v["max_tokens"] = json!(n);
    }
    if let Some(n) = r.temperature {
        v["temperature"] = json!(n);
    }
    if let Some(n) = r.top_p {
        v["top_p"] = json!(n);
    }
    if !r.stop.is_empty() {
        v["stop"] = json!(r.stop);
    }
    if !r.tools.is_empty() {
        v["tools"] = json!(r.tools.iter().map(|t|json!({"type":"function","function":{"name":t.name,"description":t.description,"parameters":t.parameters}})).collect::<Vec<_>>());
    }
    if let Some(t) = &r.tool_choice {
        validate_choice(t)?;
        v["tool_choice"] = t.clone();
    }
    // Request final usage to correctly translate into Messages/Gemini.
    if r.stream {
        v["stream_options"] = json!({"include_usage":true});
    }

    super::super::reasoning::encode(&r.reasoning, "openai", &mut v)?;
    Ok(v)
}
