//! Compile-time builtin selection and legacy enum facade; no dynamic loading.
use super::{
    Completion, Delta, GenerateRequest, ProtocolAdapter, RequestMetadata, StopReason,
    StreamDecoder, StreamEncoder,
};
use crate::{Result, sse::Event};
use serde::{Deserialize, Serialize};
use serde_json::Value;

macro_rules! dispatch_builtin {
    ($p:expr, $module:ident, $body:expr) => {
        match $p {
            #[cfg(feature = "protocol-openai")]
            WireProtocol::Openai => {
                use crate::protocol::openai as $module;
                $body
            }
            #[cfg(feature = "protocol-anthropic")]
            WireProtocol::Anthropic => {
                use crate::protocol::anthropic as $module;
                $body
            }
            #[cfg(feature = "protocol-gemini")]
            WireProtocol::Gemini => {
                use crate::protocol::gemini as $module;
                $body
            }
            #[cfg(not(feature = "protocol-openai"))]
            WireProtocol::Openai => Err(crate::Error::Config(
                "protocol openai is not compiled; enable protocol-openai".into(),
            )),
            #[cfg(not(feature = "protocol-anthropic"))]
            WireProtocol::Anthropic => Err(crate::Error::Config(
                "protocol anthropic is not compiled; enable protocol-anthropic".into(),
            )),
            #[cfg(not(feature = "protocol-gemini"))]
            WireProtocol::Gemini => Err(crate::Error::Config(
                "protocol gemini is not compiled; enable protocol-gemini".into(),
            )),
        }
    };
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WireProtocol {
    Openai,
    Anthropic,
    Gemini,
}
impl WireProtocol {
    /// Whether this wire implementation was selected at compile time.
    pub const fn is_enabled(self) -> bool {
        match self {
            Self::Openai => cfg!(feature = "protocol-openai"),
            Self::Anthropic => cfg!(feature = "protocol-anthropic"),
            Self::Gemini => cfg!(feature = "protocol-gemini"),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Openai => "openai",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gemini",
        }
    }
}
/// Configuration-time builtin selection, shared by all entry points. Cargo
/// features are additive: capabilities come from the kernel, not a wrapper.
pub fn builtin_adapter(name: &str) -> Result<std::sync::Arc<dyn ProtocolAdapter>> {
    if let Some(protocol) = super::realtime::Protocol::parse(name).filter(|p| p.enabled()) {
        return Ok(std::sync::Arc::new(super::realtime::Adapter(protocol)));
    }
    if let Some(adapter) = super::operations::adapter(name) {
        return Ok(adapter);
    }

    match name {
        #[cfg(feature = "protocol-openai")]
        "openai-responses" => Ok(std::sync::Arc::new(crate::protocol::responses::Adapter)),
        #[cfg(feature = "protocol-openai")]
        "openai" => Ok(std::sync::Arc::new(crate::protocol::openai::Adapter)),
        #[cfg(feature = "protocol-anthropic")]
        "anthropic" => Ok(std::sync::Arc::new(crate::protocol::anthropic::Adapter)),
        #[cfg(feature = "protocol-gemini")]
        "gemini" => Ok(std::sync::Arc::new(crate::protocol::gemini::Adapter)),
        #[cfg(feature = "protocol-gemini")]
        "gemini-interactions" => Ok(std::sync::Arc::new(crate::protocol::interactions::Adapter)),
        _ => Err(crate::Error::Config(format!(
            "protocol {name} is not compiled/installed"
        ))),
    }
}
#[cfg_attr(
    not(any(
        feature = "protocol-openai",
        feature = "protocol-anthropic",
        feature = "protocol-gemini"
    )),
    allow(unused_variables)
)]
impl StopReason {
    pub fn parse(p: WireProtocol, s: &str) -> Result<Self> {
        dispatch_builtin!(p, module, module::response::parse_reason(s))
    }
    pub fn wire(self, p: WireProtocol) -> Result<&'static str> {
        dispatch_builtin!(p, module, module::response::wire_reason(self))
    }
}
/// Backwards-compatible enum facade. New code may register individual modules.
pub struct BuiltinAdapter(pub WireProtocol);
#[cfg_attr(
    not(any(
        feature = "protocol-openai",
        feature = "protocol-anthropic",
        feature = "protocol-gemini"
    )),
    allow(unused_variables)
)]
impl BuiltinAdapter {
    pub fn decode_request_slice(&self, input: &[u8], path: &str) -> Result<GenerateRequest> {
        dispatch_builtin!(
            self.0,
            module,
            module::Adapter.decode_request_slice(input, path)
        )
    }
    pub fn decode_response_slice(&self, input: &[u8]) -> Result<Completion> {
        dispatch_builtin!(self.0, module, module::Adapter.decode_response_slice(input))
    }
}
#[cfg_attr(
    not(any(
        feature = "protocol-openai",
        feature = "protocol-anthropic",
        feature = "protocol-gemini"
    )),
    allow(unused_variables)
)]
impl ProtocolAdapter for BuiltinAdapter {
    fn text_delta_has_no_usage(&self) -> bool {
        self.0 == WireProtocol::Openai
    }

