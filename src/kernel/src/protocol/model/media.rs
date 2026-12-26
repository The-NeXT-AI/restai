//! Portable media descriptors. No fetches, file reads or hidden codec work.
use crate::{Error, Result};
use base64::Engine;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Image,
    Audio,
    Video,
    Document,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum MediaSource {
    Url { url: String },
    Base64 { data: String },
    FileId { id: String, provider: String },
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Media {
    pub kind: MediaKind,
    pub mime_type: String,
    pub source: MediaSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}
impl Media {
    pub fn url(kind: MediaKind, url: &str, mime_type: &str) -> Result<Self> {
        let source = if let Some(data) = url.strip_prefix("data:") {
            let (mime, data) = data
                .split_once(";base64,")
                .ok_or_else(|| Error::Invalid("media data URL must use base64".into()))?;
            let media = Self {
                kind,
                mime_type: mime.into(),
                source: MediaSource::Base64 { data: data.into() },
                filename: None,
                detail: None,
            };
            media.validate()?;
            return Ok(media);
        } else {
            MediaSource::Url { url: url.into() }
        };
        let media = Self {
            kind,
            mime_type: mime_type.into(),
            source,
            filename: None,
            detail: None,
        };
        media.validate()?;
        Ok(media)
    }
    pub fn validate(&self) -> Result<()> {
        if self.mime_type.len() > 128
            || !self.mime_type.is_ascii()
            || self.mime_type.bytes().any(|b| b.is_ascii_control())
        {
            return Err(Error::Invalid("invalid media MIME type".into()));
        }
        if self
            .filename
            .as_ref()
            .is_some_and(|s| s.len() > 512 || s.contains(['\r', '\n', '\0']))
        {
            return Err(Error::Invalid("invalid media filename".into()));
        }
        if self
            .detail
            .as_ref()
            .is_some_and(|s| !matches!(s.as_str(), "auto" | "low" | "high" | "original"))
        {
            return Err(Error::Unsupported("image detail".into()));
        }
        if !self.mime_type.is_empty() {
            let essence = self.mime_type.split(';').next().unwrap_or("");
            let valid = match self.kind {
                MediaKind::Image => essence.starts_with("image/"),
                MediaKind::Audio => essence.starts_with("audio/"),
                MediaKind::Video => essence.starts_with("video/"),
                MediaKind::Document => {
                    !essence.starts_with("image/")
                        && !essence.starts_with("audio/")
                        && !essence.starts_with("video/")
                }
            };
            if !valid
                || !essence.contains('/')
                || essence.ends_with('/')
                || essence.contains(char::is_whitespace)
            {
                return Err(Error::Invalid("media kind/MIME mismatch".into()));
            }
        }
        if self.detail.is_some() && self.kind != MediaKind::Image {
            return Err(Error::Invalid("detail applies only to images".into()));
        }
        match &self.source {
            MediaSource::Url { url } => {
                let parsed =
                    url::Url::parse(url).map_err(|_| Error::Invalid("invalid media URL".into()))?;
                if !matches!(parsed.scheme(), "http" | "https" | "gs")
                    || parsed.host_str().is_none()
                    || !parsed.username().is_empty()
                    || parsed.password().is_some()
                    || parsed.fragment().is_some()
                {
                    return Err(Error::Invalid("unsupported media URL".into()));
                }
            }
            MediaSource::FileId { id, provider } => {
                if provider.is_empty()
                    || provider.len() > 64
                    || id.is_empty()
                    || id.len() > 512
                    || id.contains(['\r', '\n', '\0'])
                {
                    return Err(Error::Invalid("invalid media file id".into()));
                }
            }
            MediaSource::Base64 { data } => {
                if self.mime_type.is_empty() || data.is_empty() || data.len() % 4 != 0 {
                    return Err(Error::Invalid("invalid base64 media".into()));
                }
                let padding = data.bytes().rev().take_while(|b| *b == b'=').count();
                if padding > 2
                    || !data.as_bytes()[..data.len() - padding]
                        .iter()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/'))
                {
                    return Err(Error::Invalid("invalid base64 media".into()));
                }
                // Canonical padding bits, without allocating a decoded copy.
                let sextet = |b: u8| match b {
                    b'A'..=b'Z' => b - b'A',
                    b'a'..=b'z' => b - b'a' + 26,
                    b'0'..=b'9' => b - b'0' + 52,
                    b'+' => 62,
                    b'/' => 63,
                    _ => 0,
                };
                let last = sextet(data.as_bytes()[data.len() - padding - 1]);
                if (padding == 1 && last & 3 != 0) || (padding == 2 && last & 15 != 0) {
                    return Err(Error::Invalid("noncanonical base64 padding".into()));
                }
            }
        }
        Ok(())
    }
    pub fn data_url(&self) -> Result<String> {
        self.validate()?;
        match &self.source {
            MediaSource::Url { url } => Ok(url.clone()),
            MediaSource::Base64 { data } => Ok(format!("data:{};base64,{data}", self.mime_type)),
            MediaSource::FileId { .. } => Err(Error::Unsupported(
                "provider-scoped file id cannot become URL".into(),
            )),
        }
    }
    pub fn bytes(&self, max: usize) -> Result<Vec<u8>> {
        self.validate()?;
        let MediaSource::Base64 { data } = &self.source else {
            return Err(Error::Unsupported("media is not inline base64".into()));
        };
        if data.len() / 4 * 3 > max.saturating_add(2) {
            return Err(Error::Limit("decoded media bytes"));
        }
        let out = base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|_| Error::Invalid("invalid base64 media".into()))?;
        if out.len() > max {
            return Err(Error::Limit("decoded media bytes"));
        }
        Ok(out)
    }
}

