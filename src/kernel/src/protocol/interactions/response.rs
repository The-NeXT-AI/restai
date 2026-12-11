use super::super::{Completion, Content, StopReason, Usage};
use crate::{Error, Result, billing::BillingRecord, json::Ref};
use serde_json::{Value, json};
pub(super) fn usage(b: &mut BillingRecord, v: Ref<'_>) -> Result<()> {
    let Some(u) = v
        .get("usage")
        .or_else(|| v.get("total_usage"))
        .filter(|u| !u.is_null())
    else {
        return Ok(());
    };
    if !u.is_object() {
        return Err(Error::Protocol("Interactions usage must be object".into()));
    }
    let add = |base, extra| -> Result<Option<u64>> {
        let base = crate::billing::count(u, base)?;
        let extra = crate::billing::count(u, extra)?.unwrap_or(0);
        if extra > 0 && base.is_none() {
            return Err(Error::Protocol("incomplete Interactions usage".into()));
        }
        base.map(|n| {
            n.checked_add(extra)
                .ok_or(Error::Limit("Interactions token overflow"))
        })
        .transpose()
    };
    let input = add("total_input_tokens", "total_tool_use_tokens")?;
    let output = add("total_output_tokens", "total_thought_tokens")?;
    if let (Some(i), Some(o), Some(total)) =
        (input, output, crate::billing::count(u, "total_tokens")?)
        && i.checked_add(o) != Some(total)
    {
        return Err(Error::Protocol("Interactions total usage mismatch".into()));
    }
    let cached = crate::billing::count(u, "total_cached_tokens")?;
    if let (Some(i), Some(c)) = (input, cached)
        && c > i
    {
        return Err(Error::Protocol(
            "Interactions cached tokens exceed input".into(),
        ));
    }
    let mut update = BillingRecord {
        input_tokens: input,
        output_tokens: output,
        cached_input_tokens: cached,
        ..Default::default()
    };
    update
        .metadata
        .insert("interactions_usage".into(), u.to_owned());
    b.merge(update);
    Ok(())
}
pub(super) fn summary_text<'a>(part: Ref<'a>) -> Result<&'a str> {
    super::super::request_support::allowed(part, &["type", "text", "annotations"])?;
    if part.at("type") != "text"
        || part
            .get("annotations")
            .is_some_and(|a| a.as_array().is_none_or(|a| !a.is_empty()))
    {
        return Err(Error::Unsupported(
            "Interactions nontext/annotated thought requires native passthrough".into(),
        ));
    }
    part.at("text")
        .as_str()
        .ok_or_else(|| Error::Protocol("Interactions thought text missing".into()))
}

pub(super) fn thought(step: Ref<'_>) -> Result<Content> {
    super::super::request_support::allowed(step, &["type", "summary", "signature"])?;
    // Provider-bound signatures are not portable between vendors. Never
    // relabel one vendor's signature as another vendor's authentication state.
    if step.get("signature").is_some() {
        return Err(Error::Unsupported(
            "signed Interactions thought requires native passthrough".into(),
        ));
    }
    let mut text = String::new();
    if let Some(summary) = step.get("summary") {
        for part in summary
            .as_array()
            .ok_or_else(|| Error::Protocol("Interactions thought summary must be array".into()))?
        {
            text.push_str(summary_text(part)?);
        }
    }
    Ok(Content::Reasoning {
        text,
        signature: None,
    })
}

