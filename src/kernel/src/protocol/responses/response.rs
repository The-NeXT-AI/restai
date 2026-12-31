use super::super::{Completion, Content, StopReason, Usage, media};
use crate::{Error, Result, billing::BillingRecord, json::Ref};
use serde_json::{Value, json};
pub(super) fn usage(b: &mut BillingRecord, v: Ref<'_>) -> Result<()> {
    if let Some(u) = v.get("usage").filter(|u| !u.is_null()) {
        let input = crate::billing::count(u, "input_tokens")?;
        let output = crate::billing::count(u, "output_tokens")?;
        if let (Some(i), Some(o), Some(total)) =
            (input, output, crate::billing::count(u, "total_tokens")?)
            && i.checked_add(o) != Some(total)
        {
            return Err(Error::Protocol("Responses total usage mismatch".into()));
        }
        let cached = crate::billing::count(u.at("input_tokens_details"), "cached_tokens")?;
        let created = crate::billing::count(u.at("input_tokens_details"), "cache_write_tokens")?;
        b.check_keys(v, &["usage"]);
        if let Some(n) = u
            .at("output_tokens_details")
            .at("reasoning_tokens")
            .as_u64()
        {
            b.details().reasoning_tokens = Some(n);
        }
        b.check_keys(
            u,
            &[
                "input_tokens",
                "output_tokens",
                "total_tokens",
                "input_tokens_details",
            ],
        );
        b.check_keys(
            u.at("input_tokens_details"),
            &[
                "cached_tokens",
                "cache_write_tokens",
                "cache_write_tokens_details",
            ],
        );
        if let Some(writes) = u
            .at("input_tokens_details")
            .get("cache_write_tokens_details")
        {
            b.observe_write_details(
                writes,
                [("ttl_30m_tokens", 1800), ("ttl_12h_tokens", 43200)],
            );
        }
        if matches!((input, cached), (Some(i), Some(c)) if c > i) {
            b.details().invalid = true;
        }
        // input_tokens should include cached tokens, but some upstreams report only the uncached
        // part, so a repeated long prompt arrives with cached > input. Count both instead of
        // failing a finished reply over accounting.
        let input = match (input, cached) {
            (Some(i), Some(c)) if c > i => Some(
                i.checked_add(c)
                    .ok_or_else(|| Error::Protocol("Responses usage overflow".into()))?,
            ),
            _ => input,
        };
        b.merge(BillingRecord {
            input_tokens: input,
            output_tokens: output,
            cached_input_tokens: cached,
            cache_creation_input_tokens: created,
            ..Default::default()
        });
    }
    Ok(())
}
pub(super) fn decode(v: Ref<'_>) -> Result<Completion> {
    if v.at("object") != "response" {
        return Err(Error::Protocol("expected Responses object".into()));
    }
    let reason = match v.at("status").as_str() {
        Some("completed") => StopReason::Stop,
        Some("incomplete") => match v.at("incomplete_details").at("reason").as_str() {
            Some("max_output_tokens") => StopReason::Length,
            Some("content_filter") => StopReason::ContentFilter,
            Some("max_messages") => StopReason::MaxMessages,
            Some("steered") => StopReason::Steered,
            Some("reasoning_deadline_exceeded") => StopReason::ReasoningDeadlineExceeded,
            _ => return Err(Error::Unsupported("Responses incomplete reason".into())),
        },
        _ => return Err(Error::Protocol("Responses object is not final".into())),
    };
    let mut c = Completion {
        openai_metadata: super::super::serving::read(v, false)?,
        id: v.at("id").as_str().unwrap_or("restai").into(),
        model: v.at("model").as_str().unwrap_or_default().into(),
        content: Vec::new(),
        reason,
        usage: Usage::default(),
    };
    for item in v
        .at("output")
        .as_array()
        .ok_or_else(|| Error::Protocol("Responses output must be array".into()))?
    {
        match item.at("type").as_str() {
            Some("message") => {
                for p in item
                    .at("content")
                    .as_array()
                    .ok_or_else(|| Error::Protocol("message content must be array".into()))?
                {
                    c.content.push(super::super::response_support::with_probs(
                        media::decode_output_part(p)?,
                        super::super::response_support::token_probs(p.at("logprobs"))?,
                    )?);
                    media::push_annotations(&mut c.content, p.at("annotations"))?;
                }
            }
            Some("reasoning") => {
                // Visible reasoning summaries are plain text one part at a
                // time; encrypted provider state stays native-only.
                for key in item
                    .as_object()
                    .ok_or_else(|| Error::Protocol("reasoning item must be object".into()))?
                    .keys()
                {
                    if !matches!(key, "type" | "id" | "summary" | "status") {
                        return Err(Error::Unsupported(
                            "Responses reasoning item requires native passthrough".into(),
                        ));
                    }
                }
                for p in item
                    .at("summary")
                    .as_array()
                    .ok_or_else(|| Error::Protocol("reasoning summary must be array".into()))?
                {
                    if p.at("type") != "summary_text" || !p.at("text").is_string() {
                        return Err(Error::Unsupported(
                            "Responses reasoning summary part requires native passthrough".into(),
                        ));
                    }
                    c.content.push(Content::Reasoning {
                        text: p.at("text").as_str().unwrap_or_default().into(),
                        signature: None,
                    });
                }
            }
            Some("function_call") => {
                c.content.push(Content::ToolCall {
                    thought_signature: None,
                    id: item
                        .at("call_id")
                        .as_str()
                        .ok_or_else(|| Error::Protocol("missing call_id".into()))?
                        .into(),
                    name: item
                        .at("name")
                        .as_str()
                        .ok_or_else(|| Error::Protocol("missing function name".into()))?
                        .into(),
                    arguments: crate::json::from_str(
                        item.at("arguments")
                            .as_str()
                            .ok_or_else(|| Error::Protocol("missing arguments".into()))?,
                    )?,
                });
                if c.reason == StopReason::Stop {
                    c.reason = StopReason::ToolCalls;
                }
            }
            _ => {
                return Err(Error::Unsupported(
                    "Responses reasoning/provider-tool output requires native Responses endpoint"
                        .into(),
                ));
            }
        }
    }
    let mut b = BillingRecord::default();
    usage(&mut b, v)?;
    c.usage = Usage {
        input: b.input_tokens.unwrap_or(0),
        output: b.output_tokens.unwrap_or(0),
        cached_input: b.cached_input_tokens,
        cache_write_input: b.cache_creation_input_tokens,
        reasoning_output: v
            .at("usage")
            .at("output_tokens_details")
            .at("reasoning_tokens")
            .as_u64(),
    };
    super::super::response_support::validate(c)
}
pub(super) fn encode(c: &Completion) -> Result<Value> {
    let mut output = Vec::new();
    let mut parts = Vec::new();
    let flush = |output: &mut Vec<Value>, parts: &mut Vec<Value>| {
        if !parts.is_empty() {
            let index = output.len();
            output.push(json!({"id":format!("msg_{}_{index}",c.id),"type":"message","status":"completed","role":"assistant","content":std::mem::take(parts)}));
        }
    };
    for p in &c.content {
        match p {
            Content::Text(t) => parts.push(json!({"type":"output_text","text":t,"annotations":[]})),
            Content::TextWithLogprobs { text, logprobs } => parts.push(
                json!({"type":"output_text","text":text,"annotations":[],"logprobs":logprobs}),
            ),
            Content::Annotations(annotations) => {
                if annotations
                    .iter()
                    .any(|a| a["type"].as_str().is_some_and(|s| s.ends_with("_location")))
                {
                    return Err(Error::Unsupported(
                        "document citation requires native Messages offsets".into(),
                    ));
                }
                if let Some(last) = parts
                    .last_mut()
                    .filter(|part| part["type"] == "output_text")
                {
                    last["annotations"] = json!(annotations);
                }
            }
            Content::Refusal(t) => parts.push(json!({"type":"refusal","refusal":t})),
            Content::ToolCall {
                id,
                name,
                arguments,
                ..
            } => {
                flush(&mut output, &mut parts);
                output.push(json!({"id":format!("fc_{id}"),"type":"function_call","status":"completed","call_id":id,"name":name,"arguments":crate::json::to_string(arguments)?}));
            }
            // Unsigned visible reasoning (chat-upstream reasoning_content)
            // surfaces as a native reasoning item with one summary_text part;
            // usage keeps billing the reasoning tokens. Signed/redacted/
            // structured reasoning holds opaque provider state and stays
            // native-only.
            Content::Reasoning {
                text,
                signature: None,
            } => {
                flush(&mut output, &mut parts);
                let index = output.len();
                output.push(
                    json!({"id":format!("rs_{}_{index}",c.id),"type":"reasoning","summary":[{"type":"summary_text","text":text}]}),
                );
            }
            _ => {
                return Err(Error::Unsupported(
                    "content has no Responses output mapping".into(),
                ));
            }
        }
    }
    flush(&mut output, &mut parts);
    let incomplete = match c.reason {
        StopReason::Length => Some("max_output_tokens"),
        StopReason::ContentFilter => Some("content_filter"),
        StopReason::MaxMessages => Some("max_messages"),
        StopReason::Steered => Some("steered"),
        StopReason::ReasoningDeadlineExceeded => Some("reasoning_deadline_exceeded"),
        StopReason::PauseTurn => {
            return Err(Error::Unsupported(
                "pause_turn requires a resumable Messages client".into(),
            ));
        }
        _ => None,
    };
    let mut output = json!({"id":c.id,"object":"response","created_at":crate::clock::now(),"model":c.model,"status":if incomplete.is_some(){"incomplete"}else{"completed"},"error":null,"incomplete_details":incomplete.map(|reason|json!({"reason":reason})),"output":output,"parallel_tool_calls":true,"tool_choice":"auto","tools":[],"usage":wire_usage(c.usage)});
    super::super::serving::write(c.openai_metadata.as_deref(), false, &mut output)?;
    Ok(output)
}

fn wire_usage(usage: Usage) -> Value {
    // Only the downstream SDK projection defaults unclassified subtotals.
    // Metering always uses the original optional counters.
    let mut value = json!({"input_tokens":usage.input,"output_tokens":usage.output,"total_tokens":usage.total(),
        "input_tokens_details":{"cached_tokens":usage.cached_input.unwrap_or_default()},
        "output_tokens_details":{"reasoning_tokens":usage.reasoning_output.unwrap_or_default()} });
    if let Some(n) = usage.cache_write_input {
        value["input_tokens_details"]["cache_write_tokens"] = json!(n);
    }
    value
}
