//! Project only wire envelopes. User schemas, function arguments and JSON
//! results are opaque, even when a key happens to be a protocol option.
use super::*;
use crate::protocol::{Content, GenerateRequest, MediaKind, MediaSource};

fn text_parts(value: &Value) -> Option<String> {
    let parts = value.as_array().filter(|parts| !parts.is_empty())?;
    parts
        .iter()
        .map(|part| {
            if !matches!(
                part["type"].as_str(),
                Some("text" | "input_text" | "output_text")
            ) {
                return None;
            }
            part["text"].as_str()
        })
        .collect()
}

fn infer_mime(url: &str, kind: MediaKind) -> Option<&'static str> {
    let path = url.split(['?', '#']).next()?;
    let ext = path.rsplit('/').next()?.rsplit_once('.')?.1;
    match (kind, ext.to_ascii_lowercase().as_str()) {
        (MediaKind::Image, "jpeg" | "jpg") => Some("image/jpeg"),
        (MediaKind::Image, "png") => Some("image/png"),
        (MediaKind::Image, "gif") => Some("image/gif"),
        (MediaKind::Image, "webp") => Some("image/webp"),
        (MediaKind::Document, "pdf") => Some("application/pdf"),
        (MediaKind::Document, "txt") => Some("text/plain"),
        _ => None,
    }
}

impl Conversion {
    pub(super) fn history(&mut self, source: &str, body: &mut Map<String, Value>) {
        let key = match source {
            GEMINI => "contents",
            INTERACTIONS | RESPONSES => "input",
            _ => "messages",
        };
        if source == GEMINI
            && let Some(system) = body.get_mut("systemInstruction")
        {
            self.google_parts(system);
        }
        let Some(messages) = body.get_mut(key).and_then(Value::as_array_mut) else {
            return;
        };
        for msg in messages.iter_mut() {
            match source {
                CHAT => self.chat_message(msg),
                MESSAGES => self.claude_message(msg),
                GEMINI => self.google_parts(msg),
                RESPONSES => {
                    if let Some(item) = msg.as_object_mut() {
                        self.omit(item, &["phase", "created_at", "completed_at", "metadata"]);
                    }
                    if msg["type"] == "function_call_output"
                        && let Some(text) = text_parts(&msg["output"])
                    {
                        msg["output"] = json!(text);
                    }
                }
                INTERACTIONS => {
                    if let Some(item) = msg.as_object_mut() {
                        self.omit(
                            item,
                            &["status", "created", "updated", "created_at", "metadata"],
                        );
                        if item.get("type").is_some_and(|t| t != "function_call") {
                            self.omit(item, &["id"]);
                        }
                    }
                    if msg["type"] == "function_result"
                        && let Some(text) = text_parts(&msg["result"])
                    {
                        msg["result"] = json!(text);
                    }
                    if matches!(msg["type"].as_str(), Some("user_input" | "model_output"))
                        && msg["content"].is_string()
                    {
                        msg["content"] = json!([{"type":"text","text":msg["content"].take()}]);
                    }
                }
                _ => {}
            }
        }
    }

    fn chat_message(&mut self, message: &mut Value) {
        if message["role"] == "assistant" {
            if let Some(audio) = message.get("audio").and_then(Value::as_object) {
                if message["content"].is_null()
                    && let Some(transcript) = audio.get("transcript").filter(|t| t.is_string())
                {
                    message["content"] = transcript.clone();
                }
                if message["content"].as_str().is_some_and(|s| !s.is_empty())
                    || message["content"]
                        .as_array()
                        .is_some_and(|parts| !parts.is_empty())
                {
                    self.omit(message.as_object_mut().unwrap(), &["audio"]);
                }
            }
            if let Some(details) = message["reasoning_details"].as_array() {
                if message["reasoning_content"].is_null() && message["reasoning"].is_null() {
                    let text: String = details
                        .iter()
                        .filter(|d| d["type"] == "reasoning.text")
                        .filter_map(|d| d["text"].as_str())
                        .collect();
                    if !text.is_empty() {
                        message["reasoning_content"] = json!(text);
                    }
                }
                self.omit(message.as_object_mut().unwrap(), &["reasoning_details"]);
            }
        }
        if let Some(obj) = message.as_object_mut() {
            self.omit(
                obj,
                &[
                    "annotations",
                    "metadata",
                    "id",
                    "status",
                    "phase",
                    "cache_control",
                    "logprobs",
                ],
            );
        }
    }

    fn claude_message(&mut self, message: &mut Value) {
        let Some(msg) = message.as_object_mut() else {
            return;
        };
        self.omit(msg, &["id", "metadata", "status", "cache_control"]);
        let Some(parts) = msg.get_mut("content").and_then(Value::as_array_mut) else {
            return;
        };
        let mut contexts = false;
        for part in parts.iter_mut() {
            if let Some(block) = part.as_object_mut() {
                self.omit(block, &["cache_control"]);
                if matches!(
                    block.get("type").and_then(Value::as_str),
                    Some("document" | "image")
                ) {
                    self.omit(block, &["citations"]);
                    contexts |= block.get("context").is_some_and(Value::is_string);
                }
            }
        }
        if contexts {
            for mut part in std::mem::take(parts) {
                if matches!(part["type"].as_str(), Some("document" | "image"))
                    && part["context"].is_string()
                {
                    parts.push(json!({"type":"text","text":part["context"].take()}));
                    part.as_object_mut().unwrap().remove("context");
                }
                parts.push(part);
            }
        }
    }

    fn google_parts(&mut self, item: &mut Value) {
        let Some(parts) = item.get_mut("parts").and_then(Value::as_array_mut) else {
            return;
        };
        for part in parts {
            if let Some(p) = part.as_object_mut() {
                self.omit(
                    p,
                    &[
                        "partMetadata",
                        "part_metadata",
                        "mediaResolution",
                        "displayName",
                    ],
                );
                for key in ["inlineData", "fileData"] {
                    if let Some(data) = p.get_mut(key).and_then(Value::as_object_mut) {
                        self.omit(data, &["displayName", "display_name"]);
                    }
                }
            }
        }
    }

    pub(super) fn adapt_history(target: &str, request: &mut GenerateRequest) {
        let google = matches!(target, GEMINI | INTERACTIONS);
        request.messages.retain_mut(|m| {
            let before = m.content.len();
            m.content.retain_mut(|part| {
                match part {
                    Content::CacheBreakpoint { .. } => return matches!(target, CHAT | RESPONSES),
                    Content::Media(media) => {
                        if google || target == MESSAGES {
                            media.detail = None;
                        }
                        if google || media.kind != MediaKind::Document {
                            media.filename = None;
                        }
                        if google
                            && media.mime_type.is_empty()
                            && let MediaSource::Url { url } = &media.source
                            && let Some(mime) = infer_mime(url, media.kind)
                        {
                            media.mime_type = mime.into();
                        }
                    }
                    Content::Refusal(text) if google && m.role == "assistant" => {
                        *part = Content::Text(std::mem::take(text));
                    }
                    Content::Reasoning { .. } if target == INTERACTIONS => return false,
                    Content::ToolResult { result, .. } if target == INTERACTIONS => {
                        if let Some(text) = text_parts(result) {
                            *result = json!(text);
                        }
                    }
                    _ => {}
                }
                true
            });
            before == 0 || !m.content.is_empty()
        });
    }
}
