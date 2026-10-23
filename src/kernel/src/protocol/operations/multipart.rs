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
