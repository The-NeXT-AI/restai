//! Synchronous/fused protocol contract plus opt-in async companions.
use super::{
    Completion, Delta, GenerateRequest, MeteredRequest, MeteringCapabilities, WireProtocol,
    inspect_metered,
};
use crate::{Result, sse::Event};
use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub trait StreamDecoder: Send {
    fn enable_content_observation(&mut self) {}
    fn has_content(&self) -> bool {
        false
    }
    /// Opt in to best-effort usage observation from the decoder's parsed view.
    /// This must not make optional analytics errors fail protocol conversion.
    fn enable_usage_observation(&mut self) -> bool {
        false
    }
    /// Take a new cumulative snapshot, with the provider's terminal-use hint.
    fn take_usage_observation(&mut self) -> Option<(&crate::billing::BillingRecord, Result<bool>)> {
        None
    }
    /// Opt-in trusted usage sharing. Default keeps custom adapters source-compatible.
    fn enable_billing(&mut self) -> bool {
        false
    }
    fn billing(&self) -> Option<&crate::billing::BillingRecord> {
        None
    }
    fn billing_complete(&self) -> bool {
        false
    }

    fn asynchronous(&self) -> bool {
        false
    }
    fn decode_async(&mut self, event: Event) -> BoxFuture<'_, Result<Vec<Delta>>> {
        Box::pin(async move { self.decode(event) })
    }
    fn finish_async(&mut self) -> BoxFuture<'_, Result<Vec<Delta>>> {
        Box::pin(async move { self.finish() })
    }
    fn transcode_into(
        &mut self,
        event: Event,
        encoder: &mut dyn StreamEncoder,
        out: &mut Vec<Event>,
    ) -> Result<()> {
        out.extend(self.transcode(event, encoder)?);
        Ok(())
    }
    fn decode(&mut self, event: Event) -> Result<Vec<Delta>>;
    /// Fused path: builtins borrow token strings through encoding, avoiding the
    /// intermediate owned Delta strings. Existing plugins keep working unchanged.
    fn transcode(&mut self, event: Event, encoder: &mut dyn StreamEncoder) -> Result<Vec<Event>> {
        let mut out = Vec::new();
        for delta in self.decode(event)? {
            out.extend(encoder.encode(delta)?);
        }
        Ok(out)
    }
    fn finish(&mut self) -> Result<Vec<Delta>>;
    fn is_complete(&self) -> bool {
        false
    }
}
/// Request-scoped fields for reconstructed Responses objects. Keep no prompts or history.
#[derive(Clone, Default)]
pub struct ResponseContext {
    fields: Option<std::sync::Arc<Value>>,
    #[cfg(feature = "protocol-openai")]
    obfuscate: bool,
}
impl ResponseContext {
    pub fn new(client: &str, r: &GenerateRequest) -> Self {
        #[cfg(feature = "protocol-openai")]
        let obfuscate = r.stream
            && matches!(client, "openai" | "openai-responses")
            && r.openai_options
                .as_ref()
                .and_then(|v| v.pointer("/stream_options/include_obfuscation"))
                .and_then(Value::as_bool)
                .unwrap_or(true);
        if client != "openai-responses" {
            return Self {
                fields: None,
                #[cfg(feature = "protocol-openai")]
                obfuscate,
            };
        }
        let choice = match r.tool_choice.as_ref() {
            Some(t) if t.is_object() => {
                serde_json::json!({"type":"function","name":t["function"]["name"]})
            }
            Some(t) => t.clone(),
            None => serde_json::json!("auto"),
        };
        let tools = r.tools.iter().map(|t| serde_json::json!({"type":"function","name":t.name,
            "description":t.description,"parameters":t.parameters,"strict":t.strict.unwrap_or(false)})).collect::<Vec<_>>();
        let mut fields = serde_json::json!({"tools":tools,"tool_choice":choice,
            "parallel_tool_calls":r.parallel_tool_calls.unwrap_or(true),"store":false});
        if let Some(options) = &r.openai_options {
            // The actual serving tier can differ from the one requested.
            for key in [
                "metadata",
                "prompt_cache_key",
                "prompt_cache_retention",
                "safety_identifier",
                "user",
            ] {
                if let Some(value) = options.get(key) {
                    fields[key] = value.clone();
                }
            }
        }
        if let Some(n) = r.generation_options.top_logprobs {
            fields["top_logprobs"] = serde_json::json!(n);
        }
        if let Some(t) = r.temperature {
            fields["temperature"] = serde_json::json!(t);
        }
        if let Some(p) = r.top_p {
            fields["top_p"] = serde_json::json!(p);
        }
        if let Some(format) = &r.output_format {
            fields["text"]["format"] = super::request_support::encode_openai_format(format, false);
        }
        if let Some(verbosity) = &r.verbosity {
            fields["text"]["verbosity"] = serde_json::json!(verbosity);
        }
        if let Some(n) = r.max_tokens {
            fields["max_output_tokens"] = serde_json::json!(n);
        }
        Self {
            fields: Some(std::sync::Arc::new(fields)),
            #[cfg(feature = "protocol-openai")]
            obfuscate,
        }
    }
    /// Pad only synthetic OpenAI JSON delta events. Never change the provider's
    /// native bytes, terminal marker, or usage-only chunks.
    #[cfg(feature = "protocol-openai")]
    pub(crate) fn pad_delta(&self, mut event: Event) -> Event {
        if self.obfuscate {
            let mut data = Vec::with_capacity(self.delta_capacity(event.data.len()));
            data.extend_from_slice(&event.data);
            self.pad_delta_json(&mut data);
            event.data = data.into();
        }
        event
    }

