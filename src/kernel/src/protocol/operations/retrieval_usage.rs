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
            let Some(input) = member(usage, "input_tokens")? else {
                return Ok(());
            };
            // Do not produce a complete text price when separate media units are present.
            if usage.as_object().ok_or_else(invalid)?.iter().any(|(k, v)| {
                !matches!(k, "input_tokens" | "total_tokens" | "text_tokens")
                    && v.as_u64() != Some(0)
            }) {
                return Err(invalid());
            }
            let input = input.as_u64().ok_or_else(invalid)?;
            if member(usage, "total_tokens")?.is_some_and(|n| n.as_u64() != Some(input)) {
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
