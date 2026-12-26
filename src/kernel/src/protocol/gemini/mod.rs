//! Independently compiled gemini wire module: requests, responses, streams and transport policy.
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
    pub fn decode_request_slice(&self, input: &[u8], path: &str) -> Result<GenerateRequest> {
        crate::json::with_slice(input, |v| {
            let mut request = request::decode_ref(v)?;
            request.model = path
                .rsplit('/')
                .next()
                .and_then(|p| p.rsplit_once(':'))
                .ok_or_else(|| crate::Error::Invalid("invalid Gemini path".into()))?
                .0
                .to_owned();
            request.stream = path.ends_with(":streamGenerateContent");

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
            billing.observe_ref("gemini", v)?;
            response::decode_ref(v)
        })
    }

    fn path_metadata(&self, path: &str) -> Result<Option<RequestMetadata>> {
        self.request_metadata(&Value::Null, path).map(Some)
    }
    fn validate_client_path(&self, path: &str) -> Result<()> {
        if !path.contains("/models/")
            || (!path.ends_with(":generateContent") && !path.ends_with(":streamGenerateContent"))
        {
            return Err(crate::Error::Config(
                "Gemini client route must contain /models/<model>:<method>".into(),
            ));
        }
        Ok(())
    }
    fn upstream_urls(&self, url: url::Url, model: Option<&str>) -> Result<[url::Url; 2]> {
        if model.is_some() {
            return Err(crate::Error::Config(
                "Gemini model is selected by upstream_url; omit upstream_model".into(),
            ));
        }
        if !url.path().ends_with(":generateContent")
            && !url.path().ends_with(":streamGenerateContent")
        {
            return Err(crate::Error::Config(
                "Gemini upstream URL must end with :generateContent or :streamGenerateContent"
                    .into(),
            ));
        }
        let model_path = url
            .path()
            .rsplit_once(':')
            .expect("validated Gemini URL")
            .0
            .to_owned();
        let mut urls = [url.clone(), url];
        urls[0].set_path(&format!("{model_path}:generateContent"));
        urls[1].set_path(&format!("{model_path}:streamGenerateContent"));
        urls[1].query_pairs_mut().append_pair("alt", "sse");
        Ok(urls)
    }
    fn upstream_headers(&self, key: Option<&str>) -> Result<http::HeaderMap> {
        let mut headers = http::HeaderMap::new();
        if let Some(key) = key {
            let mut value = http::HeaderValue::from_str(key)
                .map_err(|_| crate::Error::Config("invalid upstream key".into()))?;
            value.set_sensitive(true);
            headers.insert("x-goog-api-key", value);
        }
        Ok(headers)
    }
    fn error_body(&self, status: http::StatusCode, message: &str) -> Value {
        let reason = match status.as_u16() {
            400 | 422 => "INVALID_ARGUMENT",
            401 => "UNAUTHENTICATED",
            403 => "PERMISSION_DENIED",
            404 => "NOT_FOUND",
            408 | 504 => "DEADLINE_EXCEEDED",
            409 => "ABORTED",
            413 | 429 => "RESOURCE_EXHAUSTED",
            501 => "UNIMPLEMENTED",
            502 | 503 => "UNAVAILABLE",
            _ => "INTERNAL",
        };
        serde_json::json!({"error":{"code":status.as_u16(),"message":message,"status":reason}})
    }

    fn builtin_protocol(&self) -> Option<WireProtocol> {
        Some(WireProtocol::Gemini)
    }
    fn decode_request_buffer(
        &self,
        input: &mut [u8],
        path: &str,
    ) -> Result<(RequestMetadata, GenerateRequest)> {
        crate::json::with_tape(input, |v| {
            let mut request = request::decode_ref(v)?;
            request.model = path
                .rsplit('/')
                .next()
                .and_then(|p| p.rsplit_once(':'))
                .ok_or_else(|| crate::Error::Invalid("invalid Gemini path".into()))?
                .0
                .to_owned();
            request.stream = path.ends_with(":streamGenerateContent");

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
        WireProtocol::Gemini.name()
    }
    fn request_metadata(&self, _value: &Value, path: &str) -> Result<RequestMetadata> {
        // Gemini native paths are /v1beta/models/<model>:<method>. Public ids
        // may themselves contain '/' (provider-prefixed models), so the model
        // is the full tail after "/models/" up to the method suffix — not the
        // last path segment.
        let (model, method) = path
            .split("/models/")
            .nth(1)
            .and_then(|tail| tail.rsplit_once(':'))
            .ok_or_else(|| crate::Error::Invalid("invalid Gemini client path".into()))?;
        Ok(RequestMetadata {
            model: model.into(),
            stream: method == "streamGenerateContent",
            include_usage: true,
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
