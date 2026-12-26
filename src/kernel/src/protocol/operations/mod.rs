//! Endpoint operations separate model semantics from transport/body framing.
//! Fixed configured destinations only; provider-owned jobs are never replayed.
#[cfg(feature = "protocol-cloudflare")]
pub mod clairic;
mod compatibility;
pub use compatibility::adapt_options;
mod convert;
mod dashscope_retrieval;
mod embeddings;
mod image_options;
mod image_task;
pub mod multipart;
#[cfg(feature = "protocol-openai")]
pub mod retrieval_usage;
mod speech_options;
pub mod speech_ws;
#[cfg(feature = "protocol-typesafe")]
pub mod typesafe;
mod web_tools;
use super::{Completion, GenerateRequest, ProtocolAdapter, StreamDecoder, StreamEncoder};
use crate::{Error, Result};
pub use convert::{convert_json_request, convert_json_response, speech_bytes};
use serde::{Deserialize, Serialize};
use serde_json::Value;
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
    AudioUpload,
    ImageGenerate,
    ImageEdit,
    Speech,
    Transcription,
    Translation,
    VideoCreate,
    VideoGet,
    VideoList,
    VideoDelete,
    VideoContent,
    VideoRemix,
    RealtimeCall,
    ResponseCompact,
    ResponseGet,
    ResponseDelete,
    ResponseCancel,
    ResponseInputItems,
    InteractionGet,
    InteractionDelete,
    InteractionCancel,
    InteractionAuthToken,
    Embeddings,
    Completion,
    Moderation,
    WebSearch,
    WebFetch,
    ImageTask,
    Converse,
    VertexGenerate,
    Rerank,
    SystemOne,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    S3,
    Openai,
    Gemini,
    Interactions,
    Imagen,
    Veo,
    Cohere,
    Typesafe,
    Dashscope,
    Cloudflare,
    Bedrock,
    Vertex,
}
#[derive(Debug, Clone, Copy)]
pub struct Spec {
    pub name: &'static str,
    pub operation: Operation,
    pub format: Format,
}
impl Spec {
    /// HTTP operation implemented by an explicit, task-oriented WS backend.
    pub fn speech_websocket(self) -> Option<speech_ws::Backend> {
        match (self.name, self.operation, self.format) {
            ("dashscope-asr-ws", Operation::Transcription, Format::Dashscope) => {
                Some(speech_ws::Backend::Paraformer)
            }
            ("dashscope-tts-ws", Operation::Speech, Format::Dashscope) => {
                Some(speech_ws::Backend::Cosyvoice)
            }
            _ => None,
        }
    }
    pub const fn method(self) -> &'static str {
        match self.operation {
            Operation::VideoGet
            | Operation::VideoList
            | Operation::VideoContent
            | Operation::ResponseGet
            | Operation::ResponseInputItems
            | Operation::InteractionGet => "GET",
            Operation::VideoDelete | Operation::ResponseDelete | Operation::InteractionDelete => {
                "DELETE"
            }
            _ => "POST",
        }
    }
    pub fn allows_method(self, method: &str) -> bool {
        method == self.method()
            || (self.format == Format::Interactions
                && self.operation == Operation::InteractionGet
                && method == "DELETE")
            || (self.format == Format::Openai
                && match self.operation {
                    Operation::VideoCreate => method == "GET",
                    Operation::VideoGet | Operation::ResponseGet => method == "DELETE",
                    _ => false,
                })
    }
    pub fn allow(self) -> &'static str {
        if self.format == Format::Interactions && self.operation == Operation::InteractionGet {
            return "GET, DELETE";
        }
        if self.format == Format::Openai {
            match self.operation {
                Operation::VideoCreate => "POST, GET",
                Operation::VideoGet | Operation::ResponseGet => "GET, DELETE",
                _ => self.method(),
            }
        } else {
            self.method()
        }
    }
    pub const fn model_in_body(self) -> bool {
        (matches!(
            self.format,
            Format::Openai | Format::Cohere | Format::Typesafe | Format::Cloudflare
        ) || matches!(
            (self.format, self.operation),
            (Format::Dashscope, Operation::Embeddings | Operation::Rerank)
        )) && !self.resource()
            && !matches!(
                self.operation,
                Operation::VideoList
                    | Operation::RealtimeCall
                    | Operation::WebSearch
                    | Operation::WebFetch
                    | Operation::ImageTask
            )
    }
    /// Usage observable from a successful JSON operation, not a prepaid bound.
    pub const fn observes_json_usage(self) -> bool {
        match (self.format, self.operation) {
            (Format::Typesafe, Operation::SystemOne) => cfg!(feature = "protocol-typesafe"),
            (Format::Cloudflare, Operation::SystemOne) => cfg!(feature = "protocol-cloudflare"),
            (Format::Openai | Format::Cohere | Format::Dashscope, Operation::Embeddings) => {
                cfg!(feature = "protocol-openai")
            }
            _ => false,
        }
    }
    /// These observers report input-only token charges; generated tokens, if any, are informational.
    pub const fn input_only_pricing(self) -> bool {
        matches!(
            (self.format, self.operation),
            (Format::Cloudflare, Operation::SystemOne) | (_, Operation::Embeddings)
        )
    }
    pub const fn upload(self) -> bool {
        matches!(
            self.operation,
            Operation::ImageEdit
                | Operation::RealtimeCall
                | Operation::Transcription
                | Operation::Translation
                | Operation::VideoCreate
                | Operation::VideoRemix
        ) || (matches!(self.operation, Operation::SystemOne)
            && matches!(self.format, Format::Typesafe))
    }
    pub const fn resource(self) -> bool {
        matches!(
            self.operation,
            Operation::VideoGet
                | Operation::VideoContent
                | Operation::VideoDelete
                | Operation::VideoRemix
                | Operation::ResponseGet
                | Operation::ResponseDelete
                | Operation::ResponseCancel
                | Operation::ResponseInputItems
                | Operation::InteractionGet
                | Operation::InteractionDelete
                | Operation::InteractionCancel
                | Operation::InteractionAuthToken
        )
    }
    /// A host transport bridge, deliberately separate from JSON conversion.
    pub fn can_bridge_speech(self, target: Self) -> bool {
        matches!(
            (self.name, target.name),
            ("openai-transcriptions", "dashscope-asr-ws")
                | ("openai-speech" | "gemini-speech", "dashscope-tts-ws")
        ) && self.operation == target.operation
            && matches!(self.format, Format::Openai | Format::Gemini)
            && target.format == Format::Dashscope
            && target.speech_websocket().is_some()
    }
    pub fn can_convert(self, target: Self) -> bool {
        if self.operation == Operation::ImageTask || target.operation == Operation::ImageTask {
            return self.operation == target.operation
                && self.name == target.name
                && self.format == target.format;
        }
        if matches!(
            (self.name, target.name),
            ("openai-image-edits", "gemini-images") | ("gemini-images", "openai-image-edits")
        ) {
            return true;
        }
        self.operation == target.operation
            && (self.format == target.format
                || match self.operation {
                    Operation::ImageGenerate => matches!(
                        (self.format, target.format),
                        (Format::Openai, Format::Gemini | Format::Imagen)
                            | (Format::Gemini | Format::Imagen, Format::Openai)
                            | (Format::Gemini, Format::Imagen)
                            | (Format::Imagen, Format::Gemini)
                    ),
                    Operation::Speech => matches!(
                        (self.format, target.format),
                        (Format::Openai, Format::Gemini) | (Format::Gemini, Format::Openai)
                    ),
                    Operation::Embeddings => {
                        self.format == Format::Openai
                            && matches!(target.format, Format::Cohere | Format::Dashscope)
                    }
                    Operation::Rerank => {
                        self.format == Format::Cohere && target.format == Format::Dashscope
                    }
                    _ => false,
                })
    }
}
pub fn specs() -> Vec<Spec> {
    let mut out = Vec::new();
    if cfg!(feature = "protocol-cloudflare") {
        out.push(Spec {
            name: "cloudflare-clairic",
            operation: Operation::SystemOne,
            format: Format::Cloudflare,
        });
    }
    if cfg!(feature = "protocol-typesafe") {
        out.push(Spec {
            name: "typesafe-systemone",
            operation: Operation::SystemOne,
            format: Format::Typesafe,
        });
    }
    if cfg!(feature = "protocol-anthropic") {
        out.push(Spec {
            name: "bedrock-converse",
            operation: Operation::Converse,
            format: Format::Bedrock,
        });
    }
    if cfg!(feature = "protocol-openai") {
        for (name, operation) in [
            ("openai-completions", Operation::Completion),
            ("openai-moderations", Operation::Moderation),
            ("deepseek-search", Operation::WebSearch),
            ("deepseek-fetch", Operation::WebFetch),
            ("mj-imagine", Operation::ImageTask),
            ("mj-blend", Operation::ImageTask),
            ("mj-describe", Operation::ImageTask),
            ("mj-shorten", Operation::ImageTask),
            ("mj-edit", Operation::ImageTask),
            ("mj-retexture", Operation::ImageTask),
            ("mj-action", Operation::ImageTask),
            ("mj-modal", Operation::ImageTask),
            ("mj-video", Operation::ImageTask),
            ("mj-tasks", Operation::ImageTask),
            ("openai-images", Operation::ImageGenerate),
            ("openai-image-edits", Operation::ImageEdit),
            ("openai-speech", Operation::Speech),
            ("openai-transcriptions", Operation::Transcription),
            ("openai-translations", Operation::Translation),
            ("openai-videos", Operation::VideoCreate),
            ("openai-video-get", Operation::VideoGet),
            ("openai-video-list", Operation::VideoList),
            ("openai-video-delete", Operation::VideoDelete),
            ("openai-video-content", Operation::VideoContent),
            ("openai-video-remix", Operation::VideoRemix),
            ("openai-realtime-calls", Operation::RealtimeCall),
            ("openai-response-compact", Operation::ResponseCompact),
            ("openai-response-get", Operation::ResponseGet),
            ("openai-response-delete", Operation::ResponseDelete),
            ("openai-response-cancel", Operation::ResponseCancel),
            ("openai-response-input-items", Operation::ResponseInputItems),
            ("openai-embeddings", Operation::Embeddings),
        ] {
            out.push(Spec {
                name,
                operation,
                format: Format::Openai,
            });
        }
        for (name, operation) in [
            ("dashscope-asr-ws", Operation::Transcription),
            ("dashscope-tts-ws", Operation::Speech),
            ("dashscope-embeddings", Operation::Embeddings),
            ("dashscope-rerank", Operation::Rerank),
        ] {
            out.push(Spec {
                name,
                operation,
                format: Format::Dashscope,
            });
        }
        out.push(Spec {
            name: "s3-audio-upload",
            operation: Operation::AudioUpload,
            format: Format::S3,
        });
        out.push(Spec {
            name: "cohere-embeddings",
            operation: Operation::Embeddings,
            format: Format::Cohere,
        });
        out.push(Spec {
            name: "cohere-rerank",
            operation: Operation::Rerank,
            format: Format::Cohere,
        });
    }
    if cfg!(feature = "protocol-gemini") {
        for (name, operation, format) in [
            (
                "gemini-interaction-auth-tokens",
                Operation::InteractionAuthToken,
                Format::Interactions,
            ),
            (
                "gemini-interaction-get",
                Operation::InteractionGet,
                Format::Interactions,
            ),
            (
                "gemini-interaction-delete",
                Operation::InteractionDelete,
                Format::Interactions,
            ),
            (
                "gemini-interaction-cancel",
                Operation::InteractionCancel,
                Format::Interactions,
            ),
            ("vertex-generate", Operation::VertexGenerate, Format::Vertex),
            ("gemini-images", Operation::ImageGenerate, Format::Gemini),
            ("imagen-images", Operation::ImageGenerate, Format::Imagen),
            ("gemini-speech", Operation::Speech, Format::Gemini),
            ("veo-videos", Operation::VideoCreate, Format::Veo),
            ("veo-video-get", Operation::VideoGet, Format::Veo),
        ] {
            out.push(Spec {
                name,
                operation,
                format,
            });
        }
    }
    out
}
pub fn adapter(name: &str) -> Option<std::sync::Arc<dyn ProtocolAdapter>> {
    specs()
        .into_iter()
        .find(|s| s.name == name)
        .map(|s| std::sync::Arc::new(Adapter(s)) as _)
}
#[derive(Debug, Clone, Copy)]
struct Adapter(Spec);
fn unsupported() -> Error {
    Error::Unsupported("endpoint operation requires a host transport, not a chat Session".into())
}
struct NoStream;
impl StreamDecoder for NoStream {
    fn decode(&mut self, _: crate::sse::Event) -> Result<Vec<super::Delta>> {
        Err(unsupported())
    }
    fn finish(&mut self) -> Result<Vec<super::Delta>> {
        Err(unsupported())
    }
}
impl StreamEncoder for NoStream {
    fn encode(&mut self, _: super::Delta) -> Result<Vec<crate::sse::Event>> {
        Err(unsupported())
    }
}
impl ProtocolAdapter for Adapter {
    fn name(&self) -> &str {
        self.0.name
    }
    fn operation(&self) -> Option<Spec> {
        Some(self.0)
    }
    fn validate_client_path(&self, _: &str) -> Result<()> {
        Ok(())
    }
    fn metering_capabilities(&self) -> super::MeteringCapabilities {
        super::MeteringCapabilities {
            // Supplier token observation is not a prepaid or bounded TPM proof.
            bounded_text_tools: false,
            trusted_usage: self.0.observes_json_usage(),
        }
    }
    fn error_body(&self, _: http::StatusCode, message: &str) -> Value {
        match self.0.format {
            Format::Typesafe => serde_json::json!({"detail": message}),
            Format::Cloudflare => serde_json::json!({
                "success": false, "result": null, "errors": [{"message": message}], "messages": []
            }),
            _ => serde_json::json!({"error":{"type":"gateway_error","message":message}}),
        }
    }
    fn decode_request(&self, _: Value) -> Result<GenerateRequest> {
        Err(unsupported())
    }
    fn encode_request(&self, _: &GenerateRequest) -> Result<Value> {
        Err(unsupported())
    }
    fn decode_response(&self, _: Value) -> Result<Completion> {
        Err(unsupported())
    }
    fn encode_response(&self, _: &Completion) -> Result<Value> {
        Err(unsupported())
    }
    fn stream_decoder(&self, _: usize) -> Box<dyn StreamDecoder> {
        Box::new(NoStream)
    }
    fn stream_encoder(&self, _: &str, _: bool, _: usize) -> Box<dyn StreamEncoder> {
        Box::new(NoStream)
    }
    fn upstream_urls(&self, url: url::Url, model: Option<&str>) -> Result<[url::Url; 2]> {
        // These endpoints were retired only on the official APIs. Compatible
        // providers and Vertex deployments retain their own lifecycle.
        if matches!(self.0.format, Format::Vertex | Format::Bedrock) {
            let suffix = if self.0.format == Format::Vertex {
                ":generateContent"
            } else {
                "/converse"
            };
            if !url.path().ends_with(suffix) || url.query().is_some() {
                return Err(Error::Config(format!(
                    "{} requires a fixed model endpoint ending in {suffix}",
                    self.0.name
                )));
            }
        }
        match (url.host_str(), self.0.format, self.0.operation) {
            (Some("api.openai.com"), Format::Openai,Operation::Completion) =>
                return Err(Error::Config("use a provider serving the legacy completion endpoint".into())),
            (Some("api.openai.com"), Format::Openai, Operation::VideoCreate | Operation::VideoGet
                | Operation::VideoList | Operation::VideoContent | Operation::VideoDelete | Operation::VideoRemix) =>
                return Err(Error::Config("the official OpenAI Videos API has been retired".into())),
            (Some("generativelanguage.googleapis.com"), Format::Imagen | Format::Veo, _) =>
                return Err(Error::Config("retired Gemini media API; use GenerateContent for images or Interactions for video".into())),
            _ => {}
        }
        if self.0.format == Format::Cloudflare {
            let model = model.unwrap_or_default();
            let selector = model.strip_prefix("@cf/cloudflare/").unwrap_or(model);
            if !matches!(selector, "clairic" | "clairic-flash") {
                return Err(Error::Config(
                    "Clairic upstream_model must select clairic or clairic-flash".into(),
                ));
            }
            if let Some((_, endpoint)) = url.path().rsplit_once("/ai/run/@cf/cloudflare/")
                && endpoint != selector
            {
                return Err(Error::Config(
                    "Clairic endpoint and upstream_model must select the same model".into(),
                ));
            }
        }
        Ok([url.clone(), url])
    }
    fn upstream_headers(&self, key: Option<&str>) -> Result<http::HeaderMap> {
        let mut headers = http::HeaderMap::new();
        if let Some(key) = key {
            let (name, value) = match self.0.format {
                Format::Gemini | Format::Interactions | Format::Imagen | Format::Veo => {
                    ("x-goog-api-key", key.into())
                }
                _ => ("authorization", format!("Bearer {key}")),
            };
            let mut value = http::HeaderValue::from_str(&value)
                .map_err(|_| Error::Config("invalid operation credential".into()))?;
            value.set_sensitive(true);
            headers.insert(name, value);
        }
        Ok(headers)
    }
}
/// Validate configured templates up front, before a resource is ever created.
pub fn validate_template(path: &str, resource: bool) -> Result<()> {
    let count = path.matches("{id}").count();
    if !resource {
        if path.contains(['{', '}']) {
            return Err(Error::Config(
                "non-resource path contains a template".into(),
            ));
        }
        return Ok(());
    }
    let Some((prefix, suffix)) = path.split_once("{id}") else {
        return Err(Error::Config("resource path needs one {id} segment".into()));
    };
    if count != 1
        || !prefix.ends_with('/')
        || !(suffix.is_empty() || suffix.starts_with('/'))
        || prefix.contains(['{', '}'])
        || suffix.contains(['{', '}'])
    {
        return Err(Error::Config(
            "resource template must contain exactly one complete {id} segment".into(),
        ));
    }
    Ok(())
}
/// Exact or one safe resource-id segment. Never accepts an arbitrary URL or path.
pub fn resource_id<'a>(template: &str, path: &'a str) -> Option<Option<&'a str>> {
    let Some((prefix, suffix)) = template.split_once("{id}") else {
        return (template == path).then_some(None);
    };
    let id = path.strip_prefix(prefix)?.strip_suffix(suffix)?;
    (!id.is_empty()
        && id.len() <= 256
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')))
    .then_some(Some(id))
}
pub fn bind_resource(mut url: url::Url, id: Option<&str>) -> Result<url::Url> {
    if let Some(id) = id {
        if id.is_empty()
            || id.len() > 256
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            return Err(Error::Invalid("invalid resource id".into()));
        }
        let path = url.path();
        if !path.contains("{id}") && !path.contains("%7Bid%7D") {
            return Err(Error::Config(
                "resource upstream needs {id} path placeholder".into(),
            ));
        }
        let path = path.replace("{id}", id).replace("%7Bid%7D", id);
        url.set_path(&path);
    }
    Ok(url)
}

