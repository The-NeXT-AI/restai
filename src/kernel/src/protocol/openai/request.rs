use super::super::request_support::*;
use super::super::{Content, GenerateRequest, Message};
use crate::json::Ref;
use crate::{Error, Result};
use serde_json::{Value, json};

/// Compatibility conversion already owns the JSON tree. Move text out of
/// it instead of copying the prompt again. Borrowed inputs use decode_ref.
pub(super) fn decode_owned(mut value: Value) -> Result<GenerateRequest> {
    let Some(body) = value.as_object_mut().filter(|body| plain_chat(body)) else {
        return decode_ref(Ref::Compat(&value));
    };
    let messages = body
        .get_mut("messages")
        .expect("plain Chat messages")
        .take();
    let v = Ref::Compat(&value);
    let mut r = base(v);
    r.max_tokens = opt_u64(v, "max_tokens")?;
    r.temperature = opt_f64(v, "temperature")?;
    r.top_p = opt_f64(v, "top_p")?;
    let Value::Array(messages) = messages else {
        unreachable!("plain Chat messages")
    };
    for mut message in messages {
        let Value::String(role) = message["role"].take() else {
            unreachable!("plain Chat role")
        };
        let Value::String(text) = message["content"].take() else {
            unreachable!("plain Chat content")
        };
        r.messages.push(Message {
            role,
            content: vec![Content::Text(text)],
        });
    }
    validate(r, v)
}

