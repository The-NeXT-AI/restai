//! TypeSafe System One is a native decision endpoint, not a chat codec.
//! Keep opaque state/questions/assets and image bytes intact; only bind the model.
use crate::{Error, Result, buffer::BufferChain, json};
use bytes::Bytes;
use http::{HeaderMap, HeaderValue};
use std::collections::HashSet;

/// The only client-controlled provider headers forwarded by this operation.
/// Opt-ins must be explicit, unambiguous and exactly match the documented value.
pub fn opt_in_headers(input: &HeaderMap) -> Result<HeaderMap> {
    let mut output = HeaderMap::new();
    for name in [
        "typesafe-danger-zone-images",
        "typesafe-danger-zone-long-context",
    ] {
        let mut values = input.get_all(name).iter();
        if let Some(value) = values.next() {
            if values.next().is_some() || value != "true" {
                return Err(Error::Invalid(format!(
                    "{name} must be a single true value"
                )));
            }
            output.insert(name, HeaderValue::from_static("true"));
        }
    }
    Ok(output)
}

fn validate(input: json::Ref<'_>) -> Result<()> {
    if !input.is_object() {
        return Err(Error::Invalid(
            "System One request must be an object".into(),
        ));
    }
    let state = input.at("state");
    if !(state.is_string() || state.is_object() || state.is_array()) {
        return Err(Error::Invalid(
            "System One state must be text, an object or an array".into(),
        ));
    }
    if input
        .at("questions")
        .as_object()
        .is_none_or(|q| q.is_empty())
    {
        return Err(Error::Invalid(
            "System One requires a non-empty questions object".into(),
        ));
    }
    if input
        .get("stream")
        .is_some_and(|v| v.as_bool() != Some(false))
    {
        return Err(Error::Unsupported(
            "System One does not support streaming".into(),
        ));
    }
    // Question schemas, image opt-ins and future provider fields are validated
    // by TypeSafe, not coerced into text/tools or silently removed here.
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

/// TypeSafe places its JSON in the first `request` part, not in a text `model`
/// part. Rewrite only that JSON and borrow all binary parts without re-encoding.
pub fn rewrite_multipart(
    body: Bytes,
    boundary: &str,
    model: &str,
    model_json: &Bytes,
    max: usize,
) -> Result<BufferChain> {
    let parts = super::multipart::parse(&body, boundary)?;
    let request = parts
        .first()
        .filter(|p| p.name == "request")
        .ok_or_else(|| {
            Error::Invalid("System One multipart requires request as the first part".into())
        })?;
    let mut names = HashSet::new();
    if parts.iter().any(|part| !names.insert(part.name)) {
        return Err(Error::Invalid(
            "duplicate System One multipart part name".into(),
        ));
    }
    let range = request.data.clone();
    let rewritten = rewrite_json(body.slice(range.clone()), model, model_json, max)?;
    let mut out = BufferChain::default();
    out.push(body.slice(..range.start));
    for segment in rewritten {
        out.push(segment);
    }
    out.push(body.slice(range.end..));
    if out.byte_len() > max {
        return Err(Error::Limit("System One multipart request bytes"));
    }
    Ok(out)
}

/// One cumulative snapshot. Missing counters remain unknown; invalid/ambiguous
/// counters never mutate an earlier observation. Not a financial proof.
pub fn observe_billing_ref(
    previous: &mut crate::billing::BillingRecord,
    input: json::Ref<'_>,
) -> Result<()> {
    let invalid = || Error::Protocol("invalid or ambiguous System One token usage".into());
    let object = input.as_object().ok_or_else(invalid)?;
    let mut usage = None;
    let mut model = None;
    let mut ambiguous_model = false;
    let mut success = None;
    let mut error = None;
    for (name, value) in object.iter() {
        if (name == "success"
            && (success.replace(value).is_some() || value.as_bool() != Some(true)))
            || (name == "error" && (error.replace(value).is_some() || !value.is_null()))
        {
            return Err(invalid());
        }
        if name == "model" && model.replace(value).is_some() {
            ambiguous_model = true;
        }
        if name == "usage" && usage.replace(value).is_some() {
            return Err(invalid());
        }
    }
    let Some(usage) = usage else {
        return Ok(());
    };
    let usage = usage.as_object().ok_or_else(invalid)?;
    let mut input_tokens = None;
    let mut output_tokens = None;
    let mut total_tokens = None;
    for (name, value) in usage.iter() {
        let counter = match name {
            "input_tokens" => &mut input_tokens,
            "output_tokens" => &mut output_tokens,
            "total_tokens" => &mut total_tokens,
            _ => continue,
        };
        if counter.is_some() {
            return Err(invalid());
        }
        *counter = Some(value.as_u64().ok_or_else(invalid)?);
    }
    if let (Some(input), Some(output)) = (input_tokens, output_tokens) {
        let sum = input.checked_add(output).ok_or_else(invalid)?;
        if total_tokens.is_some_and(|n| n != sum) {
            return Err(invalid());
        }
    }
    previous.input_tokens = input_tokens;
    previous.output_tokens = output_tokens;
    previous.cached_input_tokens = None;
    previous.cache_creation_input_tokens = None;
    previous.provider_details = None;
    if let Some(model) = model {
        let model = model.as_str().filter(|s| !s.is_empty() && s.len() <= 256);
        previous.details().served_model = model.map(str::to_owned);
        previous.details().invalid = ambiguous_model || model.is_none();
    }
    Ok(())
}
