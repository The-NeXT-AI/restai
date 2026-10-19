//! Endpoint operations separate model semantics from transport/body framing.
//! Fixed configured destinations only; provider-owned jobs are never replayed.
mod convert;
pub mod multipart;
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
    ResponseGet,
    ResponseDelete,
    ResponseCancel,
    ResponseInputItems,
    InteractionGet,
    InteractionDelete,
    InteractionCancel,
    Embeddings,
    Rerank,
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
}
#[derive(Debug, Clone, Copy)]
pub struct Spec {
    pub name: &'static str,
    pub operation: Operation,
    pub format: Format,
}
impl Spec {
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
        matches!(self.format, Format::Openai | Format::Cohere)
            && !self.resource()
            && !matches!(self.operation, Operation::VideoList)
    }
    pub const fn upload(self) -> bool {
        matches!(
            self.operation,
            Operation::ImageEdit
                | Operation::Transcription
                | Operation::Translation
                | Operation::VideoCreate
                | Operation::VideoRemix
        )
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
        )
    }
    pub fn can_convert(self, target: Self) -> bool {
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
                        self.format == Format::Openai && target.format == Format::Cohere
                    }
                    _ => false,
                })
    }
}
pub fn specs() -> Vec<Spec> {
    let mut out = Vec::new();
    if cfg!(feature = "protocol-openai") {
        for (name, operation) in [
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
        Operation::ResponseInputItems => &["after", "before", "limit", "order", "include[]"],
        _ => &[],
    };
    let mut seen = 0;
    for (name, value) in url::form_urlencoded::parse(query.as_bytes()) {
        seen += 1;
        if seen > 32 || !allowed.contains(&name.as_ref()) || value.len() > 512 {
            return Err(Error::Invalid("unsupported operation query".into()));
        }
        if name == "limit"
            && value
                .parse::<u32>()
                .ok()
                .is_none_or(|n| !(1..=100).contains(&n))
        {
            return Err(Error::Invalid("invalid page limit".into()));
        }
        url.query_pairs_mut().append_pair(&name, &value);
    }
    Ok(url)
}