/// Forward only bounded non-credential API query parameters for a fixed operation.
pub fn bind_query(mut url: url::Url, operation: Operation, query: &str) -> Result<url::Url> {
    if query.len() > 4096 {
        return Err(Error::Limit("operation query"));
    }
    let allowed: &[&str] = match operation {
        Operation::VideoList => &["after", "limit", "order"],
        Operation::VideoContent => &["variant"],
        Operation::ResponseGet => &[
            "include",
            "include[]",
            "stream",
            "starting_after",
            "include_obfuscation",
        ],
        Operation::InteractionGet => &["stream", "last_event_id"],
        Operation::ResponseInputItems => {
            &["after", "before", "limit", "order", "include", "include[]"]
        }
        _ => &[],
    };
    let mut seen = 0;
    let mut stream = None;
    let mut cursor = false;
    for (name, value) in url::form_urlencoded::parse(query.as_bytes()) {
        seen += 1;
        if seen > 32 || !allowed.contains(&name.as_ref()) || value.len() > 512 {
            return Err(Error::Invalid("unsupported operation query".into()));
        }
        if name == "stream"
            && (!matches!(value.as_ref(), "true" | "false")
                || stream.replace(value == "true").is_some())
        {
            return Err(Error::Invalid("invalid or duplicate stream query".into()));
        }
        if name == "last_event_id" {
            if cursor || value.is_empty() || value.chars().any(char::is_control) {
                return Err(Error::Invalid("invalid last_event_id".into()));
            }
            cursor = true;
        }
        if name == "limit"
            && value
                .parse::<u32>()
                .ok()
                .is_none_or(|n| !(1..=100).contains(&n))
        {
            return Err(Error::Invalid("invalid page limit".into()));
        }
        let key = if operation == Operation::ResponseInputItems && name == "include" {
            "include[]"
        } else {
            name.as_ref()
        };
        url.query_pairs_mut().append_pair(key, &value);
    }
    if cursor && stream != Some(true) {
        return Err(Error::Invalid("last_event_id requires stream=true".into()));
    }
    Ok(url)
}

