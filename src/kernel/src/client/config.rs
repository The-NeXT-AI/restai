//! Host-supplied client policy; no environment, network or clock reads.
use crate::Pricing;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    pub max_request_bytes: usize,
    pub max_response_bytes: usize,
    pub max_event_bytes: usize,
    pub max_chunk_bytes: usize,
    pub max_output_batch_bytes: usize,
    pub max_stream_bytes: u64,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            max_request_bytes: 2 * 1024 * 1024,
            max_response_bytes: 8 * 1024 * 1024,
            max_event_bytes: 1024 * 1024,
            max_chunk_bytes: 256 * 1024,
            max_output_batch_bytes: 4 * 1024 * 1024,
            max_stream_bytes: 128 * 1024 * 1024,
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClientConfig {
    pub client_protocol: String,
    pub upstream_protocol: String,
    pub client_path: String,
    /// A fixed endpoint selected by the host, never accepted from an LLM body.
    pub upstream_url: String,
    pub upstream_model: Option<String>,
    pub stream: Option<bool>,
    pub request_id: Option<String>,
    /// Host-provided epoch seconds. The JS adapter fills this from Date.now().
    /// Zero is allowed and deterministic; no system clock is accessed by WASM.
    pub created_at: u64,
    pub allow_http: bool,
    /// Require a strict source and target mapping, including optional controls.
    pub strict_protocol_conversion: bool,
    pub limits: Limits,
    pub pricing: Option<Pricing>,
}
impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            client_protocol: "openai".into(),
            upstream_protocol: "openai".into(),
            client_path: "/v1/chat/completions".into(),
            upstream_url: String::new(),
            upstream_model: None,
            stream: None,
            request_id: None,
            created_at: 0,
            allow_http: false,
            strict_protocol_conversion: false,
            limits: Limits::default(),
            pricing: None,
        }
    }
}
pub fn compiled_protocols() -> Vec<&'static str> {
    use crate::protocol::WireProtocol;
    let mut protocols: Vec<_> = [
        WireProtocol::Openai,
        WireProtocol::Anthropic,
        WireProtocol::Gemini,
    ]
    .into_iter()
    .filter(|p| p.is_enabled())
    .map(|p| p.name())
    .collect();
    if WireProtocol::Openai.is_enabled() {
        protocols.push("openai-responses");
    }
    if WireProtocol::Gemini.is_enabled() {
        protocols.push("gemini-interactions");
    }
    protocols
}
