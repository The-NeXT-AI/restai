//! Bounded borrowed multipart parsing; native uploads keep file bytes unchanged.
use crate::{Error, Result, buffer::BufferChain};
use bytes::Bytes;
use std::ops::Range;
pub struct Part<'a> {
    pub name: &'a str,
    pub filename: Option<&'a str>,
    pub data: Range<usize>,
}
fn invalid() -> Error {
    Error::Invalid("malformed multipart/form-data".into())
}
pub fn boundary(content_type: &str) -> Result<&str> {
    let mut it = content_type.split(';');
    if !it
        .next()
        .unwrap_or("")
        .trim()
        .eq_ignore_ascii_case("multipart/form-data")
    {
        return Err(invalid());
    }
    let mut value = None;
    for field in it {
        let (name, v) = field.trim().split_once('=').ok_or_else(invalid)?;
        if name.eq_ignore_ascii_case("boundary") {
            if value.is_some() {
                return Err(invalid());
            }
            let v = v.trim();
            value = Some(
                v.strip_prefix('"')
                    .and_then(|s| s.strip_suffix('"'))
                    .unwrap_or(v),
            );
        }
    }
    let v = value.ok_or_else(invalid)?;
    if v.is_empty()
        || v.len() > 70
        || !v
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"'()+_,-./:=?".contains(&b))
    {
        return Err(invalid());
    }
    Ok(v)
}
pub fn parse<'a>(body: &'a [u8], boundary: &str) -> Result<Vec<Part<'a>>> {
    let marker = format!("--{boundary}");
    let delimiter = format!("\r\n--{boundary}");
    if !body.starts_with(marker.as_bytes()) {
        return Err(invalid());
    }
    let mut pos = marker.len();
    let mut parts = Vec::new();
    loop {
        if body.get(pos..pos + 2) == Some(b"--") {
            let rest = &body[pos + 2..];
            if !matches!(rest, b"" | b"\r\n") {
                return Err(invalid());
            }
            return Ok(parts);
        }
        if body.get(pos..pos + 2) != Some(b"\r\n") {
            return Err(invalid());
        }
        pos += 2;
        let end = memchr::memmem::find(&body[pos..], b"\r\n\r\n").ok_or_else(invalid)? + pos;
        if end - pos > 16384 || parts.len() >= 64 {
            return Err(Error::Limit("multipart headers/parts"));
        }
        let headers = std::str::from_utf8(&body[pos..end]).map_err(|_| invalid())?;
        let mut name = None;
        let mut filename = None;
        for line in headers.split("\r\n") {
            let (key, value) = line.split_once(':').ok_or_else(invalid)?;
            if key.eq_ignore_ascii_case("content-disposition") {
                if name.is_some() {
                    return Err(invalid());
                }
                let mut items = value.trim().split(';');
                if items.next() != Some("form-data") {
                    return Err(invalid());
                }
                for item in items {
                    let (k, v) = item.trim().split_once('=').ok_or_else(invalid)?;
                    if k == "filename" {
                        let v = v
                            .strip_prefix('"')
                            .and_then(|v| v.strip_suffix('"'))
                            .ok_or_else(invalid)?;
                        if filename.is_some()
                            || v.is_empty()
                            || v.len() > 256
                            || v.contains(['"', '\\', '\r', '\n'])
                        {
                            return Err(invalid());
                        }
                        filename = Some(v);
                    }
                    if k == "name" {
                        let v = v
                            .strip_prefix('"')
                            .and_then(|v| v.strip_suffix('"'))
                            .ok_or_else(invalid)?;
                        if name.is_some()
                            || v.is_empty()
                            || v.len() > 128
                            || v.contains(['"', '\\', '\r', '\n'])
                        {
                            return Err(invalid());
                        }
                        name = Some(v);
                    }
                }
            }
        }
        let name = name.ok_or_else(invalid)?;
        let start = end + 4;
        let mut search = start;
        let next = loop {
            let next = memchr::memmem::find(&body[search..], delimiter.as_bytes())
                .map(|n| n + search)
                .ok_or_else(invalid)?;
            let suffix = next + delimiter.len();
            if matches!(body.get(suffix..suffix + 2), Some(b"\r\n" | b"--")) {
                break next;
            }
            search = next + 2;
        };
        parts.push(Part {
            name,
            filename,
            data: start..next,
        });
        pos = next + delimiter.len();
    }
}
pub fn rewrite_model(body: Bytes, boundary: &str, model: &str) -> Result<BufferChain> {
    if model.is_empty() || model.len() > 256 || model.contains(['\r', '\n', '\0']) {
        return Err(Error::Invalid("invalid multipart model".into()));
    }
    let parts = parse(&body, boundary)?;
    let mut matches = parts.iter().filter(|p| p.name == "model");
    let found = matches.next().map(|p| p.data.clone());
    if matches.next().is_some() {
        return Err(Error::Invalid("duplicate multipart model".into()));
    }
    let mut out = BufferChain::default();
    if let Some(range) = found {
        out.push(body.slice(..range.start));
        out.push(Bytes::copy_from_slice(model.as_bytes()));
        out.push(body.slice(range.end..));
    } else {
        let offset = body.len()
            - if body.ends_with(b"\r\n") {
                boundary.len() + 6
            } else {
                boundary.len() + 4
            };
        out.push(body.slice(..offset));
        out.push(Bytes::from(format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n{model}\r\n"
        )));
        out.push(body.slice(offset..));
    }
    Ok(out)
}

