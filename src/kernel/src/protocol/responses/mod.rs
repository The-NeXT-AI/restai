//! OpenAI Responses wire adapter. Native passthrough retains provider features;
//! cross-provider conversion is explicit, stateless and loss-checked.
mod request;
mod response;
mod stream;
use super::{
    Completion, GenerateRequest, MeteredRequest, MeteringCapabilities, ProtocolAdapter,
    RequestMetadata, StreamDecoder, StreamEncoder, WireProtocol,
};
use crate::{Result, billing::BillingRecord, json::Ref};
use serde_json::Value;
#[derive(Debug, Clone, Copy, Default)]
pub struct Adapter;
impl ProtocolAdapter for Adapter {
    fn name(&self) -> &str {
        "openai-responses"
    }
    fn stream_error_body(&self, message: &str) -> Value {
        serde_json::json!({
            "type": "response.failed",
            "response": {
                "status": "failed",
                "error": {"code": "upstream_stream_error", "message": message}
            }
        })
    }
    fn builtin_protocol(&self) -> Option<WireProtocol> {
        Some(WireProtocol::Openai)
    }
    fn output_limit(&self, value: Ref<'_>) -> Option<u64> {
        value.at("max_output_tokens").as_u64()
    }
    fn metering_capabilities(&self) -> MeteringCapabilities {
        MeteringCapabilities {
            bounded_text_tools: true,
            trusted_usage: true,
        }
    }
    fn inspect_metered_request(
        &self,
        value: Ref<'_>,
        stream: bool,
        model: &str,
    ) -> Result<MeteredRequest> {
        let canonical = request::decode(value)?;
        let wire = super::openai::Adapter.encode_request(&canonical)?;
        super::inspect_metered("openai", Ref::Compat(&wire), stream, model)
    }
    fn request_metadata(&self, v: &Value, _path: &str) -> Result<RequestMetadata> {
        if v.get("stream").is_some_and(|v| !v.is_boolean()) {
            return Err(crate::Error::Invalid("stream must be boolean".into()));
        }
        Ok(RequestMetadata {
            model: v["model"]
                .as_str()
                .ok_or_else(|| crate::Error::Invalid("model must be string".into()))?
                .into(),
            stream: v["stream"].as_bool().unwrap_or(false),
            include_usage: true,
        })
    }
    fn decode_request(&self, v: Value) -> Result<GenerateRequest> {
        request::decode(Ref::Compat(&v))
    }
    fn decode_request_buffer(
        &self,
        v: &mut [u8],
        path: &str,
    ) -> Result<(RequestMetadata, GenerateRequest)> {
        let _ = path;
        crate::json::with_tape(v, |v| {
            let r = request::decode(v)?;
            Ok((
                RequestMetadata {
                    model: r.model.clone(),
                    stream: r.stream,
                    include_usage: true,
                },
                r,
            ))
        })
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
        crate::json::with_slice(v, |v| response::usage(b, v))
    }
    fn observe_stream_usage(
        &self,
        b: &mut BillingRecord,
        event: &crate::sse::Event,
    ) -> Result<bool> {
        crate::json::with_slice(&event.data, |v| stream_usage_ref(b, v))
    }
    fn decode_response_metered_buffer(
        &self,
        v: &mut [u8],
        b: &mut BillingRecord,
    ) -> Result<Completion> {
        crate::json::with_tape(v, |v| {
            response::usage(b, v)?;
            response::decode(v)
        })
    }
    fn stream_decoder(&self, max: usize) -> Box<dyn StreamDecoder> {
        Box::new(stream::Decoder::new(max))
    }
    fn stream_encoder(&self, model: &str, _usage: bool, max: usize) -> Box<dyn StreamEncoder> {
        Box::new(stream::Encoder::new(model, max))
    }
}

fn stream_usage_ref(b: &mut BillingRecord, v: Ref<'_>) -> Result<bool> {
    response::usage(b, v.at("response"))?;
    Ok(matches!(
        v.at("type").as_str(),
        Some("response.completed" | "response.incomplete")
    ))
}

pub fn observe_billing_ref(b: &mut BillingRecord, v: Ref<'_>) -> Result<()> {
    if v.at("type")
        .as_str()
        .is_some_and(|t| t.starts_with("response."))
    {
        response::usage(b, v.at("response"))
    } else {
        response::usage(b, v)
    }
}