    #[cfg(feature = "protocol-openai")]
    pub(super) fn delta_capacity(&self, bytes: usize) -> usize {
        // The field adds its tag, up to 32 hex digits and a closing quote.
        bytes
            + if self.obfuscate {
                Self::PAD_TAG.len() + 33
            } else {
                0
            }
    }

    #[cfg(feature = "protocol-openai")]
    const PAD_TAG: &'static [u8] = br#","obfuscation":""#;

    #[cfg(feature = "protocol-openai")]
    pub(super) fn pad_delta_json(&self, padded: &mut Vec<u8>) {
        use std::hash::BuildHasher;
        if !self.obfuscate {
            return;
        }
        assert_eq!(padded.pop(), Some(b'}'), "serialized JSON object");
        let tag = Self::PAD_TAG;
        let len = 32 - (padded.len() + tag.len() + 2) % 32;
        let random = std::collections::hash_map::RandomState::new();
        padded.extend_from_slice(tag);
        for i in 0..len.div_ceil(16) {
            let mut word = random.hash_one(i);
            for _ in 0..16.min(len - i * 16) {
                padded.push(b"0123456789abcdef"[(word & 15) as usize]);
                word >>= 4;
            }
        }
        padded.extend_from_slice(b"\"}");
    }
    pub fn apply(&self, response: &mut Value) {
        if let Some(fields) = &self.fields
            && let Some(object) = response.as_object_mut()
        {
            object.extend(fields.as_object().expect("response fields").clone());
        }
    }
}

