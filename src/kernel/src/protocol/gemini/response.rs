use super::super::{Completion, Content, StopReason, Usage};
use crate::json::Array;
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
    c.id = v.at("responseId").as_str().unwrap_or("restai").into();
    c.model = v.at("modelVersion").as_str().unwrap_or_default().into();
    if prompt_blocked(v) {
        c.reason = StopReason::ContentFilter;
        c.usage = usage(v.at("usageMetadata"))?;
        return Ok(c);
    }
    let choices = array(v, "candidates")?;
    if choices.len() != 1 {
        return Err(Error::Unsupported(
            "multiple/empty Gemini candidates".into(),
        ));
    }
    let choice = choices.get(0).expect("one choice");
    c.reason = parse_reason(&string(choice, "finishReason")?)?;
    if c.reason != StopReason::ContentFilter || choice.get("content").is_some() {
        c.content = super::request::gemini_parts(array(choice.at("content"), "parts")?)?;
    }
    if c.reason == StopReason::Stop
        && c.content
            .iter()
            .any(|x| matches!(x, Content::ToolCall { .. }))
    {
        c.reason = StopReason::ToolCalls;
    }
    c.usage = usage(v.at("usageMetadata"))?;
    super::super::response_support::validate(c)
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
    let reason = wire_reason(c.reason)?;
    Ok({
        let parts: Vec<Value> = c
            .content
            .iter()
            .filter(|p| !matches!(p, Content::Annotations(_)))
            .map(|p| {
                Ok(match p {
                    Content::Reasoning {
                        text,
                        signature: None,
                    } => json!({"text":text,"thought":true}),
                    Content::Text(t) => json!({"text":t}),
                    Content::ToolCall {
                        id,
                        name,
                        arguments,
                        thought_signature,
                    } => super::request::function_call(
                        id,
                        name,
                        arguments,
                        thought_signature.as_deref(),
                    ),
                    Content::Media(m) => super::super::media::encode_gemini(m)?,
                    _ => return Err(Error::Unsupported("Gemini completion content".into())),
                })
            })
            .collect::<Result<_>>()?;
        json!({"responseId":c.id,"modelVersion":c.model,"candidates":[{"index":0,"content":{"role":"model","parts":parts},"finishReason":reason}],"usageMetadata":wire_usage(c.usage)})
    })
}

pub(crate) fn parse_reason(s: &str) -> Result<StopReason> {
    match s {
        "STOP" => Ok(StopReason::Stop),
        "MAX_TOKENS" => Ok(StopReason::Length),
        "SAFETY" => Ok(StopReason::ContentFilter),
        "RECITATION" => Ok(StopReason::ContentFilter),
        "BLOCKLIST" => Ok(StopReason::ContentFilter),
        "PROHIBITED_CONTENT" => Ok(StopReason::ContentFilter),
        "SPII" | "IMAGE_SAFETY" | "IMAGE_PROHIBITED_CONTENT" | "IMAGE_RECITATION" => {
            Ok(StopReason::ContentFilter)
        }
        "MALFORMED_FUNCTION_CALL" | "UNEXPECTED_TOOL_CALL" | "TOO_MANY_TOOL_CALLS" => Err(
            Error::Protocol(format!("Gemini tool generation failed: {s}")),
        ),
        _ => Err(Error::Unsupported(format!("finish reason {s}"))),
    }
}
pub(crate) fn wire_reason(reason: StopReason) -> Result<&'static str> {
    match reason {
        StopReason::Stop => Ok("STOP"),
        StopReason::Length => Ok("MAX_TOKENS"),
        StopReason::PauseTurn => Err(Error::Unsupported(
            "pause_turn requires a resumable Messages client".into(),
        )),
        StopReason::MaxMessages | StopReason::Steered | StopReason::ReasoningDeadlineExceeded => {
            Err(Error::Unsupported(
                "incomplete reason requires a Responses client".into(),
            ))
        }
        StopReason::ToolCalls => Ok("STOP"),
        StopReason::ContentFilter => Ok("SAFETY"),
    }
}

pub(super) fn usage(v: Ref<'_>) -> Result<Usage> {
    let (input, output) = super::billing::token_counts(v)?;
    Ok(Usage {
        input: input.unwrap_or(0),
        output: output.unwrap_or(0),
        cached_input: v.at("cachedContentTokenCount").as_u64(),
        reasoning_output: v.at("thoughtsTokenCount").as_u64(),
        cache_write_input: None,
    })
}
pub(super) fn wire_usage(usage: Usage) -> Value {
    let candidates = usage
        .output
        .saturating_sub(usage.reasoning_output.unwrap_or(0));
    let mut value = json!({"promptTokenCount":usage.input,"candidatesTokenCount":candidates,"totalTokenCount":usage.total()});
    if let Some(n) = usage.cached_input {
        value["cachedContentTokenCount"] = json!(n);
    }
    if let Some(n) = usage.reasoning_output {
        value["thoughtsTokenCount"] = json!(n);
    }
    value
}

pub(super) fn prompt_blocked(v: Ref<'_>) -> bool {
    v.get("candidates")
        .is_none_or(|a| a.as_array().is_some_and(|c| c.is_empty()))
        && v.at("promptFeedback")
            .at("blockReason")
            .as_str()
            .is_some_and(|s| !s.is_empty() && s != "BLOCK_REASON_UNSPECIFIED")
}
