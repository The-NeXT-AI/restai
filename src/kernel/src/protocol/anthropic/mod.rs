//! Independently compiled anthropic wire module: requests, responses, streams and transport policy.
mod billing;
pub(crate) use billing::observe as observe_billing;
mod request;
pub(super) mod response;
mod stream;
use super::{
    Completion, GenerateRequest, ProtocolAdapter, RequestMetadata, StreamDecoder, StreamEncoder,
    WireProtocol,
};
use crate::Result;
use serde_json::Value;
/// Stateless module descriptor. Each stream factory allocates fresh bounded state.
#[derive(Debug, Clone, Copy, Default)]
pub struct Adapter;
impl Adapter {
    /// Immutable JSON input via reusable SIMD scratch, for JS/native host helpers.
    pub fn decode_request_slice(&self, input: &[u8], _path: &str) -> Result<GenerateRequest> {
        crate::json::with_slice(input, |v| {
            let request = request::decode_ref(v)?;

            Ok(request)
        })
    }
    pub fn decode_response_slice(&self, input: &[u8]) -> Result<Completion> {
        crate::json::with_slice(input, response::decode_ref)
    }
}
impl ProtocolAdapter for Adapter {
    fn decode_response_observed_buffer(
        &self,
        input: &mut [u8],
        record: &mut crate::billing::BillingRecord,
    ) -> Result<Completion> {
        crate::json::with_tape(input, |v| {
            if billing::observe_ref(record, v).is_err() {
                *record = Default::default();
            }
            response::decode_ref(v)
        })
    }

    fn decode_response_metered_buffer(
        &self,
        input: &mut [u8],
        billing: &mut crate::billing::BillingRecord,
    ) -> Result<super::Completion> {
        crate::json::with_tape(input, |v| {
            billing.observe_ref("anthropic", v)?;
            response::decode_ref(v)
        })
    }

    fn upstream_headers(&self, key: Option<&str>) -> Result<http::HeaderMap> {
        let mut headers = http::HeaderMap::new();
        headers.insert(
            "anthropic-version",
            http::HeaderValue::from_static("2023-06-01"),
        );
        if let Some(key) = key {
            let mut value = http::HeaderValue::from_str(key)
                .map_err(|_| crate::Error::Config("invalid upstream key".into()))?;
            value.set_sensitive(true);
            headers.insert("x-api-key", value);
        }
        Ok(headers)
    }
    fn error_body(&self, status: http::StatusCode, message: &str) -> Value {
        let kind = match status.as_u16() {
            401 => "authentication_error",
            402 => "billing_error",
            403 => "permission_error",
            404 => "not_found_error",
            413 => "request_too_large",
            429 => "rate_limit_error",
            400..=499 => "invalid_request_error",
            503 | 529 => "overloaded_error",
            _ => "api_error",
        };
        serde_json::json!({"type":"error","error":{"type":kind,"message":message}})
    }

    fn builtin_protocol(&self) -> Option<WireProtocol> {
        Some(WireProtocol::Anthropic)
    }
    fn decode_request_buffer(
        &self,
        input: &mut [u8],
        _path: &str,
    ) -> Result<(RequestMetadata, GenerateRequest)> {
        crate::json::with_tape(input, |v| {
            let request = request::decode_ref(v)?;

            let meta = RequestMetadata {
                model: request.model.clone(),
                stream: request.stream,
                include_usage: request.include_usage,
            };
            Ok((meta, request))
        })
    }
    fn decode_response_buffer(&self, input: &mut [u8]) -> Result<Completion> {
        crate::json::with_tape(input, response::decode_ref)
    }
    fn name(&self) -> &str {
        WireProtocol::Anthropic.name()
    }
    fn request_metadata(&self, value: &Value, _path: &str) -> Result<RequestMetadata> {
        if value.get("stream").is_some_and(|v| !v.is_boolean()) {
            return Err(crate::Error::Invalid("stream must be boolean".into()));
        }
        Ok(RequestMetadata {
            model: value["model"]
                .as_str()
                .ok_or_else(|| crate::Error::Invalid("model must be string".into()))?
                .to_owned(),
            stream: value["stream"].as_bool().unwrap_or(false),
            include_usage: value["stream_options"]["include_usage"]
                .as_bool()
                .unwrap_or(false),
        })
    }
    fn decode_request(&self, value: Value) -> Result<GenerateRequest> {
        request::decode_ref(crate::json::Ref::Compat(&value))
    }
    fn encode_request(&self, request: &GenerateRequest) -> Result<Value> {
        request::encode(request)
    }
    fn decode_response(&self, value: Value) -> Result<Completion> {
        response::decode_ref(crate::json::Ref::Compat(&value))
    }
    fn encode_response(&self, response: &Completion) -> Result<Value> {
        response::encode(response)
    }
    fn stream_decoder(&self, max: usize) -> Box<dyn StreamDecoder> {
        Box::new(stream::Decoder::new(max))
    }
    fn stream_encoder(&self, model: &str, usage: bool, max: usize) -> Box<dyn StreamEncoder> {
        Box::new(stream::Encoder::new(model, usage, max))
    }
}

