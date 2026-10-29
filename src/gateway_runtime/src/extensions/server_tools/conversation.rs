//! Keep the original upstream turn for continuation; only project the final client-visible view.
use crate::{
    Error, Result,
    protocol::{Completion, Content, ProtocolAdapter},
};
use serde_json::{Value, json};
pub(crate) fn set_limit(wire: &mut Value, protocol: &str, n: u64) {
    match protocol {
        "gemini" => wire["generationConfig"]["maxOutputTokens"] = json!(n),
        "openai-responses" => wire["max_output_tokens"] = json!(n),
        _ => wire["max_tokens"] = json!(n),
    }
}
pub(crate) fn project(
    adapter: &dyn ProtocolAdapter,
    raw: &Value,
    strict: bool,
    round: usize,
) -> Result<Completion> {
    let mut view = raw.clone();
    match adapter.name() {
        "gemini" => {
            if let Some(parts) = view
                .pointer_mut("/candidates/0/content/parts")
                .and_then(Value::as_array_mut)
            {
                if strict
                    && parts.iter().any(|p| {
                        p.get("thoughtSignature").is_some()
                            || p.get("thought") == Some(&Value::Bool(true))
                    })
                {
                    return Err(Error::Protocol(
                        "funded MCP continuation does not support thought signatures".into(),
                    ));
                }
                parts.retain(|p| p.get("thought") != Some(&Value::Bool(true)));
                for part in parts {
                    if let Some(o) = part.as_object_mut() {
                        o.remove("thoughtSignature");
                        o.remove("thought");
                    }
                }
            }
        }
        "openai-responses" => {
            if let Some(output) = view.get_mut("output").and_then(Value::as_array_mut) {
                if strict
                    && output
                        .iter()
                        .any(|p| p.get("type").and_then(Value::as_str) == Some("reasoning"))
                {
                    return Err(Error::Protocol(
                        "funded MCP continuation does not support reasoning items".into(),
                    ));
                }
                output.retain(|p| p.get("type").and_then(Value::as_str) != Some("reasoning"));
            }
        }
        _ => {}
    }
    let mut c = adapter
        .decode_response(view)
        .map_err(|_| Error::Protocol("unsupported model tool turn".into()))?;
    if adapter.name() == "gemini" {
        let raw_calls: Vec<_> = raw
            .pointer("/candidates/0/content/parts")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|p| p.get("functionCall"))
            .collect();
        for (i, call) in c
            .content
            .iter_mut()
            .filter(|p| matches!(p, Content::ToolCall { .. }))
            .enumerate()
        {
            if raw_calls.get(i).is_some_and(|c| c.get("id").is_none())
                && let Content::ToolCall { id, .. } = call
            {
                *id = format!("restai_gemini_{round}_{i}");
            }
        }
    }
    Ok(c)
}
fn array<'a>(wire: &'a mut Value, key: &str) -> Result<&'a mut Vec<Value>> {
    wire.get_mut(key)
        .and_then(Value::as_array_mut)
        .ok_or_else(|| Error::Protocol("invalid upstream conversation".into()))
}
pub(crate) fn append(
    wire: &mut Value,
    protocol: &str,
    raw: &Value,
    results: &[(String, String, Value)],
) -> Result<()> {
    match protocol {
        "openai" => {
            let messages = array(wire, "messages")?;
            messages.push(
                raw.pointer("/choices/0/message")
                    .cloned()
                    .ok_or_else(|| Error::Protocol("missing assistant message".into()))?,
            );
            for (id, _, result) in results {
                messages.push(json!({"role":"tool","tool_call_id":id,"content":crate::json::to_string(result)?}));
            }
        }
        "anthropic" => {
            let messages = array(wire, "messages")?;
            messages.push(json!({"role":"assistant","content":raw["content"]}));
            let content=results.iter().map(|(id,_,result)|Ok(json!({"type":"tool_result","tool_use_id":id,"content":crate::json::to_string(result)?,"is_error":result.get("isError").and_then(Value::as_bool).unwrap_or(false)}))).collect::<Result<Vec<_>>>()?;
            messages.push(json!({"role":"user","content":content}));
        }
        "gemini" => {
            let content = raw
                .pointer("/candidates/0/content")
                .cloned()
                .ok_or_else(|| Error::Protocol("missing model content".into()))?;
            let call_ids: std::collections::HashSet<_> = content
                .get("parts")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|p| p.pointer("/functionCall/id").and_then(Value::as_str))
                .collect();
            let mut parts = Vec::new();
            for (id, name, result) in results {
                let mut r = json!({"name":name,"response":result});
                if call_ids.contains(id.as_str()) {
                    r["id"] = json!(id);
                }
                parts.push(json!({"functionResponse":r}));
            }
            let contents = array(wire, "contents")?;
            contents.push(content);
            contents.push(json!({"role":"user","parts":parts}));
        }
        "openai-responses" => {
            let input = array(wire, "input")?;
            input.extend(
                raw.get("output")
                    .and_then(Value::as_array)
                    .ok_or_else(|| Error::Protocol("missing Responses output".into()))?
                    .iter()
                    .cloned(),
            );
            for (id, _, result) in results {
                input.push(json!({"type":"function_call_output","call_id":id,"output":crate::json::to_string(result)?}));
            }
        }
        _ => return Err(Error::Unsupported("MCP conversation protocol".into())),
    }
    Ok(())
}