use super::Content;
use crate::json::Ref;
use serde_json::{Value, json};
fn fields(v: Ref<'_>, keys: &[&str]) -> Result<()> {
    let object = v
        .as_object()
        .ok_or_else(|| Error::Invalid("media must be object".into()))?;
    for key in object.keys() {
        if !keys.contains(&key) {
            return Err(Error::Unsupported(format!("unmapped media field {key}")));
        }
    }
    Ok(())
}
fn string<'a>(v: Ref<'a>, key: &str) -> Result<&'a str> {
    v.at(key)
        .as_str()
        .ok_or_else(|| Error::Invalid(format!("missing/string media {key}")))
}
fn inline(kind: MediaKind, mime: &str, data: &str) -> Result<Content> {
    let m = Media {
        kind,
        mime_type: mime.into(),
        source: MediaSource::Base64 { data: data.into() },
        filename: None,
        detail: None,
    };
    m.validate()?;
    Ok(Content::Media(m))
}
/// Validate and normalize Responses annotations and Chat's nested URL-citation shape.
pub(crate) fn annotations(value: Ref<'_>) -> Result<Vec<serde_json::Value>> {
    if value.is_null() {
        return Ok(Vec::new());
    }
    let list = value
        .as_array()
        .ok_or_else(|| Error::Protocol("text annotations must be an array".into()))?;
    if list.len() > 128 {
        return Err(Error::Limit("text annotations"));
    }
    let mut output = Vec::new();
    for annotation in list {
        let typ = annotation.at("type");
        if typ == "url_citation" {
            let citation = annotation.get("url_citation").unwrap_or(annotation);
            let raw_url = string(citation, "url")?;
            let parsed = url::Url::parse(raw_url)
                .map_err(|_| Error::Protocol("invalid citation URL".into()))?;
            if !matches!(parsed.scheme(), "http" | "https")
                || parsed.host_str().is_none()
                || !parsed.username().is_empty()
                || parsed.password().is_some()
                || raw_url
                    .chars()
                    .any(|ch| ch.is_whitespace() || ch.is_control())
            {
                return Err(Error::Protocol("invalid citation URL".into()));
            }
            let mut data = citation.to_owned();
            data["type"] = serde_json::json!("url_citation");
            output.push(data);
        } else if matches!(
            typ.as_str(),
            Some("file_citation" | "container_file_citation" | "file_path")
        ) {
            string(annotation, "file_id")?;
            output.push(annotation.to_owned());
        }
    }
    Ok(output)
}