/// Shared trusted usage extraction from an already parsed provider object.
pub fn observe_billing_ref(
    record: &mut crate::billing::BillingRecord,
    value: crate::json::Ref<'_>,
) -> crate::Result<()> {
    billing::observe_ref(record, value)
}

/// Version-specific checks shared by Messages and the count_tokens endpoint.
/// Keep legacy-compatible hosts on the version they explicitly select.
pub fn validate_outbound(v: crate::json::Ref<'_>, version: &str) -> Result<()> {
    use crate::Error;
    fn check_user_parts(value: crate::json::Ref<'_>, depth: usize) -> Result<()> {
        if depth > 32 {
            return Err(Error::Limit("Messages content nesting"));
        }
        if let Some(parts) = value.as_array() {
            for part in parts {
                match part.at("type").as_str() {
                    Some("text")
                        if part
                            .at("citations")
                            .as_array()
                            .is_some_and(|a| !a.is_empty()) =>
                    {
                        return Err(Error::Invalid("user text cannot contain citations".into()));
                    }
                    Some("tool_result" | "search_result") => {
                        check_user_parts(part.at("content"), depth + 1)?
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }
    let model = v.at("model").as_str().unwrap_or_default();
    let sonnet56 = model == "claude-sonnet-5-6" || model.starts_with("claude-sonnet-5-6-");
    let modern = version == "2026-10-21";
    let invalid = |reason: &str| Error::Invalid(reason.to_owned());
    if (modern || sonnet56)
        && ["temperature", "top_p", "top_k"]
            .iter()
            .any(|key| v.get(key).is_some())
    {
        return Err(invalid(
            "selected Claude model or API version does not accept temperature, top_p or top_k",
        ));
    }
    let thinking = v.at("thinking");
    if sonnet56
        && (matches!(thinking.at("type").as_str(), Some("disabled" | "enabled"))
            || thinking.get("budget_tokens").is_some()
            || matches!(
                v.at("tool_choice").at("type").as_str(),
                Some("any" | "tool")
            ))
    {
        return Err(invalid(
            "Sonnet 5.6 requires adaptive thinking and does not support forced tool use",
        ));
    }
    if let Some(budget) = thinking.get("budget_tokens")
        && budget
            .as_u64()
            .is_none_or(|n| n < 1024 || v.at("max_tokens").as_u64().is_some_and(|max| n >= max))
    {
        return Err(invalid(
            "Claude thinking budget must be at least 1024 and below max_tokens",
        ));
    }
    if let Some(messages) = v.at("messages").as_array() {
        for (index, message) in messages.iter().enumerate() {
            let role = message.at("role").as_str();
            if sonnet56 && index + 1 == messages.len() && role == Some("assistant") {
                return Err(invalid("Sonnet 5.6 does not accept assistant prefill"));
            }
            if modern {
                match role {
                    Some("user") => check_user_parts(message.at("content"), 0)?,
                    Some("assistant")
                        if message.at("content").as_array().is_some_and(|a| {
                            a.iter().any(|part| part.at("type") == "document")
                        }) =>
                    {
                        return Err(invalid(
                            "assistant documents must be nested in a tool result",
                        ));
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(())
}