/// Veo operation names, not arbitrary path parameters. All other APIs retain single-segment IDs.
pub fn veo_resource_id<'a>(template: &str, path: &'a str) -> Option<Option<&'a str>> {
    let (prefix, suffix) = template.split_once("{id}")?;
    let resource = path.strip_prefix(prefix)?.strip_suffix(suffix)?;
    safe_veo_resource(resource).then_some(Some(resource))
}
fn safe_veo_resource(resource: &str) -> bool {
    let parts: Vec<_> = resource.split('/').collect();
    let segment = |s: &str| {
        !s.is_empty()
            && s.len() <= 256
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
            && s != "."
            && s != ".."
    };
    match parts.as_slice() {
        ["models", model, "operations", id] => segment(model) && segment(id) && !id.contains('.'),
        ["operations", id] => segment(id) && !id.contains('.'),
        _ => false,
    }
}
pub fn bind_veo_resource(mut url: url::Url, resource: Option<&str>) -> Result<url::Url> {
    let resource = resource
        .filter(|r| safe_veo_resource(r))
        .ok_or_else(|| Error::Invalid("invalid Veo operation".into()))?;
    if !url.path().contains("{id}") && !url.path().contains("%7Bid%7D") {
        return Err(Error::Invalid("Veo operation placeholder missing".into()));
    }
    url.set_path(
        &url.path()
            .replace("{id}", resource)
            .replace("%7Bid%7D", resource),
    );
    Ok(url)
}