pub(super) fn decode_ref(v: Ref<'_>) -> Result<GenerateRequest> {
    let mut r = base(v);
    r.generation_options = super::super::generation::decode(v, "openai")?;
    r.legacy_function_calls = v.get("functions").is_some_and(|f| !f.is_null())
        || v.get("function_call").is_some_and(|f| !f.is_null());
    r.verbosity = verbosity(v.at("verbosity"))?;
    allowed(v, super::super::request_fields::CHAT)?;
    if v.get("n").is_some_and(|v| !v.is_null() && v != 1) {
        return Err(unsupported("n != 1"));
    }
    if let Some(options) = v.get("prompt_cache_options").filter(|v| !v.is_null()) {
        allowed(options, &["mode", "ttl"])?;
        if options.at("ttl") == "12h" {
            return Err(unsupported("12h cache TTL requires Responses"));
        }
    }
    for key in ["audio", "prediction", "web_search_options"] {
        if !v.at(key).is_null() {
            return Err(unsupported(format!("{key} requires native Chat")));
        }
    }
    if let Some(bias) = v.get("logit_bias").filter(|b| !b.is_null()) {
        let map = bias
            .as_object()
            .ok_or_else(|| Error::Invalid("logit_bias must be an object".into()))?;
        for (id, value) in map.iter() {
            if !id.bytes().all(|b| b.is_ascii_digit())
                || id.parse::<u32>().is_err()
                || value
                    .as_f64()
                    .is_none_or(|v| !(-100.0..=100.0).contains(&v))
            {
                return Err(Error::Invalid("invalid logit_bias token or value".into()));
            }
            if value.as_f64() != Some(0.0) {
                return Err(unsupported("nonzero logit_bias requires native Chat"));
            }
        }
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
    r.openai_options = openai_options(v)?;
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
    let mut legacy_calls =
        std::collections::HashMap::<String, std::collections::VecDeque<String>>::new();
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
                "audio",
                "refusal",
            ],
        )?;
        let mut role = string(m, "role")?;
        if ![
            "system",
            "developer",
            "user",
            "assistant",
            "tool",
            "function",
        ]
        .contains(&role.as_str())
        {
            return Err(unsupported(format!("role {role}")));
        }
        if !m.at("audio").is_null() {
            return Err(unsupported("assistant audio history requires native Chat"));
        }
        let tool_name = match m.get("name").filter(|x| !x.is_null()) {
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
            openai_parts(cv.as_array().unwrap(), &role)?
        } else {
            texts(cv)?
        };
        if !m.at("refusal").is_null() {
            if role != "assistant" || content.iter().any(|c| matches!(c, Content::Refusal(_))) {
                return Err(Error::Invalid(
                    "refusal needs an assistant message and a single representation".into(),
                ));
            }
            content.push(Content::Refusal(string(m, "refusal")?));
        }
        if role == "tool" || role == "function" {
            let id = if role == "function" {
                role = "tool".into();
                tool_name
                    .as_ref()
                    .and_then(|name| legacy_calls.get_mut(name))
                    .and_then(|calls| calls.pop_front())
                    .ok_or_else(|| {
                        Error::Invalid("legacy function result has no matching call".into())
                    })?
            } else {
                string(m, "tool_call_id")?
            };
            content = vec![Content::ToolResult {
                id,
                name: tool_name,
                result: m.at("content").to_owned(),
                is_error: false,
            }];
        }
        if let Some(call) = m.get("function_call").filter(|call| !call.is_null()) {
            if !m.at("tool_calls").is_null() {
                return Err(Error::Invalid("mixed legacy and modern tool calls".into()));
            }
            allowed(call, &["name", "arguments"])?;
            let name = string(call, "name")?;
            let id = format!("restai_legacy_call_{index}");
            legacy_calls
                .entry(name.clone())
                .or_default()
                .push_back(id.clone());
            content.push(Content::ToolCall {
                thought_signature: None,
                id,
                name,
                arguments: crate::json::from_str(&string(call, "arguments")?)?,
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
            return Err(Error::Invalid(
                "mixed legacy and modern tool definitions".into(),
            ));
        }
        for f in functions
            .as_array()
            .ok_or_else(|| Error::Invalid("functions must be an array".into()))?
        {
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
        let structured = m.content.iter().any(|c| {
            matches!(
                c,
                Content::Media(_) | Content::Refusal(_) | Content::CacheBreakpoint { .. }
            )
        });
        let mut text = String::new();
        let mut parts = Vec::new();
        let mut calls = Vec::new();
        let flush = |messages: &mut Vec<Value>,
                     text: &mut String,
                     parts: &mut Vec<Value>,
                     calls: &mut Vec<Value>| {
            if text.is_empty() && parts.is_empty() && calls.is_empty() {
                return;
            }
            let content = if structured && !parts.is_empty() {
                Value::Array(std::mem::take(parts))
            } else {
                Value::String(std::mem::take(text))
            };
            let mut msg = json!({"role":if m.role=="tool"{"user"}else{&m.role}});
            msg["content"] = content;
            if !calls.is_empty() {
                msg["tool_calls"] = Value::Array(std::mem::take(calls));
            }
            messages.push(msg);
        };
        let before = messages.len();
        for c in &m.content {
            match c {
                Content::TextWithLogprobs { .. } => {
                    return Err(unsupported("token probabilities require an OpenAI output"));
                }
                Content::Annotations(_) => continue,
                Content::Reasoning { .. }
                | Content::RedactedThinking(_)
                | Content::ReasoningDetails(_) => {}
                Content::Text(t) if !structured => text.push_str(t),
                Content::Text(t) => parts.push(json!({"type":"text","text":t})),
                Content::Media(media) => {
                    parts.push(super::super::media::encode_openai(media, false)?)
                }
                Content::Refusal(t) => parts.push(json!({"type":"refusal","refusal":t})),
                Content::CacheBreakpoint { ttl } => mark_prefix(&mut parts, ttl.as_deref())?,
                Content::ToolCall {
                    id,
                    name,
                    arguments,
                    thought_signature,
                } => {
                    let mut call = json!({"id":id,"type":"function","function":{"name":name,"arguments":crate::json::to_string(arguments)?}});
                    super::attach_google_tool_signature(&mut call, thought_signature.as_deref());
                    calls.push(call);
                }
                Content::ToolResult {
                    id,
                    result,
                    is_error,
                    ..
                } => {
                    flush(&mut messages, &mut text, &mut parts, &mut calls);
                    messages.push(json!({"role":"tool","tool_call_id":id,"content":tool_result_text(result, *is_error)?}));
                }
            }
        }
        flush(&mut messages, &mut text, &mut parts, &mut calls);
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
    super::super::generation::write(r, "openai", &mut v)?;
    write_openai_options(r, &mut v)?;
    super::super::reasoning::normalize_openai_sampling(&r.model, "openai", &mut v);
    Ok(v)
}