pub(crate) fn push_annotations(output: &mut Vec<Content>, value: Ref<'_>) -> Result<()> {
    let annotations = annotations(value)?;
    if !annotations.is_empty() {
        output.push(Content::Annotations(annotations));
    }
    Ok(())
}

/// Use a textual citation fallback for wire formats without URL metadata.
pub(crate) fn cited_text(text: &str, annotations: Ref<'_>) -> Result<String> {
    use std::fmt::Write;
    let mut result = text.to_owned();
    if annotations.is_null() {
        return Ok(result);
    }
    let annotations = annotations
        .as_array()
        .ok_or_else(|| Error::Protocol("text annotations must be an array".into()))?;
    let mut seen = std::collections::HashSet::new();
    for annotation in annotations {
        let citation = match annotation.at("type").as_str() {
            Some("url_citation") => annotation.get("url_citation").unwrap_or(annotation),
            _ => continue,
        };
        let raw_url = string(citation, "url")?;
        let parsed =
            url::Url::parse(raw_url).map_err(|_| Error::Protocol("invalid citation URL".into()))?;
        if !matches!(parsed.scheme(), "http" | "https")
            || parsed.host_str().is_none()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || raw_url
                .chars()
                .any(|ch| ch.is_whitespace() || ch.is_control())
        {
            return Err(Error::Protocol("invalid citation URL".into()));
        }
        if seen.insert(raw_url) {
            let title = citation
                .at("title")
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("Source");
            let mut label = String::new();
            for ch in title.chars() {
                match ch {
                    '\r' | '\n' => label.push(' '),
                    '\\' | '[' | ']' | '<' | '>' | '&' | '`' | '*' | '_' => {
                        label.push('\\');
                        label.push(ch);
                    }
                    ch if !ch.is_control() => label.push(ch),
                    _ => {}
                }
            }
            let url = parsed
                .as_str()
                .replace('<', "%3C")
                .replace('>', "%3E")
                .replace('\\', "%5C");
            write!(result, "\n\n[{label}](<{url}>)").expect("write to String");
        }
    }
    Ok(result)
}

pub fn decode_openai(v: Ref<'_>) -> Result<Content> {
    openai_part(v, false)
}

#[cfg(feature = "protocol-openai")]
pub(crate) fn decode_output_part(v: Ref<'_>) -> Result<Content> {
    openai_part(v, true)
}

