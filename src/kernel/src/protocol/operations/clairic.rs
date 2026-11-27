//! Native Clairic JSON; only the fixed model selector is rewritten.
use crate::{Error, Result, billing::BillingRecord, buffer::BufferChain, json};
use bytes::Bytes;

fn unique_member<'a>(
    value: json::Ref<'a>,
    key: &str,
    invalid: impl Fn() -> Error,
) -> Result<Option<json::Ref<'a>>> {
    let object = value.as_object().ok_or_else(&invalid)?;
    let mut matches = object.iter().filter(|(name, _)| *name == key);
    let member = matches.next().map(|(_, value)| value);
    if matches.next().is_some() {
        return Err(invalid());
    }
    Ok(member)
}

fn embedded_media(input: json::Ref<'_>, key: &str) -> Result<bool> {
    let invalid = || {
        Error::Invalid(format!(
            "Clairic {key} must contain at most four embedded items"
        ))
    };
    let Some(media) = unique_member(input, key, invalid)? else {
        return Ok(false);
    };
    let items = media
        .as_array()
        .filter(|v| v.len() <= 4)
        .ok_or_else(invalid)?;
    for item in items {
        if item.as_str().is_some_and(|v| {
            v.get(..5)
                .is_some_and(|scheme| scheme.eq_ignore_ascii_case("data:"))
        }) {
            continue;
        }
        let content_type = unique_member(item, "content_type", invalid)?;
        let base64 = unique_member(item, "base64", invalid)?;
        if content_type
            .and_then(json::Ref::as_str)
            .is_none_or(str::is_empty)
            || base64.and_then(json::Ref::as_str).is_none_or(str::is_empty)
        {
            return Err(invalid());
        }
    }
    Ok(!items.is_empty())
}

fn validate(input: json::Ref<'_>) -> Result<()> {
    if !input.is_object() {
        return Err(Error::Invalid("Clairic request must be an object".into()));
    }
    let stream_error = || Error::Invalid("Clairic does not support streaming".into());
    if unique_member(input, "stream", stream_error)?.is_some_and(|v| v.as_bool() != Some(false)) {
        return Err(stream_error());
    }
    let fields_error = || Error::Invalid("Clairic requires a non-empty fields object".into());
    if unique_member(input, "fields", fields_error)?
        .and_then(json::Ref::as_object)
        .is_none_or(|v| v.is_empty())
    {
        return Err(fields_error());
    }
    let state_error = || Error::Invalid("Clairic state must be a string".into());
    let state = unique_member(input, "state", state_error)?
        .map(|v| v.as_str().ok_or_else(state_error))
        .transpose()?
        .unwrap_or_default();
    let images = embedded_media(input, "images")?;
    let documents = embedded_media(input, "documents")?;
    if state.is_empty() && !images && !documents {
        return Err(Error::Invalid(
            "Clairic requires state, images or documents".into(),
        ));
    }
    // Field semantics, media formats and decoded-size limits are checked upstream.
    Ok(())
}

pub fn rewrite_json(
    body: Bytes,
    model: &str,
    model_json: &Bytes,
    max: usize,
) -> Result<BufferChain> {
    json::with_slice(&body, validate)?;
    json::raw::rewrite_optional_model(body, model, model_json, max)
}

pub(crate) fn observe_billing_ref(
    previous: &mut BillingRecord,
    input: json::Ref<'_>,
) -> Result<()> {
    let invalid = || Error::Protocol("invalid or ambiguous Clairic token usage".into());
    // The model JSON may be direct (e.g. a Worker) or under the Workers AI REST result envelope.
    if unique_member(input, "success", invalid)?.is_some_and(|v| v.as_bool() != Some(true)) {
        return Err(invalid());
    }
    let result = unique_member(input, "result", invalid)?;
    let usage = unique_member(input, "usage", invalid)?;
    let usage = match (result, usage) {
        (Some(_), Some(_)) => return Err(invalid()),
        (Some(result), None) => unique_member(result, "usage", invalid)?,
        (None, usage) => usage,
    };
    let Some(usage) = usage else {
        return Ok(());
    };
    let counter = |key| {
        unique_member(usage, key, invalid)?
            .and_then(json::Ref::as_u64)
            .ok_or_else(invalid)
    };
    let input = counter("input_tokens")?;
    let output = counter("output_tokens")?;
    input.checked_add(output).ok_or_else(invalid)?;
    previous.input_tokens = Some(input);
    previous.output_tokens = Some(output);
    previous.cached_input_tokens = None;
    previous.cache_creation_input_tokens = None;
    Ok(())
}