pub trait StreamEncoder: Send {
    fn set_response_context(&mut self, _context: ResponseContext) {}
    fn asynchronous(&self) -> bool {
        false
    }
    fn encode_async(&mut self, delta: Delta) -> BoxFuture<'_, Result<Vec<Event>>> {
        Box::pin(async move { self.encode(delta) })
    }
    fn encode_many_async<'a>(
        &'a mut self,
        deltas: Vec<Delta>,
        max: usize,
    ) -> BoxFuture<'a, Result<Vec<Event>>> {
        Box::pin(async move {
            let mut out = Vec::new();
            let mut size = 0usize;
            for delta in deltas {
                crate::events::append_events(
                    &mut out,
                    self.encode_async(delta).await?,
                    &mut size,
                    max,
                )?;
            }
            Ok(out)
        })
    }
    fn encode_text_into(&mut self, text: &str, out: &mut Vec<Event>) -> Result<()> {
        out.extend(self.encode_text(text)?);
        Ok(())
    }
    fn encode_arguments_into(
        &mut self,
        index: usize,
        args: &str,
        out: &mut Vec<Event>,
    ) -> Result<()> {
        out.extend(self.encode_arguments(index, args)?);
        Ok(())
    }
    fn encode(&mut self, delta: Delta) -> Result<Vec<Event>>;
    fn encode_text(&mut self, text: &str) -> Result<Vec<Event>> {
        self.encode(Delta::Text(text.to_owned()))
    }
    fn encode_arguments(&mut self, index: usize, args: &str) -> Result<Vec<Event>> {
        self.encode(Delta::ToolArguments {
            index,
            json: args.to_owned(),
        })
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestMetadata {
    pub model: String,
    pub stream: bool,
    pub include_usage: bool,
}
pub trait ProtocolAdapter: Send + Sync {
    fn websocket_protocol(&self) -> Option<super::realtime::Protocol> {
        None
    }
    /// Non-chat endpoint operation, handled by the host with bounded transport.
    fn operation(&self) -> Option<super::operations::Spec> {
        None
    }

    /// Scheduling hint only; dispatch still requires the full eligibility proof.
    fn output_limit(&self, value: crate::json::Ref<'_>) -> Option<u64> {
        match self.builtin_protocol() {
            Some(WireProtocol::Gemini) => {
                value.at("generationConfig").at("maxOutputTokens").as_u64()
            }
            Some(WireProtocol::Openai) | Some(WireProtocol::Anthropic) => value
                .at("max_tokens")
                .as_u64()
                .or(value.at("max_completion_tokens").as_u64()),
            None => None,
        }
    }
    /// Explicit trusted Rust adapter extension. JS/filter billing is never a proof.
    fn metering_capabilities(&self) -> MeteringCapabilities {
        let enabled = self
            .builtin_protocol()
            .is_some_and(WireProtocol::is_enabled);
        MeteringCapabilities {
            bounded_text_tools: enabled,
            trusted_usage: enabled,
        }
    }
    fn inspect_metered_request(
        &self,
        value: crate::json::Ref<'_>,
        stream: bool,
        model: &str,
    ) -> Result<MeteredRequest> {
        let protocol = self.builtin_protocol().ok_or_else(|| {
            crate::Error::Unsupported("adapter has no bounded-request proof".into())
        })?;
        inspect_metered(protocol.name(), value, stream, model)
    }
    fn observe_usage(
        &self,
        record: &mut crate::billing::BillingRecord,
        input: &[u8],
    ) -> Result<()> {
        record.observe(self.name(), input)
    }

    /// Explicit opt-in only: a fully validated canonical single-choice text
    /// delta with no usage/extension fields cannot update this adapter's usage.
    /// Custom adapters may have per-event semantics and MUST default to false.
    fn text_delta_has_no_usage(&self) -> bool {
        false
    }

    /// Best-effort observation is separate from strict paid metering. Ordinary
    /// token events need no extra parse; the caller must never fail forwarding
    /// merely because optional analytics could not interpret a usage extension.
    fn observe_stream_usage(
        &self,
        record: &mut crate::billing::BillingRecord,
        event: &Event,
    ) -> Result<bool> {
        if !stream_usage_candidate(&event.data) {
            return Ok(false);
        }
        crate::json::with_slice(&event.data, |value| {
            observe_stream_usage_ref(record, self.name(), self.builtin_protocol(), value)
        })
    }

    fn decode_response_observed_buffer(
        &self,
        input: &mut [u8],
        record: &mut crate::billing::BillingRecord,
    ) -> Result<Completion> {
        if self.observe_usage(record, input).is_err() {
            *record = Default::default();
        }
        self.decode_response_buffer(input)
    }

    fn decode_response_metered_buffer(
        &self,
        input: &mut [u8],
        billing: &mut crate::billing::BillingRecord,
    ) -> Result<Completion> {
        self.observe_usage(billing, input)?;
        self.decode_response_buffer(input)
    }

    fn asynchronous(&self) -> bool {
        false
    }
    fn decode_request_buffer_async<'a>(
        &'a self,
        input: &'a mut [u8],
        path: &'a str,
    ) -> BoxFuture<'a, Result<(RequestMetadata, GenerateRequest)>> {
        Box::pin(async move { self.decode_request_buffer(input, path) })
    }
    fn decode_response_buffer_async<'a>(
        &'a self,
        input: &'a mut [u8],
    ) -> BoxFuture<'a, Result<Completion>> {
        Box::pin(async move { self.decode_response_buffer(input) })
    }
    fn request_metadata_async<'a>(
        &'a self,
        input: &'a Value,
        path: &'a str,
    ) -> BoxFuture<'a, Result<RequestMetadata>> {
        Box::pin(async move { self.request_metadata(input, path) })
    }
    fn decode_request_async(&self, input: Value) -> BoxFuture<'_, Result<GenerateRequest>> {
        Box::pin(async move { self.decode_request(input) })
    }
    fn encode_request_async<'a>(
        &'a self,
        input: &'a GenerateRequest,
    ) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move { self.encode_request(input) })
    }
    fn encode_response_async<'a>(&'a self, input: &'a Completion) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move { self.encode_response(input) })
    }
    /// Optional native routing identity outside `model` (e.g. Interactions agent).
    /// A returned identity cannot be rewritten using an upstream model alias.
    fn passthrough_metadata(&self, _input: &[u8], _path: &str) -> Result<Option<RequestMetadata>> {
        Ok(None)
    }
    /// Optional routing metadata carried by the URL instead of JSON.
    fn path_metadata(&self, _path: &str) -> Result<Option<RequestMetadata>> {
        Ok(None)
    }
    fn validate_client_path(&self, _path: &str) -> Result<()> {
        Ok(())
    }
    fn upstream_urls(&self, url: url::Url, _model: Option<&str>) -> Result<[url::Url; 2]> {
        Ok([url.clone(), url])
    }
    fn upstream_headers(&self, key: Option<&str>) -> Result<http::HeaderMap> {
        let mut headers = http::HeaderMap::new();
        if let Some(key) = key {
            let mut value = http::HeaderValue::from_str(&format!("Bearer {key}"))
                .map_err(|_| crate::Error::Config("invalid upstream key".into()))?;
            value.set_sensitive(true);
            headers.insert(http::header::AUTHORIZATION, value);
        }
        Ok(headers)
    }
    /// Data object for a gateway-generated SSE error. Existing protocols keep
    /// their legacy envelope; protocols with a distinct event schema may override.
    fn stream_error_body(&self, message: &str) -> Value {
        serde_json::json!({"type":"error","error":{"type":"gateway_error","message":message}})
    }
    fn error_body(&self, _status: http::StatusCode, message: &str) -> Value {
        serde_json::json!({"error":{"type":"gateway_error","message":message}})
    }
    fn name(&self) -> &str;
    fn builtin_protocol(&self) -> Option<WireProtocol> {
        None
    }
    fn decode_request_buffer(
        &self,
        input: &mut [u8],
        path: &str,
    ) -> Result<(RequestMetadata, GenerateRequest)> {
        let mut value: Value = crate::json::from_mut_slice(input)?;
        let meta = self.request_metadata(&value, path)?;
        if self.path_metadata(path)?.is_some() {
            value["model"] = serde_json::json!(meta.model);
            value["stream"] = serde_json::json!(meta.stream);
        }
        Ok((meta, self.decode_request(value)?))
    }
    fn decode_response_buffer(&self, input: &mut [u8]) -> Result<Completion> {
        self.decode_response(crate::json::from_mut_slice(input)?)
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
    fn decode_request(&self, value: Value) -> Result<GenerateRequest>;
    fn encode_request(&self, request: &GenerateRequest) -> Result<Value>;
    fn decode_response(&self, value: Value) -> Result<Completion>;
    fn encode_response(&self, response: &Completion) -> Result<Value>;
    /// Encode with a host-supplied epoch timestamp; default encoding is deterministic (0).
    fn encode_response_at(&self, response: &Completion, created_at: u64) -> Result<Value> {
        crate::clock::with_created(created_at, || self.encode_response(response))
    }
    /// The timestamp is captured once, not fetched for each SSE event.
    fn stream_encoder_at(
        &self,
        model: &str,
        include_usage: bool,
        max_state_bytes: usize,
        created_at: u64,
    ) -> Box<dyn StreamEncoder> {
        crate::clock::with_created(created_at, || {
            self.stream_encoder(model, include_usage, max_state_bytes)
        })
    }
    fn stream_decoder(&self, max_state_bytes: usize) -> Box<dyn StreamDecoder>;
    fn stream_encoder(
        &self,
        model: &str,
        include_usage: bool,
        max_state_bytes: usize,
    ) -> Box<dyn StreamEncoder>;
}

