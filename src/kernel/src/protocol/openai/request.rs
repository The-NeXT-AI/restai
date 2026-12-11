use super::super::request_support::*;
use super::super::{Content, GenerateRequest, Message};
use crate::json::Ref;
use crate::{Error, Result};
use serde_json::{Value, json};

pub(super) fn decode_ref(v: Ref<'_>) -> Result<GenerateRequest> {
    let mut r = base(v);
    r.legacy_function_calls = v.get("functions").is_some_and(|f| !f.is_null())
        || v.get("function_call").is_some_and(|f| !f.is_null());
    r.verbosity = verbosity(v.at("verbosity"))?;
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
            "response_format",
            "verbosity",
            "parallel_tool_calls",
            "metadata",
            "functions",
            "function_call",
            "n",
            "thinking",
            "reasoning_effort",
            "reasoning_split",
            "enable_thinking",
            "thinking_budget",
            "reasoning",
        ],
    )?;
    if v.get("n").is_some_and(|v| !v.is_null() && v != 1) {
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
    r.parallel_tool_calls = opt_bool(v, "parallel_tool_calls")?;
    r.output_format = decode_format(v.at("response_format"), true)?;
    check_metadata(v)?;
    if !v.at("max_tokens").is_null() && !v.at("max_completion_tokens").is_null() {
        return Err(Error::Invalid("specify only one token limit".into()));
    }
    r.max_tokens = opt_u64(v, "max_completion_tokens")?.or(opt_u64(v, "max_tokens")?);
    r.temperature = opt_f64(v, "temperature")?;
    r.top_p = opt_f64(v, "top_p")?;
    if let Some(opts) = v.get("stream_options").filter(|opts| !opts.is_null()) {
        allowed(opts, &["include_usage", "include_obfuscation"])?;
        opt_bool(opts, "include_obfuscation")?;
        r.include_usage = opt_bool(opts, "include_usage")?.unwrap_or(false);
    }
    if let Some(stop) = v.get("stop").filter(|x| !x.is_null()) {
        r.stop = if let Some(s) = stop.as_str() {
            vec![s.to_owned()]
        } else {
            crate::json::string_vec(stop)?
        };
    }
    let mut legacy_calls = std::collections::HashMap::<String, std::collections::VecDeque<String>>::new();
    for (index, m) in array(v, "messages")?.iter().enumerate() {
        allowed(
            m,
            &[
                "role",
                "content",
                "tool_calls",
                "function_call",
                "tool_call_id",
                "name",
                "reasoning_content",
                "reasoning",
                "reasoning_details",
            ],
        )?;
        let mut role = string(m, "role")?;
        if !["system", "developer", "user", "assistant", "tool", "function"].contains(&role.as_str()) {
            return Err(unsupported(format!("role {role}")));
        }
        let tool_name = match m.get("name") {
            Some(_) if ["tool", "function"].contains(&role.as_str()) => Some(string(m, "name")?),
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
        if role == "tool" || role == "function" {
            let id = if role == "function" {
                role = "tool".into();
                tool_name.as_ref().and_then(|name| legacy_calls.get_mut(name))
                    .and_then(|calls| calls.pop_front())
                    .ok_or_else(|| Error::Invalid("legacy function result has no matching call".into()))?
            } else {
                string(m, "tool_call_id")?
            };
            content = vec![Content::ToolResult {
                id, name: tool_name, result: m.at("content").to_owned(), is_error: false,
            }];
        }
        if let Some(call) = m.get("function_call").filter(|call| !call.is_null()) {
            if !m.at("tool_calls").is_null() {
                return Err(Error::Invalid("mixed legacy and modern tool calls".into()));
            }
            allowed(call, &["name", "arguments"])?;
            let name = string(call, "name")?;
            let id = format!("restai_legacy_call_{index}");
            legacy_calls.entry(name.clone()).or_default().push_back(id.clone());
            content.push(Content::ToolCall {
                thought_signature: None,
                id, name, arguments: crate::json::from_str(&string(call, "arguments")?)?,
            });
        }
        if let Some(calls) = m.get("tool_calls").filter(|calls| !calls.is_null()) {
            for call in calls
                .as_array()
                .ok_or_else(|| Error::Invalid("tool_calls must be array".into()))?
            {
                if call.at("type") != "function" {
                    return Err(unsupported("non-function tool"));
                }
                allowed(call, &["id", "type", "function", "extra_content"])?;
                allowed(call.at("function"), &["name", "arguments"])?;
                content.push(Content::ToolCall {
                    thought_signature: super::google_tool_signature(call)?,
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
    if let Some(tools) = v.get("tools").filter(|tools| !tools.is_null()) {
        for t in tools
            .as_array()
            .ok_or_else(|| Error::Invalid("tools must be array".into()))?
        {
            if t.at("type") != "function" {
                return Err(unsupported("non-function tool"));
            }
            allowed(t, &["type", "function"])?;
            let f = t.at("function");
            allowed(f, &["name", "description", "parameters", "strict"])?;
            r.tools.push(tool(f, "parameters")?);
        }
    }
    if let Some(functions) = v.get("functions").filter(|functions| !functions.is_null()) {
        if !v.at("tools").is_null() {
            return Err(Error::Invalid("mixed legacy and modern tool definitions".into()));
        }
        for f in functions.as_array().ok_or_else(|| Error::Invalid("functions must be an array".into()))? {
            allowed(f, &["name", "description", "parameters"])?;
            r.tools.push(tool(f, "parameters")?);
        }
    }
    if let Some(choice) = v.get("function_call").filter(|choice| !choice.is_null()) {
        if !v.at("tool_choice").is_null() {
            return Err(Error::Invalid("mixed legacy and modern tool choice".into()));
        }
        let choice = if let Some(mode) = choice.as_str() {
            json!(mode)
        } else {
            allowed(choice, &["name"])?;
            json!({"type":"function","function":{"name":string(choice, "name")?}})
        };
        validate_choice(&choice)?;
        r.tool_choice = Some(choice);
    } else {
        set_openai_tool_choice(&mut r, v.at("tool_choice"), true)?;
    }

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
            Content::Annotations(_) => continue,
            Content::Reasoning{..}|Content::RedactedThinking(_)|Content::ReasoningDetails(_)=>{},
            Content::Text(t)=>text.push_str(t),
            Content::Media(_)|Content::Refusal(_)=>unreachable!("handled media branch"),
            Content::ToolCall { id, name, arguments, thought_signature } => {
                let mut call = json!({"id":id,"type":"function","function":{"name":name,"arguments":crate::json::to_string(arguments)?}});
                super::attach_google_tool_signature(&mut call, thought_signature.as_deref());
                calls.push(call);
            }
            Content::ToolResult{id,result,is_error,..}=>{flush(&mut messages,&mut text,&mut calls);messages.push(json!({"role":"tool","tool_call_id":id,"content":tool_result_text(result, *is_error)?}));}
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
        let key = if super::super::reasoning::modern_openai_token_limit(&r.model) {
            "max_completion_tokens"
        } else {
            "max_tokens"
        };
        v[key] = json!(n);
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
        v["tools"] = json!(r.tools.iter().map(|tool| {
            let mut function = json!({"name":tool.name,"description":tool.description,"parameters":tool.parameters});
            if let Some(strict) = tool.strict { function["strict"] = json!(strict); }
            json!({"type":"function","function":function})
        }).collect::<Vec<_>>());
    }
    if let Some(t) = &r.tool_choice {
        validate_choice(t)?;
        v["tool_choice"] = t.clone();
    }
    if let Some(parallel) = r.parallel_tool_calls {
        v["parallel_tool_calls"] = json!(parallel);
    }
    if let Some(verbosity) = &r.verbosity {
        v["verbosity"] = json!(verbosity);
    }
    if let Some(format) = &r.output_format {
        v["response_format"] = encode_openai_format(format, true);
    }
    // Request final usage to correctly translate into Messages/Gemini.
    if r.stream {
        v["stream_options"] = json!({"include_usage":true});
    }

    super::super::reasoning::encode(&r.reasoning, "openai", &mut v)?;
    super::super::reasoning::normalize_openai_sampling(&r.model, "openai", &mut v);
    Ok(v)
}
