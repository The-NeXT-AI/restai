use super::super::{Completion, Content, StopReason, Usage};
use crate::json::Array;
use crate::json::Ref;
use crate::{Error, Result};
use serde_json::{Value, json};

pub(super) fn decode_ref(v: Ref<'_>) -> Result<Completion> {
    let mut c = Completion {
        openai_metadata: super::super::serving::read(v, true)?,
        id: v.at("id").as_str().unwrap_or("restai").into(),
        model: v.at("model").as_str().unwrap_or_default().into(),
        content: Vec::new(),
        reason: StopReason::Stop,
        usage: Usage::default(),
    };
    let choices = array(v, "choices")?;
    if choices.len() != 1 {
        return Err(Error::Unsupported("multiple/empty choices".into()));
    }
    let choice = choices.get(0).expect("one choice");
    let m = choice.at("message");
    let fields = m
        .as_object()
        .ok_or_else(|| Error::Protocol("completion message must be object".into()))?;
    for key in fields.keys() {
        if ![
            "role",
            "content",
            "tool_calls",
            "refusal",
            "reasoning_content",
            "reasoning",
            "reasoning_details",
            "annotations",
            "file_annotations",
            "function_call",
        ]
        .contains(&key)
        {
            return Err(Error::Unsupported(format!(
                "completion message field {key}"
            )));
        }
    }
    super::super::reasoning::chat_content(m, &mut c.content)?;
    if let Some(refusal) = m.get("refusal").filter(|r| !r.is_null()) {
        c.content.push(Content::Refusal(
            refusal
                .as_str()
                .ok_or_else(|| Error::Protocol("refusal must be string".into()))?
                .into(),
        ));
    }
    let probs = super::super::response_support::chat_probs(choice)?;
    if let Some(t) = m.at("content").as_str() {
        c.content.push(super::super::response_support::with_probs(
            Content::Text(t.into()),
            probs,
        )?);
        super::super::media::push_annotations(&mut c.content, m.at("annotations"))?;
        super::super::media::push_annotations(&mut c.content, m.at("file_annotations"))?;
    } else if !m.at("content").is_null() || !probs.is_empty() {
        return Err(Error::Unsupported("non-text completion content".into()));
    }
    if let Some(calls) = m.get("tool_calls").filter(|v| !v.is_null()) {
        for call in calls
            .as_array()
            .ok_or_else(|| Error::Protocol("tool_calls must be array".into()))?
        {
            if call.at("type") != "function" {
                return Err(Error::Unsupported("non-function tool response".into()));
            }
            c.content.push(Content::ToolCall {
                thought_signature: super::google_tool_signature(call)?,
                id: string(call, "id")?,
                name: string(call.at("function"), "name")?,
                arguments: crate::json::from_str(&string(call.at("function"), "arguments")?)?,
            });
        }
    }
    if let Some(call) = m.get("function_call").filter(|call| !call.is_null()) {
        if c.content
            .iter()
            .any(|part| matches!(part, Content::ToolCall { .. }))
        {
            return Err(Error::Protocol("mixed Chat tool response dialects".into()));
        }
        c.content.push(Content::ToolCall {
            id: "call_legacy_0".into(),
            name: string(call, "name")?,
            arguments: crate::json::from_str(&string(call, "arguments")?)?,
            thought_signature: None,
        });
    }
    c.reason = parse_reason(&string(choice, "finish_reason")?)?;
    c.usage = usage(v.at("usage"));

    super::super::response_support::validate(c)
}

pub(super) fn usage(v: Ref<'_>) -> Usage {
    Usage {
        input: v.at("prompt_tokens").as_u64().unwrap_or(0),
        output: v.at("completion_tokens").as_u64().unwrap_or(0),
        cached_input: v
            .at("prompt_tokens_details")
            .at("cached_tokens")
            .as_u64()
            .or_else(|| v.at("prompt_cache_hit_tokens").as_u64()),
        cache_write_input: v
            .at("prompt_tokens_details")
            .at("cache_write_tokens")
            .as_u64(),
        reasoning_output: v
            .at("completion_tokens_details")
            .at("reasoning_tokens")
            .as_u64(),
    }
}
pub(super) fn wire_usage(usage: Usage) -> Value {
    let mut value = json!({"prompt_tokens":usage.input,"completion_tokens":usage.output,"total_tokens":usage.total()});
    if let Some(n) = usage.cached_input {
        value["prompt_tokens_details"]["cached_tokens"] = json!(n);
    }
    if let Some(n) = usage.cache_write_input {
        value["prompt_tokens_details"]["cache_write_tokens"] = json!(n);
    }
    if let Some(n) = usage.reasoning_output {
        value["completion_tokens_details"]["reasoning_tokens"] = json!(n);
    }
    value
}
fn string(v: Ref<'_>, field: &str) -> Result<String> {
    v.at(field)
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| Error::Protocol(format!("missing/string field {field}")))
}
fn array<'a>(v: Ref<'a>, field: &str) -> Result<Array<'a>> {
    v.at(field)
        .as_array()
        .ok_or_else(|| Error::Protocol(format!("missing/array field {field}")))
}