fn openai_part(v: Ref<'_>, output: bool) -> Result<Content> {
    match v.at("type").as_str() {
        Some("text" | "input_text" | "output_text") => {
            fields(v, &["type", "text", "annotations", "logprobs"])?;
            if !output
                && let Some(logprobs) = v.get("logprobs").filter(|values| !values.is_null())
                && !logprobs.as_array().is_some_and(|values| values.is_empty())
            {
                return Err(Error::Unsupported("unmapped text logprobs".into()));
            }
            Ok(Content::Text(string(v, "text")?.into()))
        }
        Some("image_url" | "input_image") => {
            fields(v, &["type", "image_url", "file_id", "detail"])?;
            if v.get("image_url").is_some() && v.get("file_id").is_some() {
                return Err(Error::Invalid("image needs exactly one source".into()));
            }
            if v.at("type") == "image_url" {
                fields(v.at("image_url"), &["url", "detail"])?;
            }
            let url = if v.at("type") == "image_url" {
                v.at("image_url").at("url")
            } else {
                v.at("image_url")
            };
            let mut m = if let Some(url) = url.as_str() {
                Media::url(MediaKind::Image, url, "")?
            } else {
                Media {
                    kind: MediaKind::Image,
                    mime_type: String::new(),
                    source: MediaSource::FileId {
                        id: string(v, "file_id")?.into(),
                        provider: "openai".into(),
                    },
                    filename: None,
                    detail: None,
                }
            };
            m.detail = v
                .get("detail")
                .or_else(|| v.at("image_url").get("detail"))
                .map(|d| {
                    d.as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| Error::Invalid("image detail must be string".into()))
                })
                .transpose()?;
            if m.detail.as_deref() == Some("auto") {
                m.detail = None;
            }
            m.validate()?;
            Ok(Content::Media(m))
        }
        Some("input_audio") => {
            fields(v, &["type", "input_audio"])?;
            let a = v.at("input_audio");
            fields(a, &["data", "format"])?;
            let format = string(a, "format")?;
            let mime = match format {
                "wav" => "audio/wav",
                "mp3" => "audio/mpeg",
                "pcm16" => "audio/pcm",
                "flac" => "audio/flac",
                "ogg" => "audio/ogg",
                "webm" => "audio/webm",
                _ => return Err(Error::Unsupported("audio format".into())),
            };
            inline(MediaKind::Audio, mime, string(a, "data")?)
        }
        Some("video_url") => Err(Error::Unsupported(
            "video_url is provider-specific; use native passthrough or explicit Gemini video MIME"
                .into(),
        )),
        Some("file" | "input_file") => {
            if v.at("type") == "file" {
                fields(v, &["type", "file"])?;
            }
            let a = if v.at("type") == "file" {
                v.at("file")
            } else {
                v
            };
            fields(a, &["type", "file_data", "file_url", "file_id", "filename"])?;
            if ["file_data", "file_url", "file_id"]
                .iter()
                .filter(|k| a.get(k).is_some())
                .count()
                != 1
            {
                return Err(Error::Invalid("file needs exactly one source".into()));
            }
            let mut m = if let Some(data) = a.at("file_data").as_str() {
                if !data.starts_with("data:") {
                    return Err(Error::Invalid("file_data requires inline data URL".into()));
                }
                Media::url(MediaKind::Document, data, "")?
            } else if let Some(url) = a.at("file_url").as_str() {
                Media::url(MediaKind::Document, url, "")?
            } else {
                Media {
                    kind: MediaKind::Document,
                    mime_type: "application/pdf".into(),
                    source: MediaSource::FileId {
                        id: string(a, "file_id")?.into(),
                        provider: "openai".into(),
                    },
                    filename: None,
                    detail: None,
                }
            };
            m.filename = a
                .get("filename")
                .map(|n| {
                    n.as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| Error::Invalid("filename must be string".into()))
                })
                .transpose()?;
            m.validate()?;
            Ok(Content::Media(m))
        }
        Some("refusal") => {
            fields(v, &["type", "refusal"])?;
            Ok(Content::Refusal(string(v, "refusal")?.into()))
        }
        _ => Err(Error::Unsupported("OpenAI content block".into())),
    }
}
pub fn encode_openai(m: &Media, responses: bool) -> Result<Value> {
    m.validate()?;
    if m.kind != MediaKind::Document && m.filename.is_some() {
        return Err(Error::Unsupported(
            "OpenAI media kind has no filename mapping".into(),
        ));
    }
    if matches!(&m.source,MediaSource::Url{url} if url.starts_with("gs:")) {
        return Err(Error::Unsupported("gs URI requires Gemini".into()));
    }
    if let MediaSource::FileId { id, provider } = &m.source {
        if provider != "openai" {
            return Err(Error::Unsupported(
                "file id is scoped to another provider".into(),
            ));
        }
        return match m.kind {
            MediaKind::Image if responses => Ok(
                json!({"type":"input_image","file_id":id,"detail":m.detail.as_deref().unwrap_or("auto")}),
            ),
            MediaKind::Document => {
                let mut file = json!({"file_id":id});
                if let Some(filename) = &m.filename {
                    file["filename"] = json!(filename);
                }
                if responses {
                    file["type"] = json!("input_file");
                    Ok(file)
                } else {
                    Ok(json!({"type":"file","file":file}))
                }
            }
            _ => Err(Error::Unsupported("media file id kind".into())),
        };
    }
    match m.kind {
        MediaKind::Image => Ok(if responses {
            json!({"type":"input_image","image_url":m.data_url()?,"detail":m.detail.as_deref().unwrap_or("auto")})
        } else {
            json!({"type":"image_url","image_url":{"url":m.data_url()?,"detail":m.detail.as_deref().unwrap_or("auto")}})
        }),
        MediaKind::Audio => {
            if responses {
                return Err(Error::Unsupported(
                    "Responses audio input is not in the fetched input-content schema".into(),
                ));
            }
            let MediaSource::Base64 { data } = &m.source else {
                return Err(Error::Unsupported(
                    "OpenAI audio input requires inline data".into(),
                ));
            };
            let format = match m.mime_type.as_str() {
                "audio/wav" | "audio/x-wav" => "wav",
                "audio/mpeg" | "audio/mp3" => "mp3",
                _ => return Err(Error::Unsupported("OpenAI chat audio input format".into())),
            };
            Ok(json!({"type":"input_audio","input_audio":{"data":data,"format":format}}))
        }
        MediaKind::Video => Err(Error::Unsupported(
            "video input is provider/model-specific; use Gemini or native passthrough".into(),
        )),
        MediaKind::Document => {
            let mut file = match &m.source {
                MediaSource::Base64 { .. } => json!({"file_data":m.data_url()?}),
                MediaSource::Url { url } if responses => json!({"file_url":url}),
                _ => {
                    return Err(Error::Unsupported(
                        "chat file input needs inline data or provider file id".into(),
                    ));
                }
            };
            if let Some(name) = &m.filename {
                file["filename"] = json!(name);
            }
            if responses {
                file["type"] = json!("input_file");
                Ok(file)
            } else {
                Ok(json!({"type":"file","file":file}))
            }
        }
    }
}
pub fn decode_anthropic(v: Ref<'_>) -> Result<Content> {
    fields(v, &["type", "source", "title"])?;
    let kind = match v.at("type").as_str() {
        Some("image") => MediaKind::Image,
        Some("document") => MediaKind::Document,
        _ => return Err(Error::Unsupported("Anthropic media kind".into())),
    };
    let src = v.at("source");
    fields(src, &["type", "media_type", "data", "url", "file_id"])?;
    let mut m = match src.at("type").as_str() {
        Some("base64") => {
            fields(src, &["type", "media_type", "data"])?;
            let Content::Media(m) = inline(kind, string(src, "media_type")?, string(src, "data")?)?
            else {
                unreachable!()
            };
            m
        }
        Some("url") => {
            fields(src, &["type", "url"])?;
            Media::url(
                kind,
                string(src, "url")?,
                if kind == MediaKind::Document {
                    "application/pdf"
                } else {
                    ""
                },
            )?
        }
        Some("file") => {
            fields(src, &["type", "file_id"])?;
            Media {
                kind,
                mime_type: if kind == MediaKind::Document {
                    "application/pdf"
                } else {
                    ""
                }
                .into(),
                source: MediaSource::FileId {
                    id: string(src, "file_id")?.into(),
                    provider: "anthropic".into(),
                },
                filename: None,
                detail: None,
            }
        }
        Some("text") if kind == MediaKind::Document => {
            fields(src, &["type", "media_type", "data"])?;
            if string(src, "media_type")? != "text/plain" {
                return Err(Error::Unsupported("Anthropic text document MIME".into()));
            }
            Media {
                kind,
                mime_type: "text/plain".into(),
                source: MediaSource::Base64 {
                    data: base64::engine::general_purpose::STANDARD
                        .encode(string(src, "data")?.as_bytes()),
                },
                filename: None,
                detail: None,
            }
        }
        _ => return Err(Error::Unsupported("Anthropic media source".into())),
    };
    if v.get("citations").is_some()
        || v.get("cache_control").is_some()
        || v.get("transformations").is_some()
        || v.get("context").is_some()
    {
        return Err(Error::Unsupported(
            "provider media citations/cache/transformations require native passthrough".into(),
        ));
    }
    m.filename = v
        .get("title")
        .map(|title| {
            title
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| Error::Invalid("document title must be string".into()))
        })
        .transpose()?;
    m.validate()?;
    Ok(Content::Media(m))
}
pub fn encode_anthropic(m: &Media) -> Result<Value> {
    m.validate()?;
    if m.detail.as_ref().is_some_and(|d| d != "auto") {
        return Err(Error::Unsupported(
            "Anthropic has no matching image detail control".into(),
        ));
    }
    let kind = match m.kind {
        MediaKind::Image => "image",
        MediaKind::Document => "document",
        _ => return Err(Error::Unsupported("Anthropic audio/video content".into())),
    };
    if m.kind == MediaKind::Image && m.filename.is_some() {
        return Err(Error::Unsupported(
            "Anthropic image has no filename field".into(),
        ));
    }
    let source = match &m.source {
        MediaSource::Base64 { .. }
            if m.kind == MediaKind::Document && m.mime_type == "text/plain" =>
        {
            let text = String::from_utf8(m.bytes(64 * 1024 * 1024)?)
                .map_err(|_| Error::Invalid("text document must be UTF-8".into()))?;
            json!({"type":"text","media_type":"text/plain","data":text})
        }
        MediaSource::Base64 { data } => {
            if (m.kind == MediaKind::Image
                && !["image/jpeg", "image/png", "image/gif", "image/webp"]
                    .contains(&m.mime_type.as_str()))
                || (m.kind == MediaKind::Document && m.mime_type != "application/pdf")
            {
                return Err(Error::Unsupported(
                    "Anthropic media MIME is not supported".into(),
                ));
            }
            json!({"type":"base64","media_type":m.mime_type,"data":data})
        }
        MediaSource::Url { url } if url.starts_with("https:") || url.starts_with("http:") => {
            json!({"type":"url","url":url})
        }
        MediaSource::FileId { id, provider } if provider == "anthropic" => {
            json!({"type":"file","file_id":id})
        }
        _ => {
            return Err(Error::Unsupported(
                "provider-scoped file or URI cannot be remapped".into(),
            ));
        }
    };
    let mut v = json!({"type":kind,"source":source});
    if m.kind == MediaKind::Document
        && let Some(title) = &m.filename
    {
        v["title"] = json!(title);
    }
    Ok(v)
}
pub fn decode_gemini(v: Ref<'_>) -> Result<Content> {
    fields(v, &["inlineData", "fileData"])?;
    if v.get("inlineData").is_some() && v.get("fileData").is_some() {
        return Err(Error::Invalid(
            "Gemini part needs exactly one source".into(),
        ));
    }
    let (mime, source) = if let Some(a) = v.get("inlineData") {
        fields(a, &["mimeType", "data"])?;
        (
            string(a, "mimeType")?,
            MediaSource::Base64 {
                data: string(a, "data")?.into(),
            },
        )
    } else if let Some(a) = v.get("fileData") {
        fields(a, &["mimeType", "fileUri"])?;
        (
            string(a, "mimeType")?,
            MediaSource::Url {
                url: string(a, "fileUri")?.into(),
            },
        )
    } else {
        return Err(Error::Unsupported("Gemini media part".into()));
    };
    let kind = if mime.starts_with("image/") {
        MediaKind::Image
    } else if mime.starts_with("audio/") {
        MediaKind::Audio
    } else if mime.starts_with("video/") {
        MediaKind::Video
    } else {
        MediaKind::Document
    };
    let m = Media {
        kind,
        mime_type: mime.into(),
        source,
        filename: None,
        detail: None,
    };
    m.validate()?;
    Ok(Content::Media(m))
}
pub fn encode_gemini(m: &Media) -> Result<Value> {
    m.validate()?;
    if m.filename.is_some() {
        return Err(Error::Unsupported(
            "Gemini has no equivalent media filename field".into(),
        ));
    }
    if m.mime_type.is_empty() {
        return Err(Error::Unsupported(
            "Gemini media requires explicit MIME; URL fetching is disabled".into(),
        ));
    }
    if m.detail.as_ref().is_some_and(|d| d != "auto") {
        return Err(Error::Unsupported(
            "Gemini has no equivalent image detail setting".into(),
        ));
    }
    match &m.source {
        MediaSource::Base64 { data } => {
            Ok(json!({"inlineData":{"mimeType":m.mime_type,"data":data}}))
        }
        MediaSource::Url { url } => Ok(json!({"fileData":{"mimeType":m.mime_type,"fileUri":url}})),
        MediaSource::FileId { .. } => Err(Error::Unsupported(
            "provider-scoped file id requires explicit host mapping".into(),
        )),
    }
}

