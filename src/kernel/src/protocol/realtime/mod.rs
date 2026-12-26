//! Native WebSocket protocol identities. Deliberately not chat/SSE adapters.
pub mod audio;
mod conversion;
mod usage;
use super::{Completion, GenerateRequest, ProtocolAdapter, StreamDecoder, StreamEncoder};
use crate::{Error, Result};
pub use conversion::{Duplex, RealtimeBridge};
use serde::{Deserialize, Serialize};
use serde_json::Value;
pub use usage::{
    gemini_http_usage, gemini_usage, openai_chat_usage, openai_image_usage, openai_realtime_usage,
    responses_usage,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Protocol {
    OpenaiRealtime,
    OpenaiResponsesWs,
    GeminiLive,
    GeminiLiveInteractions,
    OpenaiLive,
}
impl Protocol {
    pub fn name(self) -> &'static str {
        match self {
            Self::OpenaiRealtime => "openai-realtime",
            Self::OpenaiResponsesWs => "openai-responses-ws",
            Self::GeminiLive => "gemini-live",
            Self::GeminiLiveInteractions => "gemini-live-interactions",
            Self::OpenaiLive => "openai-live",
        }
    }
    pub fn can_convert(self, target: Self) -> bool {
        self == target
            || matches!(
                (self, target),
                (Self::OpenaiRealtime, Self::GeminiLive) | (Self::GeminiLive, Self::OpenaiRealtime)
            )
    }
    pub fn enabled(self) -> bool {
        match self {
            Self::OpenaiRealtime | Self::OpenaiResponsesWs | Self::OpenaiLive => {
                cfg!(feature = "protocol-openai")
            }
            Self::GeminiLive | Self::GeminiLiveInteractions => cfg!(feature = "protocol-gemini"),
        }
    }
    pub fn all() -> [Self; 5] {
        [
            Self::OpenaiRealtime,
            Self::OpenaiResponsesWs,
            Self::GeminiLive,
            Self::GeminiLiveInteractions,
            Self::OpenaiLive,
        ]
    }
    pub fn parse(name: &str) -> Option<Self> {
        Self::all().into_iter().find(|p| p.name() == name)
    }
}
pub struct Adapter(pub Protocol);
fn unsupported<T>() -> Result<T> {
    Err(Error::Unsupported(
        "WebSocket protocol requires a native duplex session, not chat/SSE conversion".into(),
    ))
}
struct NoSse;
impl StreamDecoder for NoSse {
    fn decode(&mut self, _: crate::sse::Event) -> Result<Vec<super::Delta>> {
        unsupported()
    }
    fn finish(&mut self) -> Result<Vec<super::Delta>> {
        unsupported()
    }
}
impl StreamEncoder for NoSse {
    fn encode(&mut self, _: super::Delta) -> Result<Vec<crate::sse::Event>> {
        unsupported()
    }
}
impl ProtocolAdapter for Adapter {
    fn name(&self) -> &str {
        self.0.name()
    }
    fn websocket_protocol(&self) -> Option<Protocol> {
        Some(self.0)
    }
    fn decode_request(&self, _: Value) -> Result<GenerateRequest> {
        unsupported()
    }
    fn encode_request(&self, _: &GenerateRequest) -> Result<Value> {
        unsupported()
    }
    fn decode_response(&self, _: Value) -> Result<Completion> {
        unsupported()
    }
    fn encode_response(&self, _: &Completion) -> Result<Value> {
        unsupported()
    }
    fn stream_decoder(&self, _: usize) -> Box<dyn StreamDecoder> {
        Box::new(NoSse)
    }
    fn stream_encoder(&self, _: &str, _: bool, _: usize) -> Box<dyn StreamEncoder> {
        Box::new(NoSse)
    }
    fn upstream_headers(&self, key: Option<&str>) -> Result<http::HeaderMap> {
        let mut headers = http::HeaderMap::new();
        if let Some(key) = key {
            let (name, value) = if matches!(
                self.0,
                Protocol::GeminiLive | Protocol::GeminiLiveInteractions
            ) {
                (
                    http::header::HeaderName::from_static("x-goog-api-key"),
                    key.to_owned(),
                )
            } else {
                (http::header::AUTHORIZATION, format!("Bearer {key}"))
            };
            let mut value = http::HeaderValue::from_str(&value)
                .map_err(|_| Error::Config("invalid WebSocket upstream credential".into()))?;
            value.set_sensitive(true);
            headers.insert(name, value);
        }
        Ok(headers)
    }
}

/// BidiGenerateContent can report multiple turns during one interaction.
/// Legacy peers omit interactionStatus. A supplied unknown status cannot prove completion.
pub fn gemini_turn_finished(event: &Value) -> Result<bool> {
    let Some(content) = event.get("serverContent") else {
        return Ok(false);
    };
    match content.get("turnComplete") {
        None | Some(Value::Bool(false)) => Ok(false),
        Some(Value::Bool(true)) => match content.get("interactionStatus") {
            None => Ok(true),
            Some(status) if status == "IDLE" => Ok(true),
            Some(status)
                if status == "IN_PROGRESS" || status == "INTERACTION_STATUS_UNSPECIFIED" =>
            {
                Ok(false)
            }
            _ => Err(Error::Protocol("invalid Gemini interactionStatus".into())),
        },
        _ => Err(Error::Protocol("invalid Gemini turnComplete".into())),
    }
}