pub(super) fn encode(c: &Completion) -> Result<Value> {
    if c.content
        .iter()
        .any(|part| matches!(part, Content::ToolResult { .. }))
    {
        return Err(Error::Protocol("tool result in completion".into()));
    }
    let reason = wire_reason(c.reason)?;
    Ok({
        let mut text = String::new();
        let mut tools = Vec::new();
        let mut refusal = None;
        let mut annotations = Vec::new();
        let mut tokens = Vec::new();
        for part in &c.content {
            match part {
                Content::Reasoning { .. }
                | Content::RedactedThinking(_)
                | Content::ReasoningDetails(_) => {}
                Content::Text(t) => text.push_str(t),
                Content::TextWithLogprobs { text: t, logprobs } => {
                    text.push_str(t);
                    tokens.extend_from_slice(logprobs);
                }
                Content::Annotations(citations) => annotations.extend_from_slice(citations),
                Content::Refusal(t) => {
                    if refusal.replace(t).is_some() {
                        return Err(Error::Unsupported(
                            "multiple refusal blocks cannot become one Chat refusal".into(),
                        ));
                    }
                }
                Content::ToolCall {
                    id,
                    name,
                    arguments,
                    thought_signature,
                } => {
                    let mut call = json!({"id":id,"type":"function","function":{"name":name,"arguments":crate::json::to_string(arguments)?}});
                    super::attach_google_tool_signature(&mut call, thought_signature.as_deref());
                    tools.push(call);
                }
                _ => return Err(Error::Protocol("tool result in completion".into())),
            }
        }
        let mut m = json!({"role":"assistant","content":null});
        if !text.is_empty() || (tools.is_empty() && refusal.is_none()) {
            m["content"] = Value::String(text);
        }
        m.as_object_mut().unwrap().extend(
            super::super::reasoning::chat_fields(&c.content)?
                .as_object()
                .unwrap()
                .clone(),
        );
        if let Some(refusal) = refusal {
            m["refusal"] = json!(refusal);
        }
        attach_annotations(&mut m, annotations);
        if !tools.is_empty() {
            m["tool_calls"] = Value::Array(tools);
        }
        let mut output = json!({"id":c.id,"object":"chat.completion","created":super::super::now(),"model":c.model,"choices":[{"index":0,"message":null,"finish_reason":reason}],"usage":null});
        output["choices"][0]["message"] = m;
        output["usage"] = wire_usage(c.usage);
        if !tokens.is_empty() {
            output["choices"][0]["logprobs"] = json!({"content":tokens,"refusal":null});
        }
        super::super::serving::write(c.openai_metadata.as_deref(), true, &mut output)?;
        output
    })
}

pub(super) fn attach_annotations(message: &mut Value, citations: Vec<Value>) {
    let (urls, files): (Vec<_>, Vec<_>) = citations
        .into_iter()
        .partition(|c| c["type"] == "url_citation");
    if !urls.is_empty() {
        message["annotations"] = json!(
            urls.into_iter()
                .map(|mut citation| {
                    citation
                        .as_object_mut()
                        .expect("validated citation")
                        .remove("type");
                    json!({"type":"url_citation","url_citation":citation})
                })
                .collect::<Vec<_>>()
        );
    }
    if !files.is_empty() {
        message["file_annotations"] = Value::Array(files);
    }
}

pub(crate) fn parse_reason(s: &str) -> Result<StopReason> {
    match s {
        "stop" => Ok(StopReason::Stop),
        "length" => Ok(StopReason::Length),
        "tool_calls" | "function_call" => Ok(StopReason::ToolCalls),
        "content_filter" => Ok(StopReason::ContentFilter),
        _ => Err(Error::Unsupported(format!("finish reason {s}"))),
    }
}
pub(crate) fn wire_reason(reason: StopReason) -> Result<&'static str> {
    match reason {
        StopReason::Stop => Ok("stop"),
        StopReason::Length => Ok("length"),
        StopReason::PauseTurn => Err(Error::Unsupported(
            "pause_turn requires a resumable Messages client".into(),
        )),
        StopReason::MaxMessages | StopReason::Steered | StopReason::ReasoningDeadlineExceeded => {
            Err(Error::Unsupported(
                "incomplete reason requires a Responses client".into(),
            ))
        }
        StopReason::ToolCalls => Ok("tool_calls"),
        StopReason::ContentFilter => Ok("content_filter"),
    }
}
