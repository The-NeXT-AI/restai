use super::super::{Completion, Content, StopReason, Usage};
use crate::json::Ref;
use crate::{Error, Result};
use serde_json::{Value, json};

pub(super) fn decode_ref(v: Ref<'_>) -> Result<Completion> {
    let mut c = Completion {
        openai_metadata: None,
        id: v.at("id").as_str().unwrap_or("restai").into(),
        model: v.at("model").as_str().unwrap_or_default().into(),
        content: Vec::new(),
        reason: StopReason::Stop,
        usage: Usage::default(),
    };
    c.id = string(v, "id")?;
    c.model = string(v, "model")?;
    c.reason = parse_reason(&string(v, "stop_reason")?)?;
    if v.at("incomplete_content")
        .as_array()
        .is_some_and(|a| !a.is_empty())
        || v.at("stop_details").at("resumption").get("token").is_some()
    {
        return Err(Error::Unsupported(
            "resumable output requires native Anthropic Messages".into(),
        ));
    }
    c.content = super::request::anthropic_content(v.at("content"))?;
    if c.reason == StopReason::ContentFilter {
        for part in &mut c.content {
            if let Content::Text(text) = part {
                *part = Content::Refusal(std::mem::take(text));
            }
        }
    }
    let mut uncached_input = 0;
    update_usage(v.at("usage"), &mut uncached_input, &mut c.usage);

    super::super::response_support::validate(c)
}

fn string(v: Ref<'_>, field: &str) -> Result<String> {
    v.at(field)
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| Error::Protocol(format!("missing/string field {field}")))
}

pub(super) fn encode(c: &Completion) -> Result<Value> {
    if c.openai_metadata
        .as_ref()
        .is_some_and(|m| m.moderation.is_some())
    {
        return Err(Error::Unsupported(
            "moderation results require an OpenAI client".into(),
        ));
    }
    if c.content
        .iter()
        .any(|part| matches!(part, Content::ToolResult { .. }))
    {
        return Err(Error::Protocol("tool result in completion".into()));
    }
    let reason = if c
        .content
        .iter()
        .any(|part| matches!(part, Content::Refusal(_)))
    {
        "refusal"
    } else {
        wire_reason(c.reason)?
    };
    Ok({
        json!({"id":c.id,"type":"message","role":"assistant","model":c.model,"content":super::request::anthropic_blocks(&c.content)?,"stop_reason":reason,"stop_sequence":null,"usage":wire_usage(c.usage)})
    })
}

pub(crate) fn parse_reason(s: &str) -> Result<StopReason> {
    match s {
        "end_turn" => Ok(StopReason::Stop),
        "stop_sequence" => Ok(StopReason::Stop),
        "max_tokens" | "model_context_window_exceeded" => Ok(StopReason::Length),
        "pause_turn" => Ok(StopReason::PauseTurn),
        "schema_enforcement_failed" => Err(Error::Protocol(
            "Claude schema enforcement failed; discard all output and tool calls".into(),
        )),
        "refusal" => Ok(StopReason::ContentFilter),
        "tool_use" => Ok(StopReason::ToolCalls),
        _ => Err(Error::Unsupported(format!("finish reason {s}"))),
    }
}
pub(crate) fn wire_reason(reason: StopReason) -> Result<&'static str> {
    match reason {
        StopReason::Stop => Ok("end_turn"),
        StopReason::Length => Ok("max_tokens"),
        StopReason::PauseTurn => Ok("pause_turn"),
        StopReason::MaxMessages | StopReason::Steered | StopReason::ReasoningDeadlineExceeded => {
            Err(Error::Unsupported(
                "incomplete reason requires a Responses client".into(),
            ))
        }
        StopReason::ToolCalls => Ok("tool_use"),
        StopReason::ContentFilter => Ok("refusal"),
    }
}

pub(super) fn update_usage(v: Ref<'_>, uncached_input: &mut u64, usage: &mut Usage) {
    if let Some(n) = v.at("input_tokens").as_u64() {
        *uncached_input = n;
    }
    if let Some(n) = v.at("output_tokens").as_u64() {
        usage.output = n;
    }
    if let Some(n) = v.at("cache_read_input_tokens").as_u64() {
        usage.cached_input = Some(n);
    }
    if let Some(n) = v.at("cache_creation_input_tokens").as_u64() {
        usage.cache_write_input = Some(n);
    }
    usage.input = uncached_input
        .saturating_add(usage.cached_input.unwrap_or(0))
        .saturating_add(usage.cache_write_input.unwrap_or(0));
}

pub(super) fn wire_usage(usage: Usage) -> Value {
    let input = usage
        .input
        .saturating_sub(usage.cached_input.unwrap_or(0))
        .saturating_sub(usage.cache_write_input.unwrap_or(0));
    let mut value = json!({"input_tokens":input,"output_tokens":usage.output});
    if let Some(n) = usage.cached_input {
        value["cache_read_input_tokens"] = json!(n);
    }
    if let Some(n) = usage.cache_write_input {
        value["cache_creation_input_tokens"] = json!(n);
    }
    value
}