pub(super) fn content(steps: Ref<'_>) -> Result<Vec<Content>> {
    let mut out = Vec::new();
    for step in steps
        .as_array()
        .ok_or_else(|| Error::Protocol("Interactions steps must be array".into()))?
    {
        match step.at("type").as_str() {
            Some("thought") => out.push(thought(step)?),
            Some("model_output") => {
                super::super::request_support::allowed(step, &["type", "content"])?;
                for p in step.at("content").as_array().ok_or_else(|| {
                    Error::Protocol("Interactions model content must be array".into())
                })? {
                    super::super::request_support::allowed(p, &["type", "text", "annotations"])?;
                    if p.at("type") != "text"
                        || p.get("annotations")
                            .is_some_and(|a| a.as_array().is_none_or(|a| !a.is_empty()))
                    {
                        return Err(Error::Unsupported(
                            "Interactions nontext/annotated output requires native passthrough"
                                .into(),
                        ));
                    }
                    let t = p
                        .at("text")
                        .as_str()
                        .ok_or_else(|| Error::Protocol("Interactions text missing".into()))?;
                    if let Some(Content::Text(previous)) = out.last_mut() {
                        previous.push_str(t);
                    } else {
                        out.push(Content::Text(t.into()));
                    }
                }
            }
            Some("function_call") => {
                super::super::request_support::allowed(step, &["type", "id", "name", "arguments"])?;
                let id = step
                    .at("id")
                    .as_str()
                    .filter(|s| !s.is_empty() && s.len() <= 512)
                    .ok_or_else(|| Error::Protocol("invalid Interactions call id".into()))?;
                let name = step
                    .at("name")
                    .as_str()
                    .filter(|s| !s.is_empty() && s.len() <= 256)
                    .ok_or_else(|| Error::Protocol("invalid Interactions function name".into()))?;
                if !step.at("arguments").is_object() {
                    return Err(Error::Protocol(
                        "Interactions function arguments must be object".into(),
                    ));
                }
                if out
                    .iter()
                    .any(|c| matches!(c, Content::ToolCall { id: old, .. } if old == id))
                {
                    return Err(Error::Protocol("duplicate Interactions call id".into()));
                }
                out.push(Content::ToolCall {
                    thought_signature: None,
                    id: id.into(),
                    name: name.into(),
                    arguments: step.at("arguments").to_owned(),
                });
            }
            _ => {
                return Err(Error::Unsupported(
                    "Interactions provider step requires native passthrough".into(),
                ));
            }
        }
    }
    Ok(out)
}
pub(super) fn reason(status: &str, tools: bool) -> Result<StopReason> {
    match (status, tools) {
        ("completed", false) => Ok(StopReason::Stop),
        ("requires_action", true) => Ok(StopReason::ToolCalls),
        ("incomplete", _) => Err(Error::Unsupported(
            "Interactions incomplete has no lossless canonical stop reason; use native passthrough"
                .into(),
        )),
        _ => Err(Error::Protocol(
            "Interactions status/content mismatch or nonfinal response".into(),
        )),
    }
}
pub(super) fn decode(v: Ref<'_>) -> Result<Completion> {
    if v.get("agent").is_some() || v.at("errors").as_array().is_some_and(|a| !a.is_empty()) {
        return Err(Error::Unsupported(
            "Interactions agent/errors require native passthrough".into(),
        ));
    }
    let content = content(v.at("steps"))?;
    let tools = content
        .iter()
        .any(|c| matches!(c, Content::ToolCall { .. }));
    let reason = reason(v.at("status").as_str().unwrap_or(""), tools)?;
    let mut b = BillingRecord::default();
    usage(&mut b, v)?;
    Ok(Completion {
        id: v
            .at("id")
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| Error::Protocol("Interactions id missing".into()))?
            .into(),
        model: v.at("model").as_str().unwrap_or_default().into(),
        content,
        reason,
        usage: Usage {
            input: b.input_tokens.unwrap_or(0),
            output: b.output_tokens.unwrap_or(0),
            cached_input: b.cached_input_tokens,
            cache_write_input: b.cache_creation_input_tokens,
            ..Usage::default()
        },
    })
}
pub(super) fn encode(c: &Completion) -> Result<Value> {
    let tools = c
        .content
        .iter()
        .any(|c| matches!(c, Content::ToolCall { .. }));
    let status = match (c.reason, tools) {
        (StopReason::Stop, false) => "completed",
        (StopReason::ToolCalls, true) => "requires_action",
        _ => {
            return Err(Error::Unsupported(
                "stop reason has no exact Interactions mapping".into(),
            ));
        }
    };
    let mut steps = Vec::new();
    for p in &c.content {
        steps.push(match p {
            Content::Annotations(_) => continue,
            Content::Reasoning {
                text,
                signature: None,
            } => {
                json!({"type":"thought","summary":[{"type":"text","text":text}]})
            }
            Content::Text(t) => json!({"type":"model_output","content":[{"type":"text","text":t}]}),
            Content::ToolCall {
                id,
                name,
                arguments,
                ..
            } if arguments.is_object() => {
                json!({"type":"function_call","id":id,"name":name,"arguments":arguments})
            }
            _ => {
                return Err(Error::Unsupported(
                    "content has no Interactions output mapping".into(),
                ));
            }
        });
    }
    let total = c
        .usage
        .input
        .checked_add(c.usage.output)
        .ok_or(Error::Limit("Interactions usage overflow"))?;
    // Timestamps are optional on the wire; do not fabricate ISO dates from a local clock.
    Ok(
        json!({"id":c.id,"object":"interaction","model":c.model,"status":status,"steps":steps,
        "usage":{"total_input_tokens":c.usage.input,"total_output_tokens":c.usage.output,"total_tokens":total}}),
    )
}