    fn name(&self) -> &str {
        self.0.name()
    }
    fn builtin_protocol(&self) -> Option<WireProtocol> {
        self.0.is_enabled().then_some(self.0)
    }
    fn path_metadata(&self, path: &str) -> Result<Option<RequestMetadata>> {
        dispatch_builtin!(self.0, module, module::Adapter.path_metadata(path))
    }
    fn validate_client_path(&self, path: &str) -> Result<()> {
        dispatch_builtin!(self.0, module, module::Adapter.validate_client_path(path))
    }
    fn upstream_urls(&self, url: url::Url, model: Option<&str>) -> Result<[url::Url; 2]> {
        dispatch_builtin!(self.0, module, module::Adapter.upstream_urls(url, model))
    }
    fn upstream_headers(&self, key: Option<&str>) -> Result<http::HeaderMap> {
        dispatch_builtin!(self.0, module, module::Adapter.upstream_headers(key))
    }
    fn error_body(&self, status: http::StatusCode, message: &str) -> Value {
        dispatch_builtin!(
            self.0,
            module,
            Ok::<_, crate::Error>(module::Adapter.error_body(status, message))
        )
        .unwrap_or_else(|_| serde_json::json!({"error":{"type":"gateway_error","message":message}}))
    }
    fn decode_request_buffer(
        &self,
        input: &mut [u8],
        path: &str,
    ) -> Result<(RequestMetadata, GenerateRequest)> {
        dispatch_builtin!(
            self.0,
            module,
            module::Adapter.decode_request_buffer(input, path)
        )
    }
    fn decode_response_buffer(&self, input: &mut [u8]) -> Result<Completion> {
        dispatch_builtin!(
            self.0,
            module,
            module::Adapter.decode_response_buffer(input)
        )
    }
    fn request_metadata(&self, value: &Value, path: &str) -> Result<RequestMetadata> {
        dispatch_builtin!(
            self.0,
            module,
            module::Adapter.request_metadata(value, path)
        )
    }
    fn decode_request(&self, value: Value) -> Result<GenerateRequest> {
        dispatch_builtin!(self.0, module, module::Adapter.decode_request(value))
    }
    fn encode_request(&self, request: &GenerateRequest) -> Result<Value> {
        dispatch_builtin!(self.0, module, module::Adapter.encode_request(request))
    }
    fn decode_response(&self, value: Value) -> Result<Completion> {
        dispatch_builtin!(self.0, module, module::Adapter.decode_response(value))
    }
    fn encode_response(&self, response: &Completion) -> Result<Value> {
        dispatch_builtin!(self.0, module, module::Adapter.encode_response(response))
    }
    fn stream_decoder(&self, max: usize) -> Box<dyn StreamDecoder> {
        dispatch_builtin!(
            self.0,
            module,
            Ok::<_, crate::Error>(module::Adapter.stream_decoder(max))
        )
        .unwrap_or_else(|_| Box::new(Unavailable(self.0)))
    }
    fn stream_encoder(&self, model: &str, usage: bool, max: usize) -> Box<dyn StreamEncoder> {
        dispatch_builtin!(
            self.0,
            module,
            Ok::<_, crate::Error>(module::Adapter.stream_encoder(model, usage, max))
        )
        .unwrap_or_else(|_| Box::new(Unavailable(self.0)))
    }
}
struct Unavailable(WireProtocol);
impl Unavailable {
    fn error(&self) -> crate::Error {
        crate::Error::Config(format!(
            "protocol {} is not compiled; enable protocol-{}",
            self.0.name(),
            self.0.name()
        ))
    }
}
impl StreamDecoder for Unavailable {
    fn decode(&mut self, _event: Event) -> Result<Vec<Delta>> {
        Err(self.error())
    }
    fn finish(&mut self) -> Result<Vec<Delta>> {
        Err(self.error())
    }
}
impl StreamEncoder for Unavailable {
    fn encode(&mut self, _delta: Delta) -> Result<Vec<Event>> {
        Err(self.error())
    }
}
