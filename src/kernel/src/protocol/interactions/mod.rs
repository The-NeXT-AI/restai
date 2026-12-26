//! Gemini Interactions (steps schema), independent of GenerateContent.
//! Native requests preserve provider extensions; conversion is stateless and loss-checked.
mod request;
mod response;
mod stream;
use super::{
    Completion, GenerateRequest, MeteringCapabilities, ProtocolAdapter, RequestMetadata,
    StreamDecoder, StreamEncoder, WireProtocol,
};
use crate::{Error, Result, billing::BillingRecord, json::Ref, sse::Event};
use serde_json::Value;
#[derive(Debug, Clone, Copy, Default)]
pub struct Adapter;
impl ProtocolAdapter for Adapter {
    fn name(&self) -> &str {
        "gemini-interactions"
    }
    fn builtin_protocol(&self) -> Option<WireProtocol> {
        Some(WireProtocol::Gemini)
    }
    fn metering_capabilities(&self) -> MeteringCapabilities {
        // Usage analytics is supported, but hosted tools/agents and thinking do not
        // yet have a bounded financial proof. Never inherit GenerateContent's proof.
        MeteringCapabilities {
            bounded_text_tools: false,
            trusted_usage: true,
        }
    }
    fn inspect_metered_request(
        &self,
        _: Ref<'_>,
        _: bool,
        _: &str,
    ) -> Result<super::MeteredRequest> {
        Err(Error::Unsupported(
            "Interactions does not yet provide a bounded financial request proof".into(),
        ))
    }
    fn output_limit(&self, v: Ref<'_>) -> Option<u64> {
        v.at("generation_config").at("max_output_tokens").as_u64()
    }
    fn upstream_urls(&self, url: url::Url, _model: Option<&str>) -> Result<[url::Url; 2]> {
        if !url.path().ends_with("/interactions") {
            return Err(Error::Config(
                "Gemini Interactions endpoint must end with /interactions".into(),
            ));
        }
        Ok([url.clone(), url])
    }
    fn upstream_headers(&self, key: Option<&str>) -> Result<http::HeaderMap> {
        super::gemini::Adapter.upstream_headers(key)
    }
    fn error_body(&self, status: http::StatusCode, message: &str) -> Value {
        super::gemini::Adapter.error_body(status, message)
    }
    fn stream_error_body(&self, message: &str) -> Value {
        serde_json::json!({"event_type":"error","error":{"code":"urn:restai:error:gateway","message":message}})
    }
    fn request_metadata(&self, v: &Value, _: &str) -> Result<RequestMetadata> {
        request::metadata(Ref::Compat(v))
    }
    fn passthrough_metadata(&self, input: &[u8], _: &str) -> Result<Option<RequestMetadata>> {
        crate::json::with_slice(input, |v| {
            let metadata = request::metadata(v)?;
            Ok(v.get("agent").is_some().then_some(metadata))
        })
    }
    fn decode_request(&self, v: Value) -> Result<GenerateRequest> {
        request::decode(Ref::Compat(&v))
    }
    fn decode_request_buffer(
        &self,
        v: &mut [u8],
        _: &str,
    ) -> Result<(RequestMetadata, GenerateRequest)> {
        crate::json::with_tape(v, |v| Ok((request::metadata(v)?, request::decode(v)?)))
    }
    fn encode_request(&self, r: &GenerateRequest) -> Result<Value> {
        request::encode(r)
    }
    fn decode_response(&self, v: Value) -> Result<Completion> {
        response::decode(Ref::Compat(&v))
    }
    fn decode_response_buffer(&self, v: &mut [u8]) -> Result<Completion> {
        crate::json::with_tape(v, response::decode)
    }
    fn encode_response(&self, c: &Completion) -> Result<Value> {
        response::encode(c)
    }
    fn observe_usage(&self, b: &mut BillingRecord, v: &[u8]) -> Result<()> {
        crate::json::with_slice(v, |v| observe_billing_ref(b, v))
    }
    fn observe_stream_usage(&self, b: &mut BillingRecord, e: &Event) -> Result<bool> {
        if e.data.is_empty() {
            return Ok(false);
        }
        crate::json::with_slice(&e.data, |v| {
            observe_billing_ref(b, v)?;
            Ok(v.at("event_type") == "interaction.completed")
        })
    }
    fn stream_decoder(&self, max: usize) -> Box<dyn StreamDecoder> {
        Box::new(stream::Decoder::new(max))
    }
    fn stream_encoder(&self, model: &str, _: bool, max: usize) -> Box<dyn StreamEncoder> {
        Box::new(stream::Encoder::new(model, max))
    }
}
/// Observe only cumulative usage. step_usage is per-step, not a cumulative snapshot.
pub fn observe_billing_ref(b: &mut BillingRecord, v: Ref<'_>) -> Result<()> {
    let resource = if v.get("interaction").is_some() {
        v.at("interaction")
    } else {
        v
    };
    response::usage(b, resource)?;
    response::usage(b, v.at("metadata"))
}
/// Native client terminal detection without decoding opaque provider steps.
pub fn stream_terminal(event: &Event) -> Result<bool> {
    if event.data.is_empty() {
        return Ok(false);
    }
    crate::json::with_slice(&event.data, |v| {
        let kind = v.at("event_type").as_str();
        if event
            .event
            .as_deref()
            .is_some_and(|name| Some(name) != kind)
        {
            return Err(Error::Protocol(
                "Interactions SSE event type mismatch".into(),
            ));
        }
        if kind == Some("error") {
            return Err(Error::Protocol("Interactions upstream failed".into()));
        }
        if kind == Some("interaction.completed") {
            if v.at("interaction")
                .at("id")
                .as_str()
                .is_none_or(|id| id.is_empty() || id.len() > 512)
            {
                return Err(Error::Protocol(
                    "Interactions terminal id missing/invalid".into(),
                ));
            }
            if !matches!(
                v.at("interaction").at("status").as_str(),
                Some("completed" | "requires_action" | "requires_continuation" | "incomplete")
            ) {
                return Err(Error::Protocol(
                    "Interactions terminal status mismatch".into(),
                ));
            }
            let resource = v.at("interaction");
            if resource.at("status") == "requires_continuation"
                && resource
                    .at("continuation_token")
                    .as_str()
                    .is_none_or(str::is_empty)
            {
                return Err(Error::Protocol(
                    "Interactions continuation token missing".into(),
                ));
            }
            return Ok(true);
        }
        Ok(false)
    })
}

/// Additional ownership boundary for native multi-tenant shared credentials.
pub fn validate_shared_request(v: Ref<'_>) -> Result<()> {
    fn reject_uri(v: Ref<'_>, depth: usize) -> Result<()> {
        if depth > 64 {
            return Err(Error::Limit("Interactions resource nesting"));
        }
        if let Some(object) = v.as_object() {
            for (key, value) in object.iter() {
                if key == "uri" {
                    return Err(Error::Unsupported(
                        "shared Interactions URI requires host resource authorization".into(),
                    ));
                }
                reject_uri(value, depth + 1)?;
            }
        } else if let Some(array) = v.as_array() {
            for value in array {
                reject_uri(value, depth + 1)?;
            }
        }
        Ok(())
    }
    reject_uri(v, 0)?;

    if v.at("store").as_bool() != Some(false)
        || v.get("agent").is_some()
        || v.get("background")
            .is_some_and(|v| v.as_bool() != Some(false))
        || v.get("tools").is_some_and(|tools| {
            tools
                .as_array()
                .is_none_or(|tools| tools.iter().any(|t| t.at("type") != "function"))
        })
    {
        return Err(Error::Unsupported("shared Interactions require explicit store=false, foreground model input and function tools only".into()));
    }
    Ok(())
}
