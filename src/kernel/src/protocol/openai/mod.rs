//! Independently compiled openai wire module: requests, responses, streams and transport policy.
mod billing;
pub(crate) use billing::observe as observe_billing;
mod request;
pub(super) mod response;
mod stream;

fn google_tool_signature(call: crate::json::Ref<'_>) -> crate::Result<Option<String>> {
    super::model::request::thought_signature(
        call.at("extra_content")
            .at("google")
            .at("thought_signature"),
    )
}
fn attach_google_tool_signature(call: &mut serde_json::Value, signature: Option<&str>) {
    if let Some(signature) = signature {
        call["extra_content"]["google"]["thought_signature"] = serde_json::json!(signature);
    }
}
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
    fn text_delta_has_no_usage(&self) -> bool {
        true
    }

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
            billing.observe_ref("openai", v)?;
            response::decode_ref(v)
        })
    }

    fn builtin_protocol(&self) -> Option<WireProtocol> {
        Some(WireProtocol::Openai)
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
        WireProtocol::Openai.name()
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
