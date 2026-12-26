//! Successful text embedding usage. Never equate mixed media units with text tokens.
use crate::{Error, Result, billing::BillingRecord, json::Ref};

fn member<'a>(value: Ref<'a>, key: &str) -> Result<Option<Ref<'a>>> {
    let mut fields = value
        .as_object()
        .ok_or_else(invalid)?
        .iter()
        .filter(|(k, _)| *k == key);
    let field = fields.next().map(|(_, v)| v);
    if fields.next().is_some() {
        return Err(invalid());
    }
    Ok(field)
}
fn invalid() -> Error {
    Error::Protocol("invalid or ambiguous text embedding usage".into())
}

pub fn observe(protocol: &str, previous: &mut BillingRecord, value: Ref<'_>) -> Result<()> {
    let count = match protocol {
        "openai-embeddings" => {
            let Some(usage) = member(value, "usage")? else {
                return Ok(());
            };
            let input = member(usage, "prompt_tokens")?
                .and_then(Ref::as_u64)
                .ok_or_else(invalid)?;
            if member(usage, "total_tokens")?.is_some_and(|n| n.as_u64() != Some(input)) {
                return Err(invalid());
            }
            input
        }
        "cohere-embeddings" => {
            let Some(meta) = member(value, "meta")? else {
                return Ok(());
            };
            let Some(billed) = member(meta, "billed_units")? else {
                return Ok(());
            };
            if billed
                .as_object()
                .ok_or_else(invalid)?
                .iter()
                .any(|(k, v)| k != "input_tokens" && v.as_u64() != Some(0))
            {
                return Err(invalid());
            }
            let Some(input) = member(billed, "input_tokens")? else {
                return Ok(());
            };
            input.as_u64().ok_or_else(invalid)?
        }
        "dashscope-embeddings" => {
            let Some(usage) = member(value, "usage")? else {
                return Ok(());
            };
            if let Some(output) = member(value, "output")?
                && let Some(vectors) = member(output, "embeddings")?
            {
                for item in vectors.as_array().ok_or_else(invalid)? {
                    if member(item, "type")?.is_some_and(|kind| kind != "text") {
                        return Err(invalid());
                    }
                }
            }
            let mut count = None;
            for key in [
                "input_tokens",
                "prompt_tokens",
                "text_tokens",
                "total_tokens",
            ] {
                if let Some(field) = member(usage, key)? {
                    let n = field.as_u64().ok_or_else(invalid)?;
                    if count.replace(n).is_some_and(|previous| previous != n) {
                        return Err(invalid());
                    }
                }
            }
            let Some(input) = count else { return Ok(()) };
            if let Some(details) = member(usage, "input_tokens_details")? {
                if member(details, "text_tokens")?.is_none_or(|t| t.as_u64() != Some(input))
                    || details
                        .as_object()
                        .ok_or_else(invalid)?
                        .iter()
                        .any(|(k, v)| k != "text_tokens" && v.as_u64() != Some(0))
                {
                    return Err(invalid());
                }
            }
            if usage.as_object().ok_or_else(invalid)?.iter().any(|(k, v)| {
                !matches!(
                    k,
                    "input_tokens"
                        | "prompt_tokens"
                        | "total_tokens"
                        | "text_tokens"
                        | "input_tokens_details"
                ) && v.as_u64() != Some(0)
            }) {
                return Err(invalid());
            }
            input
        }
        _ => return Ok(()),
    };
    previous.merge(BillingRecord {
        input_tokens: Some(count),
        output_tokens: Some(0),
        ..Default::default()
    });
    Ok(())
}

/// A ranker's billed search units never stand in for tokens (or vice versa).
/// Reject mixed units and duplicate keys before reducing the native response.
pub fn rerank(protocol: &str, bytes: &[u8]) -> Result<crate::billing::metering::Measurement> {
    crate::json::with_slice(bytes, |v| {
        let units = match protocol {
            "cohere-rerank" => member(member(v, "meta")?.ok_or_else(invalid)?, "billed_units")?
                .ok_or_else(invalid)?,
            "dashscope-rerank" => member(v, "usage")?.ok_or_else(invalid)?,
            _ => return Err(invalid()),
        };
        let mut fields = units.as_object().ok_or_else(invalid)?.iter();
        let (key, value) = fields.next().ok_or_else(invalid)?;
        if fields.next().is_some() {
            return Err(invalid());
        }
        let (meter, unit) = match (protocol, key) {
            ("cohere-rerank", "search_units") => ("rerank.search_units", "search_unit"),
            ("cohere-rerank", "input_tokens") | ("dashscope-rerank", "total_tokens") => {
                ("usage.input.tokens", "token")
            }
            _ => return Err(invalid()),
        };
        Ok(crate::billing::metering::Measurement {
            meter: meter.into(),
            unit: unit.into(),
            quantity: Some(value.as_u64().ok_or_else(invalid)?.to_string()),
            asset: "request".into(),
            dimensions: Default::default(),
            source: "provider".into(),
            evidence: "provider:rerank-usage".into(),
        })
    })
}
