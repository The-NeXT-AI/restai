//! Host-driven request/response state machine; pull-based output ownership.
use crate::{
    Error, Result,
    billing::BillingRecord,
    protocol::{
        ProtocolAdapter, RequestMetadata, StreamDecoder, StreamEncoder,
        compatibility::{self, Conversion},
    },
    sse,
};
use bytes::Bytes;
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use super::{
    BillingSnapshot, ClientConfig, PreparedRequest, ResponseHead, SessionState, UsageSnapshot,
};

pub struct Session {
    config: ClientConfig,
    client: Arc<dyn ProtocolAdapter>,
    upstream: Arc<dyn ProtocolAdapter>,
    urls: [url::Url; 2],
    state: SessionState,
    metadata: Option<RequestMetadata>,
    decoder: Option<Box<dyn StreamDecoder>>,
    encoder: Option<Box<dyn StreamEncoder>>,
    context: crate::protocol::ResponseContext,
    framing: Option<sse::Decoder>,
    record: BillingRecord,
    buffer: Vec<u8>,
    same_protocol: bool,
    upstream_status: u16,
    input_bytes: u64,
    stream_terminated: bool,
    estimated_amount: Option<String>,
    request_id: String,
    revision: u64,
}
impl Session {
    pub fn new(config: ClientConfig) -> Result<Self> {
        let client = crate::protocol::builtin_adapter(&config.client_protocol)?;
        let upstream = crate::protocol::builtin_adapter(&config.upstream_protocol)?;
        Self::with_adapters(config, client, upstream)
    }
    /// Synchronous custom Rust adapters are supported without any builtins.
    /// Foreign-runtime/async adapters are deliberately excluded: no Tokio or VM.
    pub fn with_adapters(
        config: ClientConfig,
        client: Arc<dyn ProtocolAdapter>,
        upstream: Arc<dyn ProtocolAdapter>,
    ) -> Result<Self> {
        if client.websocket_protocol().is_some() || upstream.websocket_protocol().is_some() {
            return Err(Error::Unsupported(
                "WebSocket protocols require a native duplex transport, not chat Session".into(),
            ));
        }
        if client.operation().is_some() || upstream.operation().is_some() {
            return Err(Error::Unsupported("media/job endpoints use operation converters plus a host transport, not chat Session".into()));
        }
        if client.name() != config.client_protocol
            || upstream.name() != config.upstream_protocol
            || client.asynchronous()
            || upstream.asynchronous()
        {
            return Err(Error::Config(
                "adapter names must match; async adapters are not supported".into(),
            ));
        }
        let l = &config.limits;
        for n in [
            l.max_request_bytes,
            l.max_response_bytes,
            l.max_event_bytes,
            l.max_chunk_bytes,
            l.max_output_batch_bytes,
        ] {
            if n == 0 || n > 64 * 1024 * 1024 {
                return Err(Error::Config("byte limits must be 1..=64 MiB".into()));
            }
        }
        if l.max_stream_bytes == 0 {
            return Err(Error::Config("max_stream_bytes must be positive".into()));
        }
        if config
            .request_id
            .as_ref()
            .is_some_and(|id| id.is_empty() || id.len() > 128)
        {
            return Err(Error::Config("request_id must have 1..=128 bytes".into()));
        }
        if config
            .upstream_model
            .as_ref()
            .is_some_and(|m| m.is_empty() || m.len() > 256)
        {
            return Err(Error::Config(
                "upstream_model must have 1..=256 bytes".into(),
            ));
        }
        if !config.client_path.starts_with('/') || config.client_path.contains(['?', '#']) {
            return Err(Error::Config("invalid client_path".into()));
        }
        client.validate_client_path(&config.client_path)?;
        let url = url::Url::parse(&config.upstream_url)
            .map_err(|_| Error::Config("invalid upstream_url".into()))?;
        if (!config.allow_http && url.scheme() != "https")
            || !["http", "https"].contains(&url.scheme())
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return Err(Error::Config("upstream must be fixed HTTPS without credentials/fragment (HTTP requires allow_http)".into()));
        }
        let urls = upstream.upstream_urls(url, config.upstream_model.as_deref())?;
        if let Some(pricing) = &config.pricing {
            pricing.validate()?;
        }
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let request_id = config
            .request_id
            .clone()
            .unwrap_or_else(|| format!("client-{}", NEXT.fetch_add(1, Ordering::Relaxed)));
        let same_protocol = client.name() == upstream.name() && client.builtin_protocol().is_some();
        Ok(Self {
            config,
            client,
            upstream,
            urls,
            state: SessionState::Created,
            metadata: None,
            decoder: None,
            encoder: None,
            context: Default::default(),
            framing: None,
            record: BillingRecord::default(),
            buffer: vec![],
            same_protocol,
            upstream_status: 0,
            input_bytes: 0,
            stream_terminated: false,
            estimated_amount: None,
            request_id,
            revision: 0,
        })
    }
    pub fn state(&self) -> SessionState {
        self.state
    }
    pub fn is_complete(&self) -> bool {
        self.state.is_terminal()
    }
    pub fn config(&self) -> &ClientConfig {
        &self.config
    }
    pub fn record(&self) -> &BillingRecord {
        &self.record
    }
    pub fn billing(&self) -> BillingSnapshot {
        BillingSnapshot {
            request_id: self.request_id.clone(),
            upstream_protocol: self.config.upstream_protocol.clone(),
            state: self.state,
            usage: UsageSnapshot {
                input_tokens: self.record.input_tokens.map(|n| n.to_string()),
                output_tokens: self.record.output_tokens.map(|n| n.to_string()),
                cached_input_tokens: self.record.cached_input_tokens.map(|n| n.to_string()),
                cache_creation_input_tokens: self
                    .record
                    .cache_creation_input_tokens
                    .map(|n| n.to_string()),
                total_tokens: self
                    .record
                    .input_tokens
                    .zip(self.record.output_tokens)
                    .map(|(a, b)| (u128::from(a) + u128::from(b)).to_string()),
                estimated_amount: self.estimated_amount.clone(),
                currency: self.config.pricing.as_ref().map(|p| p.currency.clone()),
            },
            usage_observed: self.record.input_tokens.is_some()
                || self.record.output_tokens.is_some(),
            stream_terminated: self.stream_terminated,
            authoritative: false,
            revision: self.revision.to_string(),
        }
    }
    fn fail(&mut self) {
        if !self.state.is_terminal() {
            self.state = SessionState::Failed;
            self.revision += 1;
        }
        self.buffer = vec![];
        self.decoder = None;
        self.encoder = None;
        self.framing = None;
    }
    pub fn fail_response(&mut self) -> BillingSnapshot {
        self.fail();
        self.billing()
    }
    pub fn cancel(&mut self) -> BillingSnapshot {
        if !self.state.is_terminal() {
            self.state = SessionState::Cancelled;
            self.revision += 1;
        }
        self.buffer = vec![];
        self.decoder = None;
        self.encoder = None;
        self.framing = None;
        self.billing()
    }
    pub fn prepare_request(&mut self, input: &[u8]) -> Result<PreparedRequest> {
        let result = self.prepare_inner(input);
        if result.is_err() {
            self.fail();
        }
        result
    }
    fn compatible(&self) -> bool {
        !self.config.strict_protocol_conversion
            && self.client.builtin_protocol().is_some()
            && self.upstream.builtin_protocol().is_some()
            && Conversion::supports(self.client.name(), self.upstream.name())
    }

    fn prepare_inner(&mut self, input: &[u8]) -> Result<PreparedRequest> {
        if self.state != SessionState::Created {
            return Err(Error::Invalid("request already prepared or closed".into()));
        }
        if input.len() > self.config.limits.max_request_bytes {
            return Err(Error::Limit("request bytes"));
        }
        let path = self.client.path_metadata(&self.config.client_path)?;
        let (metadata, output) = if self.same_protocol {
            let input = Bytes::copy_from_slice(input);
            let native = self
                .client
                .passthrough_metadata(&input, &self.config.client_path)?;
            if native.is_some() && self.config.upstream_model.is_some() {
                return Err(Error::Invalid(
                    "native agent requests cannot use an upstream_model alias".into(),
                ));
            }
            let raw = crate::json::raw::scan(
                &input,
                native.as_ref().or(path.as_ref()).map(|p| p.model.as_str()),
            )?;
            let metadata = RequestMetadata {
                model: raw.model.to_string(),
                stream: path.as_ref().map_or(raw.stream, |p| p.stream),
                include_usage: raw.include_usage,
            };
            let model_json = self
                .config
                .upstream_model
                .as_ref()
                .map(crate::json::to_vec)
                .transpose()?
                .map(Bytes::from);
            let chain = crate::json::raw::rewrite_cached(
                input.clone(),
                &raw,
                if path.is_some() {
                    None
                } else {
                    self.config
                        .upstream_model
                        .as_deref()
                        .zip(model_json.as_ref())
                },
                if path.is_some() {
                    None
                } else {
                    self.config.stream
                },
                self.config.limits.max_request_bytes,
            )?;
            let output = chain.into_iter().flatten().collect::<Vec<_>>();
            (metadata, output)
        } else {
            let mut buffer = input.to_vec();
            let mut conversion = Conversion::default();
            let (metadata, mut request) = if self.compatible() {
                let mut value: serde_json::Value = crate::json::from_mut_slice(&mut buffer)?;
                let metadata = self
                    .client
                    .request_metadata(&value, &self.config.client_path)?;
                if path.is_some() {
                    value["model"] = serde_json::json!(metadata.model);
                    value["stream"] = serde_json::json!(metadata.stream);
                }
                conversion = Conversion::prepare(
                    self.client.name(),
                    Some(self.upstream.name()),
                    &mut value,
                )?;
                (metadata, self.client.decode_request(value)?)
            } else {
                self.client
                    .decode_request_buffer(&mut buffer, &self.config.client_path)?
            };
            request.stream = self.config.stream.unwrap_or(metadata.stream);
            if let Some(model) = &self.config.upstream_model {
                request.model = model.clone();
            }
            if self.compatible() {
                Conversion::adapt_request(self.upstream.name(), &mut request, false);
            }
            self.context = crate::protocol::ResponseContext::new(self.client.name(), &request);
            let output =
                crate::json::to_vec(&conversion.finish(self.upstream.encode_request(&request)?)?)?;
            (metadata, output)
        };
        if metadata.model.is_empty() || metadata.model.len() > 256 {
            return Err(Error::Invalid("model must have 1..=256 bytes".into()));
        }
        if output.len() > self.config.limits.max_request_bytes {
            return Err(Error::Limit("converted request bytes"));
        }
        let stream = self.config.stream.unwrap_or(metadata.stream);
        let mut headers = BTreeMap::from([
            ("content-type".into(), "application/json".into()),
            (
                "accept".into(),
                if stream {
                    "text/event-stream"
                } else {
                    "application/json"
                }
                .into(),
            ),
        ]);
        for (key, value) in self.upstream.upstream_headers(None)?.iter() {
            let value = value
                .to_str()
                .map_err(|_| Error::Config("protocol header must be UTF-8".into()))?;
            headers.insert(key.to_string(), value.to_owned());
        }
        if stream {
            self.framing = Some(sse::Decoder::new(self.config.limits.max_event_bytes));
            if !self.same_protocol {
                let decoder = self
                    .upstream
                    .stream_decoder(self.config.limits.max_event_bytes);
                self.decoder = Some(if self.compatible() {
                    compatibility::decoder(decoder, self.upstream.name())
                } else {
                    decoder
                });
                self.encoder = Some(crate::clock::with_created(self.config.created_at, || {
                    let mut encoder = self.client.stream_encoder(
                        &metadata.model,
                        metadata.include_usage,
                        self.config.limits.max_event_bytes,
                    );
                    encoder.set_response_context(self.context.clone());
                    encoder
                }));
            }
        }
        let body =
            String::from_utf8(output).map_err(|_| Error::Invalid("request is not UTF-8".into()))?;
        let plan = PreparedRequest {
            method: "POST".into(),
            url: self.urls[usize::from(stream)].to_string(),
            headers,
            body,
            stream,
        };
        self.metadata = Some(metadata);
        self.state = SessionState::Prepared;
        self.revision += 1;
        Ok(plan)
    }
    pub fn start_response(&mut self, status: u16, content_type: &str) -> Result<ResponseHead> {
        let result = self.start_inner(status, content_type);
        if result.is_err() {
            self.fail();
        }
        result
    }
    fn start_inner(&mut self, status: u16, content_type: &str) -> Result<ResponseHead> {
        if self.state != SessionState::Prepared || !(100..=599).contains(&status) {
            return Err(Error::Invalid(
                "response headers out of order or invalid status".into(),
            ));
        }
        self.upstream_status = status;
        let success = (200..300).contains(&status);
        let stream = success
            && self
                .config
                .stream
                .unwrap_or(self.metadata.as_ref().expect("prepared").stream);
        if stream
            && !content_type
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case("text/event-stream")
        {
            return Err(Error::Protocol(
                "expected upstream text/event-stream".into(),
            ));
        }
        self.state = SessionState::Receiving;
        self.revision += 1;
        Ok(ResponseHead {
            status: if success {
                200
            } else if status >= 400 {
                status
            } else {
                502
            },
            stream,
            headers: BTreeMap::from([
                (
                    "content-type".into(),
                    if stream {
                        "text/event-stream; charset=utf-8"
                    } else {
                        "application/json"
                    }
                    .into(),
                ),
                ("cache-control".into(), "no-cache, no-transform".into()),
            ]),
        })
    }
    pub fn push_response(&mut self, input: &[u8]) -> Result<Vec<u8>> {
        let result = self.push_inner(input);
        if result.is_err() {
            self.fail();
        }
        result
    }
    fn observe(&mut self, data: &[u8]) -> Result<()> {
        let previous = self.record.clone();
        self.record.observe(&self.config.upstream_protocol, data)?;
        if self.record != previous {
            self.revision += 1;
        }
        Ok(())
    }
    fn update_estimate(&mut self) -> Result<()> {
        if let Some(pricing) = &self.config.pricing {
            self.estimated_amount = pricing.estimate(&self.record)?;
        }
        Ok(())
    }
    fn append_events(&self, events: Vec<sse::Event>, output: &mut Vec<u8>) -> Result<()> {
        if events.len() > 1024 {
            return Err(Error::Limit("output event batch"));
        }
        for event in events {
            let size = event.encoded_len()?;
            if size > self.config.limits.max_event_bytes
                || output.len().saturating_add(size) > self.config.limits.max_output_batch_bytes
            {
                return Err(Error::Limit("converted SSE batch bytes"));
            }
            for segment in event.encode()? {
                output.extend_from_slice(&segment);
            }
        }
        Ok(())
    }
    fn push_inner(&mut self, input: &[u8]) -> Result<Vec<u8>> {
        if self.state != SessionState::Receiving {
            return Err(Error::Invalid(
                "response data out of order or session closed".into(),
            ));
        }
        if input.len() > self.config.limits.max_chunk_bytes {
            return Err(Error::Limit("input chunk bytes"));
        }
        self.input_bytes = self
            .input_bytes
            .checked_add(input.len() as u64)
            .ok_or(Error::Limit("stream bytes"))?;
        let streaming = self
            .config
            .stream
            .unwrap_or(self.metadata.as_ref().expect("prepared").stream)
            && (200..300).contains(&self.upstream_status);
        if !streaming {
            if self.buffer.len().saturating_add(input.len()) > self.config.limits.max_response_bytes
            {
                return Err(Error::UpstreamLimit("response bytes"));
            }
            self.buffer.extend_from_slice(input);
            return Ok(vec![]);
        }
        if self.input_bytes > self.config.limits.max_stream_bytes {
            return Err(Error::UpstreamLimit("stream bytes"));
        }
        if self.same_protocol && input.len() > self.config.limits.max_output_batch_bytes {
            return Err(Error::Limit("passthrough SSE batch bytes"));
        }
        let mut output = Vec::new();
        for fragment in input.chunks(64 * 1024) {
            let events = self
                .framing
                .as_mut()
                .expect("stream framing")
                .push(fragment)?;
            for event in events {
                self.observe(&event.data)?;
                if self.same_protocol {
                    let done = match self.config.upstream_protocol.as_str() {
                        "openai" => event.data == b"[DONE]"[..],
                        "openai-responses" if event.data.is_empty() => false,
                        "openai-responses" => crate::json::with_slice(&event.data, |v| {
                            let kind = v.at("type").as_str();
                            if matches!(kind, Some("error" | "response.failed")) {
                                return Err(Error::Protocol("Responses upstream failed".into()));
                            }
                            if matches!(kind, Some("response.completed" | "response.incomplete")) {
                                if event.event.as_deref().is_some_and(|e| Some(e) != kind)
                                    || v.at("response").at("status").as_str()
                                        != kind.and_then(|k| k.strip_prefix("response."))
                                {
                                    return Err(Error::Protocol(
                                        "Responses terminal mismatch".into(),
                                    ));
                                }
                                return Ok(true);
                            }
                            Ok(false)
                        })?,
                        #[cfg(feature = "protocol-gemini")]
                        "gemini-interactions" => {
                            crate::protocol::interactions::stream_terminal(&event)?
                        }
                        "anthropic" => {
                            event.event.as_deref() == Some("message_stop")
                                || event.data == b"{\"type\":\"message_stop\"}"[..]
                        }
                        _ => false,
                    };
                    self.stream_terminated |= done;
                } else {
                    let mut converted = Vec::new();
                    self.decoder
                        .as_mut()
                        .expect("stream decoder")
                        .transcode_into(
                            event,
                            self.encoder.as_mut().expect("stream encoder").as_mut(),
                            &mut converted,
                        )?;
                    self.append_events(converted, &mut output)?;
                }
            }
        }
        self.update_estimate()?;
        let done = self.decoder.as_ref().is_some_and(|d| d.is_complete())
            || self.same_protocol && self.stream_terminated;
        if done {
            self.stream_terminated = true;
            self.state = SessionState::Completed;
            self.revision += 1;
            self.decoder = None;
            self.encoder = None;
            self.framing = None;
        }
        if self.same_protocol {
            Ok(input.to_vec())
        } else {
            Ok(output)
        }
    }
    pub fn finish(&mut self) -> Result<Vec<u8>> {
        if self.state == SessionState::Completed {
            return Ok(vec![]);
        }
        let result = self.finish_inner();
        if result.is_err() {
            self.fail();
        }
        result
    }
    fn finish_inner(&mut self) -> Result<Vec<u8>> {
        if self.state != SessionState::Receiving {
            return Err(Error::Invalid("response EOF out of order".into()));
        }
        if !(200..300).contains(&self.upstream_status) {
            self.buffer = vec![];
            let status = http::StatusCode::from_u16(if self.upstream_status >= 400 {
                self.upstream_status
            } else {
                502
            })
            .map_err(|_| Error::Protocol("invalid upstream status".into()))?;
            let body = self.client.error_body(status, "upstream rejected request");
            self.state = SessionState::Failed;
            self.revision += 1;
            return crate::json::to_vec(&body);
        }
        let stream = self
            .config
            .stream
            .unwrap_or(self.metadata.as_ref().expect("prepared").stream);
        let output = if stream {
            self.framing.as_mut().expect("stream framing").finish()?;
            if self.same_protocol
                && matches!(
                    self.config.upstream_protocol.as_str(),
                    "openai-responses" | "gemini-interactions"
                )
                && !self.stream_terminated
            {
                return Err(Error::Protocol("truncated provider stream".into()));
            }
            let mut output = Vec::new();
            if !self.same_protocol {
                let deltas = self.decoder.as_mut().expect("stream decoder").finish()?;
                let mut events = Vec::new();
                for delta in deltas {
                    events.extend(
                        self.encoder
                            .as_mut()
                            .expect("stream encoder")
                            .encode(delta)?,
                    );
                }
                self.append_events(events, &mut output)?;
                self.stream_terminated = true;
            }
            output
        } else {
            let mut buffer = std::mem::take(&mut self.buffer);
            self.observe(&buffer)?;
            if self.same_protocol {
                // Validate opaque JSON, without interpreting unsupported provider fields.
                crate::json::with_slice(&buffer, |_| Ok(()))?;
                buffer
            } else {
                let mut response = if self.compatible() {
                    let mut value = crate::json::from_mut_slice(&mut buffer)?;
                    compatibility::provider_response(self.upstream.name(), &mut value);
                    self.upstream.decode_response(value)?
                } else {
                    self.upstream.decode_response_buffer(&mut buffer)?
                };
                response.model = self.metadata.as_ref().expect("prepared").model.clone();
                crate::clock::with_created(self.config.created_at, || {
                    let mut value = self.client.encode_response(&response)?;
                    self.context.apply(&mut value);
                    crate::json::to_vec(&value)
                })?
            }
        };
        if output.len() > self.config.limits.max_response_bytes && !stream {
            return Err(Error::UpstreamLimit("converted response bytes"));
        }
        self.update_estimate()?;
        self.state = SessionState::Completed;
        self.revision += 1;
        self.decoder = None;
        self.encoder = None;
        self.framing = None;
        Ok(output)
    }
    /// Shared JSON command protocol for C/JNI/Swift/Go/.NET bindings. PUSH/FINISH
    /// data is a byte array; counters and estimated amounts are decimal strings.
    pub fn command(&mut self, operation: u32, input: &[u8]) -> Result<serde_json::Value> {
        match operation {
            1 => Ok(serde_json::to_value(self.prepare_request(input)?)?),
            2 => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Head {
                    status: u16,
                    content_type: String,
                }
                let head: Head = crate::json::from_slice(input)?;
                Ok(serde_json::to_value(
                    self.start_response(head.status, &head.content_type)?,
                )?)
            }
            3 => {
                let data = self.push_response(input)?;
                Ok(serde_json::json!({"data":data,"billing":self.billing()}))
            }
            4 => {
                let data = self.finish()?;
                Ok(serde_json::json!({"data":data,"billing":self.billing()}))
            }
            5 => Ok(serde_json::to_value(self.cancel())?),
            6 => Ok(serde_json::to_value(self.billing())?),
            7 => Ok(serde_json::to_value(self.fail_response())?),
            _ => Err(Error::Invalid("unknown client command".into())),
        }
    }
}
