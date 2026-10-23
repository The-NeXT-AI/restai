//! Parse authoritative usage, never infer audio tokens from base64 size/duration.
use crate::{
    Error, Result,
    billing::realtime::{Tokens, Usage},
};
use serde_json::Value;

fn invalid() -> Error {
    Error::Protocol("invalid or incomplete realtime usage".into())
}
fn required(v: &Value, key: &str) -> Result<u64> {
    v.get(key).and_then(Value::as_u64).ok_or_else(invalid)
}
fn optional(v: &Value, key: &str) -> Result<u64> {
    match v.get(key) {
        None => Ok(0),
        Some(n) => n.as_u64().ok_or_else(invalid),
    }
}
fn openai_details(v: &Value) -> Result<Tokens> {
    if !v.is_object() {
        return Err(invalid());
    }
    for (key, value) in v.as_object().expect("object") {
        if key.ends_with("_tokens")
            && ![
                "text_tokens",
                "audio_tokens",
                "image_tokens",
                "cached_tokens",
            ]
            .contains(&key.as_str())
            && value.as_u64() != Some(0)
        {
            return Err(invalid());
        }
    }
    Ok(Tokens {
        text: optional(v, "text_tokens")?,
        audio: optional(v, "audio_tokens")?,
        image: optional(v, "image_tokens")?,
        video: 0,
    })
}
pub fn openai_realtime_usage(v: &Value) -> Result<Usage> {
    let input = required(v, "input_tokens")?;
    let output = required(v, "output_tokens")?;
    let i = &v["input_token_details"];
    let cached = optional(i, "cached_tokens")?;
    let usage = Usage {
        input: openai_details(i)?,
        output: openai_details(&v["output_token_details"])?,
        cached: if cached == 0 && i.get("cached_tokens_details").is_none() {
            Tokens::default()
        } else {
            openai_details(&i["cached_tokens_details"])?
        },
    };
    if usage.input.total()? != input
        || usage.output.total()? != output
        || usage.cached.total()? != cached
        || required(v, "total_tokens")? != input.checked_add(output).ok_or_else(invalid)?
    {
        return Err(invalid());
    }
    usage.validate()?;
    Ok(usage)
}
/// Only valid for text/function-only Responses requests; the host enforces that scope.
pub fn responses_usage(v: &Value) -> Result<Usage> {
    for (key, value) in v.as_object().ok_or_else(invalid)? {
        if ![
            "input_tokens",
            "output_tokens",
            "total_tokens",
            "input_tokens_details",
            "output_tokens_details",
        ]
        .contains(&key.as_str())
            && !value.is_null()
            && value.as_u64() != Some(0)
        {
            return Err(invalid());
        }
    }
    for (key, allowed) in [
        ("input_tokens_details", "cached_tokens"),
        ("output_tokens_details", "reasoning_tokens"),
    ] {
        if let Some(details) = v.get(key) {
            for (name, count) in details.as_object().ok_or_else(invalid)? {
                if name != allowed && !count.is_null() && count.as_u64() != Some(0) {
                    return Err(invalid());
                }
            }
        }
    }
    let input = required(v, "input_tokens")?;
    let output = required(v, "output_tokens")?;
    if optional(&v["output_tokens_details"], "reasoning_tokens")? > output {
        return Err(invalid());
    }
    if required(v, "total_tokens")? != input.checked_add(output).ok_or_else(invalid)? {
        return Err(invalid());
    }
    let usage = Usage {
        input: Tokens {
            text: input,
            ..Tokens::default()
        },
        cached: Tokens {
            text: optional(&v["input_tokens_details"], "cached_tokens")?,
            ..Tokens::default()
        },
        output: Tokens {
            text: output,
            ..Tokens::default()
        },
    };
    // output_tokens already includes reasoning_tokens. Never add them again.
    usage.validate()?;
    Ok(usage)
}
fn google_details(v: &Value, total: u64) -> Result<Tokens> {
    if total == 0 && v.is_null() {
        return Ok(Tokens::default());
    }
    let mut out = Tokens::default();
    let mut seen = std::collections::HashSet::new();
    for item in v.as_array().ok_or_else(invalid)? {
        let modality = item["modality"].as_str().ok_or_else(invalid)?;
        if !seen.insert(modality) {
            return Err(invalid());
        }
        let count = required(item, "tokenCount")?;
        match modality {
            "TEXT" => out.text = count,
            "AUDIO" => out.audio = count,
            "IMAGE" => out.image = count,
            "VIDEO" => out.video = count,
            _ => return Err(invalid()),
        }
    }
    if out.total()? != total {
        return Err(invalid());
    }
    Ok(out)
}
/// A generation's latest snapshot. The session host commits once at turnComplete.
pub fn gemini_usage(v: &Value) -> Result<Usage> {
    if v.get("serviceTier").is_some() {
        return Err(invalid());
    }
    let input = required(v, "promptTokenCount")?;
    let output = required(v, "responseTokenCount")?;
    let cached = optional(v, "cachedContentTokenCount")?;
    let thoughts = optional(v, "thoughtsTokenCount")?;
    // Extra server/tool billing is intentionally not silently mapped to model tokens.
    if optional(v, "toolUsePromptTokenCount")? != 0 {
        return Err(invalid());
    }
    let mut usage = Usage {
        input: google_details(&v["promptTokensDetails"], input)?,
        output: google_details(&v["responseTokensDetails"], output)?,
        cached: google_details(&v["cacheTokensDetails"], cached)?,
    };
    usage.output.text = usage
        .output
        .text
        .checked_add(thoughts)
        .ok_or_else(invalid)?;
    if required(v, "totalTokenCount")?
        != input
            .checked_add(usage.output.total()?)
            .ok_or_else(invalid)?
    {
        return Err(invalid());
    }
    usage.validate()?;
    Ok(usage)
}