/// Cheap filter for raw usage observers and borrowed builtin decoders. Keep the
/// escape check: JSON keys such as `us\u0061ge` are still valid snapshots.
pub(super) fn stream_usage_candidate(data: &[u8]) -> bool {
    static USAGE: std::sync::OnceLock<memchr::memmem::Finder<'static>> = std::sync::OnceLock::new();
    !data.is_empty()
        && data != b"[DONE]"
        && (USAGE
            .get_or_init(|| memchr::memmem::Finder::new(b"usage"))
            .find(data)
            .is_some()
            || memchr::memchr(b'\\', data).is_some())
}

pub(super) fn observe_stream_usage_ref(
    record: &mut crate::billing::BillingRecord,
    name: &str,
    protocol: Option<WireProtocol>,
    value: crate::json::Ref<'_>,
) -> Result<bool> {
    record.observe_ref(name, value)?;
    Ok(match protocol {
        Some(WireProtocol::Openai) => {
            value.get("usage").is_some()
                && value.at("choices").as_array().is_some_and(|a| a.is_empty())
        }
        Some(WireProtocol::Anthropic) => {
            value.at("type") == "message_delta" && !value.at("delta").at("stop_reason").is_null()
        }
        Some(WireProtocol::Gemini) => {
            value.get("usageMetadata").is_some()
                && value
                    .at("candidates")
                    .as_array()
                    .is_some_and(|a| a.iter().any(|c| c.get("finishReason").is_some()))
        }
        None => false,
    })
}

#[cfg(any(
    feature = "protocol-openai",
    feature = "protocol-anthropic",
    feature = "protocol-gemini"
))]
#[derive(Default)]
pub(super) struct ParsedStreamUsage {
    record: crate::billing::BillingRecord,
    update: Option<Result<bool>>,
}
#[cfg(any(
    feature = "protocol-openai",
    feature = "protocol-anthropic",
    feature = "protocol-gemini"
))]
impl ParsedStreamUsage {
    pub(super) fn observe(
        &mut self,
        observe: impl FnOnce(&mut crate::billing::BillingRecord) -> Result<bool>,
    ) {
        self.update = Some(observe(&mut self.record));
    }

    pub(super) fn take(&mut self) -> Option<(&crate::billing::BillingRecord, Result<bool>)> {
        Some((&self.record, self.update.take()?))
    }
}
