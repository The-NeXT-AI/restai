use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use bytes::Bytes;
use ring::digest::{Context, SHA256};
use serde_json::Value;

use crate::{Result, buffer::BufferChain};

const MAX_ID_CHARS: usize = 64;

pub(super) fn is_gpt(model: &str) -> bool {
    let name = model.rsplit('/').next().unwrap_or(model);
    name.starts_with("gpt-") && !name.starts_with("gpt-oss")
}

// Only the outgoing Chat Completions payload is changed. IDs in responses and
// in the caller's saved history must remain opaque and untouched.
pub(super) fn fit_tool_call_ids(chain: BufferChain) -> Result<BufferChain> {
    let contains_tool_history = chain.segments().any(|part| {
        memchr::memmem::find(part, b"\"tool_calls\"").is_some()
            || memchr::memmem::find(part, b"\"tool_call_id\"").is_some()
            // Accept escaped JSON keys as well as the normal literal spelling.
            || memchr::memmem::find(part, b"\\u").is_some()
    });
    if !contains_tool_history {
        return Ok(chain);
    }
    // Native model/stream rewriting splits only at top-level fields. Use the
    // original buffer without copying when the outgoing body has one segment.
    let mut assembled = Vec::new();
    let raw = if chain.len() == 1 {
        chain.segments().next().expect("one segment")
    } else {
        assembled.reserve(chain.byte_len());
        for part in chain.segments() {
            assembled.extend_from_slice(part);
        }
        &assembled
    };
    let mut body: Value = crate::json::from_slice(raw)?;
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return Ok(chain);
    };

    let mut reserved = HashSet::new();
    let mut rewrites = HashMap::new();
    for id in messages
        .iter_mut()
        .flat_map(tool_id_fields)
        .filter_map(|v| v.as_str().map(str::to_owned))
    {
        if id.len() > MAX_ID_CHARS && id.chars().count() > MAX_ID_CHARS {
            rewrites.entry(id).or_insert_with(String::new);
        } else {
            reserved.insert(id);
        }
    }
    if rewrites.is_empty() {
        return Ok(chain);
    }

    // Assign in transcript order so retries and longer replays retain the same
    // aliases. A hash distinguishes IDs that share their first 64 characters.
    for field in messages.iter_mut().flat_map(tool_id_fields) {
        let Some(id) = field.as_str() else { continue };
        let Some(alias) = rewrites.get_mut(id) else {
            continue;
        };
        if alias.is_empty() {
            for attempt in 0u64.. {
                let candidate = short_id(id, attempt);
                if reserved.insert(candidate.clone()) {
                    *alias = candidate;
                    break;
                }
            }
        }
        *field = Value::String(alias.clone());
    }
    Ok(Bytes::from(crate::json::to_vec(&body)?).into())
}

fn tool_id_fields(message: &mut Value) -> impl Iterator<Item = &mut Value> {
    let (calls, result) = match message.get("role").and_then(Value::as_str) {
        Some("assistant") => (
            message.get_mut("tool_calls").and_then(Value::as_array_mut),
            None,
        ),
        Some("tool") => (None, message.get_mut("tool_call_id")),
        _ => (None, None),
    };
    calls
        .into_iter()
        .flatten()
        .filter_map(|call| call.get_mut("id"))
        .chain(result)
}

fn short_id(id: &str, attempt: u64) -> String {
    let mut digest = Context::new(&SHA256);
    digest.update(&attempt.to_be_bytes());
    digest.update(id.as_bytes());
    let digest = digest.finish();
    let mut short = String::from("call_");
    for byte in &digest.as_ref()[..29] {
        write!(short, "{byte:02x}").expect("write to String");
    }
    short
}