#[cfg(all(test, feature = "protocol-openai", feature = "protocol-anthropic"))]
mod reasoning_tests {
    use super::*;
    #[test]
    fn funded_chat_turn_keeps_reasoning_in_projection_and_continuation() {
        let adapter = crate::protocol::builtin_adapter("openai").unwrap();
        let raw = json!({"id":"c","model":"m","choices":[{"message":{"role":"assistant","content":null,"reasoning_content":"preserve exactly","tool_calls":[{"id":"c1","type":"function","function":{"name":"f","arguments":"{}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":3,"completion_tokens":5}});
        let c = project(adapter.as_ref(), &raw, true, 0).unwrap();
        assert!(
            c.content
                .iter()
                .any(|p| matches!(p,Content::Reasoning{text,..} if text=="preserve exactly"))
        );
        let mut wire = json!({"messages":[{"role":"user","content":"hi"}],"thinking":{"type":"enabled","clear_thinking":false}});
        append(
            &mut wire,
            "openai",
            &raw,
            &[("c1".into(), "f".into(), json!({"ok":true}))],
        )
        .unwrap();
        assert_eq!(wire["messages"][1], raw["choices"][0]["message"]);
        assert_eq!(wire["messages"][2]["tool_call_id"], "c1");
        assert_eq!(wire["thinking"]["clear_thinking"], false);
    }
    #[test]
    fn funded_messages_turn_keeps_omitted_signature_and_redacted_state() {
        let adapter = crate::protocol::builtin_adapter("anthropic").unwrap();
        let raw = json!({"id":"c","model":"m","content":[{"type":"thinking","thinking":"","signature":"opaque"},{"type":"redacted_thinking","data":"ciphertext"},{"type":"tool_use","id":"c1","name":"f","input":{}}],"stop_reason":"tool_use","usage":{"input_tokens":3,"output_tokens":5}});
        let c = project(adapter.as_ref(), &raw, true, 0).unwrap();
        assert_eq!(c.content.len(), 3);
        let mut wire = json!({"messages":[]});
        append(
            &mut wire,
            "anthropic",
            &raw,
            &[("c1".into(), "f".into(), json!({"ok":true}))],
        )
        .unwrap();
        assert_eq!(wire["messages"][0]["content"], raw["content"]);
        assert_eq!(
            adapter.encode_response(&c).unwrap()["content"],
            raw["content"]
        );
    }
}