/// The Realtime calls endpoint embeds session JSON in a multipart field.
/// Keep the SDP offer and part headers byte-exact, including the original line endings.
pub fn realtime_call(body: Bytes, boundary: &str, model: &str) -> Result<BufferChain> {
    let mut sdp = false;
    let mut session = None;
    for part in parse(&body, boundary)? {
        match part.name {
            "sdp" if !sdp && body[part.data.clone()].starts_with(b"v=0") => sdp = true,
            "session" if session.is_none() && part.filename.is_none() => session = Some(part.data),
            _ => {
                return Err(Error::Invalid(
                    "unexpected, duplicate or malformed Realtime call part".into(),
                ));
            }
        }
    }
    if !sdp || model.is_empty() {
        return Err(Error::Invalid(
            "Realtime call requires an SDP offer and a pinned model".into(),
        ));
    }
    let mut out = BufferChain::default();
    if let Some(range) = session {
        let mut config: serde_json::Value = crate::json::from_slice(&body[range.clone()])?;
        if config["type"] != "realtime" {
            return Err(Error::Invalid(
                "Realtime call session.type must be realtime".into(),
            ));
        }
        config["model"] = model.into();
        out.push(body.slice(..range.start));
        out.push(Bytes::from(crate::json::to_vec(&config)?));
        out.push(body.slice(range.end..));
    } else {
        let offset = body.len() - boundary.len() - if body.ends_with(b"\r\n") { 6 } else { 4 };
        let session = serde_json::json!({"type":"realtime","model":model});
        out.push(body.slice(..offset));
        out.push(Bytes::from(format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"session\"\r\nContent-Type: application/json\r\n\r\n{session}\r\n"
        )));
        out.push(body.slice(offset..));
    }
    Ok(out)
}

/// Normalize just the inline, unmasked edit subset. Never read filenames or fetch URLs.
pub fn inline_edit(body: &[u8], boundary: &str) -> Result<serde_json::Value> {
    inline_edit_with_policy(body, boundary, true)
}

pub fn inline_edit_with_policy(
    body: &[u8],
    boundary: &str,
    strict: bool,
) -> Result<serde_json::Value> {
    use base64::Engine;
    use serde_json::{Value, json};
    let mut input = json!({});
    let mut images = Vec::new();
    for part in parse(body, boundary)? {
        let data = &body[part.data];
        if matches!(part.name, "image" | "image[]") {
            let mime = if data.starts_with(b"\x89PNG\r\n\x1a\n") {
                "image/png"
            } else if data.starts_with(b"\xff\xd8\xff") {
                "image/jpeg"
            } else if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") {
                "image/webp"
            } else {
                return Err(Error::Unsupported(
                    "image edits require PNG, JPEG or WebP uploads".into(),
                ));
            };
            if images.len() == 16 {
                return Err(Error::Limit("edit images"));
            }
            let encoded = base64::engine::general_purpose::STANDARD.encode(data);
            images.push(json!({"image_url":format!("data:{mime};base64,{encoded}")}));
            continue;
        }
        if part.filename.is_some() || input.get(part.name).is_some() {
            return Err(invalid());
        }
        input[part.name] = match part.name {
            "prompt" | "model" | "size" | "response_format" | "output_format" | "quality"
            | "moderation" | "background" => {
                Value::String(std::str::from_utf8(data).map_err(|_| invalid())?.into())
            }
            "user" | "metadata" | "style" | "input_fidelity" | "complexity" | "reasoning"
            | "output_compression" | "safety_identifier" | "seed"
                if !strict =>
            {
                // Reserve the field name for duplicate detection until adapt_options.
                std::str::from_utf8(data).map_err(|_| invalid())?;
                Value::Null
            }
            "n" | "stream" | "partial_images" | "store" => crate::json::from_slice(data)?,
            _ => {
                return Err(Error::Unsupported(
                    "unmapped multipart image edit option".into(),
                ));
            }
        };
    }
    input["images"] = Value::Array(images);
    Ok(input)
}