/// Fail closed when a shared provider credential cannot prove resource ownership.
/// Hosts with per-user provider credentials can authorize references before entry.
/// Follow protocol envelopes/content/resource containers only: tool schemas,
/// metadata and function arguments/results are application data, not references.
pub fn reject_shared_references(value: Ref<'_>) -> Result<()> {
    fn visit(value: Ref<'_>, depth: usize, content: bool) -> Result<()> {
        if depth > 64 {
            return Err(Error::Limit("media resource nesting"));
        }
        if let Some(object) = value.as_object() {
            if value.at("type") == "item_reference" {
                return Err(Error::Unsupported(
                    "shared provider item reference requires host ownership authorization".into(),
                ));
            }
            for (key, v) in object.iter() {
                if v.is_null()
                    && matches!(
                        key,
                        "container"
                            | "continuationToken"
                            | "continuation_token"
                            | "previous_response_id"
                            | "conversation"
                            | "comparison_response_id"
                            | "previous_interaction_id"
                            | "cachedContent"
                            | "cached_content"
                    )
                {
                    continue;
                }
                if [
                    "previous_response_id",
                    "previous_request_id",
                    "encrypted_edit_state",
                    "previous_interaction_id",
                    "continuation_token",
                    "continuationToken",
                    "comparison_response_id",
                    "cached_content",
                    "cachedContent",
                    "environment",
                    "environment_id",
                    "conversation",
                    "file_id",
                    "file_ids",
                    "vector_store_ids",
                    "container",
                    "container_id",
                ]
                .contains(&key)
                {
                    return Err(Error::Unsupported(
                        "shared provider resource reference requires host ownership authorization"
                            .into(),
                    ));
                }
                if matches!(key, "fileUri" | "file_uri") {
                    return Err(Error::Unsupported(
                        "shared Gemini file resource requires host ownership authorization".into(),
                    ));
                }
                let wire_container = matches!(
                    key,
                    "messages"
                        | "generateContentRequest"
                        | "generate_content_request"
                        | "contents"
                        | "content"
                        | "parts"
                        | "system"
                        | "system_instruction"
                        | "systemInstruction"
                        | "file"
                        | "image"
                        | "images"
                        | "mask"
                        | "markup"
                        | "prompt_cache_options"
                        | "input_image_mask"
                        | "video"
                        | "instances"
                        | "referenceImages"
                        | "referenceImage"
                        | "reference_images"
                        | "reference_image"
                        | "source"
                        | "fileData"
                        | "file_data"
                        | "tools"
                        | "tool_resources"
                        | "file_search"
                        | "code_interpreter"
                ) || key == "input"
                    && !(content && value.at("type") == "tool_use");
                if wire_container {
                    let child_content = matches!(
                        key,
                        "messages"
                            | "contents"
                            | "content"
                            | "parts"
                            | "system"
                            | "system_instruction"
                            | "systemInstruction"
                            | "input"
                    );
                    visit(v, depth + 1, child_content)?;
                }
            }
        } else if let Some(array) = value.as_array() {
            for v in array {
                visit(v, depth + 1, content)?;
            }
        }
        Ok(())
    }
    visit(value, 0, false)
}
