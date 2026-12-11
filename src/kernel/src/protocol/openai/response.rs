use super::super::{Completion, Content, StopReason, Usage};
use crate::json::Array;
use crate::json::Ref;
use crate::{Error, Result};
use serde_json::{Value, json};

pub(super) fn decode_ref(v: Ref<'_>) -> Result<Completion> {
    let mut c = Completion {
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
    if let Some(t) = m.at("content").as_str() {
        c.content.push(Content::Text(super::super::media::cited_text(t, m.at("annotations"))?));
    } else if !m.at("content").is_null() {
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
    c.reason = parse_reason(&string(choice, "finish_reason")?)?;
    c.usage = usage(v.at("usage"));

    super::super::response_support::validate(c)
}

pub(super) fn usage(v: Ref<'_>) -> Usage {
    Usage {
        input: v.at("prompt_tokens").as_u64().unwrap_or(0),
        output: v.at("completion_tokens").as_u64().unwrap_or(0),
        cached_input: v.at("prompt_tokens_details").at("cached_tokens").as_u64(),
        cache_write_input: v.at("prompt_tokens_details").at("cache_write_tokens").as_u64(),
        reasoning_output: v.at("completion_tokens_details").at("reasoning_tokens").as_u64(),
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
        for part in &c.content {
            match part {
                Content::Reasoning{..}|Content::RedactedThinking(_)|Content::ReasoningDetails(_)=>{},
                Content::Text(t)=>text.push_str(t),
                Content::Refusal(t)=>{if refusal.replace(t).is_some(){return Err(Error::Unsupported("multiple refusal blocks cannot become one Chat refusal".into()));}},
                Content::ToolCall { id, name, arguments, thought_signature } => {
                    let mut call = json!({"id":id,"type":"function","function":{"name":name,"arguments":crate::json::to_string(arguments)?}});
                    super::attach_google_tool_signature(&mut call, thought_signature.as_deref());
                    tools.push(call);
                }
                _=>return Err(Error::Protocol("tool result in completion".into())),
            }
        }
        let mut m = json!({"role":"assistant","content":if text.is_empty()&&(!tools.is_empty()||refusal.is_some()){Value::Null}else{json!(text)}});
        m.as_object_mut().unwrap().extend(
            super::super::reasoning::chat_fields(&c.content)?
                .as_object()
                .unwrap()
                .clone(),
        );
        if let Some(refusal) = refusal {
            m["refusal"] = json!(refusal);
        }
        if !tools.is_empty() {
            m["tool_calls"] = json!(tools);
        }
        json!({"id":c.id,"object":"chat.completion","created":super::super::now(),"model":c.model,"choices":[{"index":0,"message":m,"finish_reason":reason}],"usage":wire_usage(c.usage)})
    })
}

pub(crate) fn parse_reason(s: &str) -> Result<StopReason> {
    match s {
        "stop" => Ok(StopReason::Stop),
        "length" => Ok(StopReason::Length),
        "tool_calls" => Ok(StopReason::ToolCalls),
        "content_filter" => Ok(StopReason::ContentFilter),
        _ => Err(Error::Unsupported(format!("finish reason {s}"))),
    }
}
pub(crate) fn wire_reason(reason: StopReason) -> Result<&'static str> {
    match reason {
        StopReason::Stop => Ok("stop"),
        StopReason::Length => Ok("length"),
        StopReason::ToolCalls => Ok("tool_calls"),
        StopReason::ContentFilter => Ok("content_filter"),
    }
}
