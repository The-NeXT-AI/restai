//! Immutable, allocation-free (unescaped fields) routing scan. Unknown values
//! are syntax/UTF-8 validated and skipped, never materialized or number-decoded.
//! All top-level routing duplicates are rejected to avoid rewrite ambiguity.
use crate::{Error, Result, buffer::BufferChain};
use bytes::Bytes;
use std::{borrow::Cow, ops::Range};
#[derive(Debug)]
pub struct Metadata<'a> {
    pub model: Cow<'a, str>,
    pub stream: bool,
    pub include_usage: bool,
    model_span: Option<Range<usize>>,
    usage_span: Option<Range<usize>>,
    options_span: Option<Range<usize>>,
    stream_span: Option<Range<usize>>,
    end: usize,
    members: usize,
}
impl Metadata<'_> {
    /// Retain a routing scan across buffer ownership transfer. Only an unescaped
    /// model string is copied, and becomes the request's final owned model.
    pub fn into_owned(self) -> Metadata<'static> {
        Metadata {
            model: Cow::Owned(self.model.into_owned()),
            stream: self.stream,
            include_usage: self.include_usage,
            model_span: self.model_span,
            stream_span: self.stream_span,
            usage_span: self.usage_span,
            options_span: self.options_span,
            end: self.end,
            members: self.members,
        }
    }
}
#[derive(Clone, Copy)]
enum ObjectKind {
    Root,
    Options,
    Other,
}
#[derive(Clone, Copy)]
enum Key {
    Model,
    Stream,
    Options,
    Usage,
    Other,
}
fn routing_key(raw: &[u8]) -> Key {
    match raw {
        b"model" => Key::Model,
        b"stream" => Key::Stream,
        b"stream_options" => Key::Options,
        b"include_usage" => Key::Usage,
        _ => Key::Other,
    }
}
struct Scanner<'a> {
    input: &'a [u8],
    pos: usize,
    model: Option<Range<usize>>,
    stream: Option<(Range<usize>, bool)>,
    usage: Option<bool>,
    usage_span: Option<Range<usize>>,
    options_span: Option<Range<usize>>,
    options_seen: bool,
    end: usize,
    members: usize,
    need_model: bool,
}
// Branch-free SWAR range detection; LLVM can vectorize the reduction. Search
// for quote/backslash and UTF-8 validation remain explicit SIMD library paths.
fn has_control(bytes: &[u8]) -> bool {
    let (chunks, remainder) = bytes.as_chunks::<8>();
    let mut mask = 0u64;
    for chunk in chunks {
        let high = u64::from_ne_bytes(*chunk) & 0xe0e0_e0e0_e0e0_e0e0;
        mask |= high.wrapping_sub(0x0101_0101_0101_0101) & !high & 0x8080_8080_8080_8080;
    }
    mask != 0 || remainder.iter().any(|b| *b < 0x20)
}
fn invalid() -> Error {
    Error::Invalid("invalid JSON request".into())
}
impl Scanner<'_> {
    fn ws(&mut self) {
        while self
            .input
            .get(self.pos)
            .is_some_and(|b| matches!(b, b' ' | b'\n' | b'\r' | b'\t'))
        {
            self.pos += 1;
        }
    }
    fn consume(&mut self, b: u8) -> Result<()> {
        self.ws();
        if self.input.get(self.pos) != Some(&b) {
            return Err(invalid());
        }
        self.pos += 1;
        Ok(())
    }
    fn hex(&mut self) -> Result<u16> {
        let bytes = self.input.get(self.pos..self.pos + 4).ok_or_else(invalid)?;
        let mut n = 0u16;
        for &b in bytes {
            n = (n << 4)
                | match b {
                    b'0'..=b'9' => u16::from(b - b'0'),
                    b'a'..=b'f' => u16::from(b - b'a' + 10),
                    b'A'..=b'F' => u16::from(b - b'A' + 10),
                    _ => return Err(invalid()),
                };
        }
        self.pos += 4;
        Ok(n)
    }
    fn string(&mut self) -> Result<Range<usize>> {
        self.ws();
        let start = self.pos;
        if self.input.get(self.pos) != Some(&b'"') {
            return Err(invalid());
        }
        self.pos += 1;
        loop {
            let rest = &self.input[self.pos..];
            let n = memchr::memchr2(b'"', b'\\', rest).ok_or_else(invalid)?;
            if has_control(&rest[..n]) {
                return Err(invalid());
            }
            self.pos += n;
            if self.input[self.pos] == b'"' {
                self.pos += 1;
                return Ok(start..self.pos);
            }
            self.pos += 1;
            let escaped = *self.input.get(self.pos).ok_or_else(invalid)?;
            self.pos += 1;
            match escaped {
                b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {}
                b'u' => {
                    let n = self.hex()?;
                    if (0xd800..=0xdbff).contains(&n) {
                        if self.input.get(self.pos..self.pos + 2) != Some(b"\\u") {
                            return Err(invalid());
                        }
                        self.pos += 2;
                        let low = self.hex()?;
                        if !(0xdc00..=0xdfff).contains(&low) {
                            return Err(invalid());
                        }
                    } else if (0xdc00..=0xdfff).contains(&n) {
                        return Err(invalid());
                    }
                }
                _ => return Err(invalid()),
            }
        }
    }
    fn number(&mut self) -> Result<()> {
        if self.input.get(self.pos) == Some(&b'-') {
            self.pos += 1;
        }
        match self.input.get(self.pos) {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                self.pos += 1;
                while self.input.get(self.pos).is_some_and(u8::is_ascii_digit) {
                    self.pos += 1;
                }
            }
            _ => return Err(invalid()),
        }
        if self.input.get(self.pos) == Some(&b'.') {
            self.pos += 1;
            let start = self.pos;
            while self.input.get(self.pos).is_some_and(u8::is_ascii_digit) {
                self.pos += 1;
            }
            if start == self.pos {
                return Err(invalid());
            }
        }
        if self
            .input
            .get(self.pos)
            .is_some_and(|b| matches!(b, b'e' | b'E'))
        {
            self.pos += 1;
            if self
                .input
                .get(self.pos)
                .is_some_and(|b| matches!(b, b'+' | b'-'))
            {
                self.pos += 1;
            }
            let start = self.pos;
            while self.input.get(self.pos).is_some_and(u8::is_ascii_digit) {
                self.pos += 1;
            }
            if start == self.pos {
                return Err(invalid());
            }
        }
        Ok(())
    }
    fn literal(&mut self, token: &[u8]) -> Result<()> {
        if self.input.get(self.pos..self.pos + token.len()) != Some(token) {
            return Err(invalid());
        }
        self.pos += token.len();
        Ok(())
    }
    fn value(&mut self, depth: usize) -> Result<()> {
        if depth > 128 {
            return Err(Error::Invalid("JSON nesting exceeds 128".into()));
        }
        self.ws();
        match self.input.get(self.pos) {
            Some(b'"') => {
                self.string()?;
            }
            Some(b'{') => self.object(depth, ObjectKind::Other)?,
            Some(b'[') => {
                self.pos += 1;
                self.ws();
                if self.input.get(self.pos) == Some(&b']') {
                    self.pos += 1;
                    return Ok(());
                }
                loop {
                    self.value(depth + 1)?;
                    self.ws();
                    match self.input.get(self.pos) {
                        Some(b',') => self.pos += 1,
                        Some(b']') => {
                            self.pos += 1;
                            break;
                        }
                        _ => return Err(invalid()),
                    }
                }
            }
            Some(b't') => self.literal(b"true")?,
            Some(b'f') => self.literal(b"false")?,
            Some(b'n') => self.literal(b"null")?,
            Some(b'-' | b'0'..=b'9') => self.number()?,
            _ => return Err(invalid()),
        }
        Ok(())
    }
    fn object(&mut self, depth: usize, kind: ObjectKind) -> Result<()> {
        if depth > 128 {
            return Err(Error::Invalid("JSON nesting exceeds 128".into()));
        }
        self.consume(b'{')?;
        self.ws();
        let mut members = 0;
        if self.input.get(self.pos) == Some(&b'}') {
            if matches!(kind, ObjectKind::Root) {
                self.end = self.pos;
            }
            self.pos += 1;
            return Ok(());
        }
        loop {
            let key = self.string()?;
            self.consume(b':')?;
            self.ws();
            let start = self.pos;
            // A routing key has <=14 decoded ASCII bytes. Long unknown keys can
            // never match even with Unicode escapes; avoid decoding/allocating them.
            let raw = &self.input[key.start + 1..key.end - 1];
            let key = if matches!(kind, ObjectKind::Other) {
                Key::Other
            } else if raw.len() <= 84 && memchr::memchr(b'\\', raw).is_some() {
                routing_key(super::from_slice::<String>(&self.input[key])?.as_bytes())
            } else {
                routing_key(raw)
            };
            match (kind, key) {
                (ObjectKind::Root, Key::Model) if self.need_model => {
                    if self.model.is_some() {
                        return Err(Error::Invalid("duplicate routing field model".into()));
                    }
                    let span = self.string()?;
                    if span.len() > 1538 {
                        return Err(Error::Invalid("model too long".into()));
                    }
                    self.model = Some(span);
                }
                (ObjectKind::Root, Key::Stream) => {
                    if self.stream.is_some() {
                        return Err(Error::Invalid("duplicate routing field stream".into()));
                    }
                    self.value(depth + 1)?;
                    let value = match &self.input[start..self.pos] {
                        b"true" => true,
                        b"false" => false,
                        _ => return Err(Error::Invalid("stream must be boolean".into())),
                    };
                    self.stream = Some((start..self.pos, value));
                }
                (ObjectKind::Root, Key::Options) => {
                    if self.options_seen {
                        return Err(Error::Invalid("duplicate stream_options".into()));
                    }
                    self.options_seen = true;
                    if self.input.get(self.pos) == Some(&b'n') {
                        self.literal(b"null")?;
                    } else {
                        self.object(depth + 1, ObjectKind::Options)?;
                    }
                    self.options_span = Some(start..self.pos);
                }
                (ObjectKind::Options, Key::Usage) => {
                    if self.usage.is_some() {
                        return Err(Error::Invalid("duplicate include_usage".into()));
                    }
                    self.value(depth + 1)?;
                    self.usage_span = Some(start..self.pos);
                    self.usage = Some(match &self.input[start..self.pos] {
                        b"true" => true,
                        b"false" => false,
                        _ => return Err(Error::Invalid("include_usage must be boolean".into())),
                    });
                }
                _ => self.value(depth + 1)?,
            }
            members += 1;
            self.ws();
            match self.input.get(self.pos) {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    if matches!(kind, ObjectKind::Root) {
                        self.end = self.pos;
                        self.members = members;
                    }
                    self.pos += 1;
                    break;
                }
                _ => return Err(invalid()),
            }
        }
        Ok(())
    }
}
/// Recognize a single-choice text delta without constructing a JSON tape.
/// `None` is NOT an error: escaped keys, duplicate semantic fields, extensions
/// and non-text deltas must use the caller's general parser. A successful match
/// validates the ENTIRE input, including opaque metadata and string escapes.
/// No content or token usage is retained, decoded, or estimated here.
pub fn text_delta(input: &[u8]) -> Option<bool> {
    scan_text_delta(input).map(|(text, _)| text)
}

/// Worker-local, fixed-size validated syntax cache. Only a previously validated
/// prefix/suffix around ONE text string is cached, never the text itself. A hit
/// still validates the entire new string (escapes, surrogate pairs and UTF-8).
/// Changing metadata, duplicate/escaped keys or additional fields miss the cache
/// and use the full recognizer. It is independent of protocol/config/identity.
pub struct TextDeltaCache {
    syntax: [u8; 512],
    prefix: usize,
    suffix: usize,
}
impl Default for TextDeltaCache {
    fn default() -> Self {
        Self {
            syntax: [0; 512],
            prefix: 0,
            suffix: 0,
        }
    }
}
impl TextDeltaCache {
    pub fn observe(&mut self, input: &[u8]) -> Option<bool> {
        if self.prefix != 0
            && input.len() >= self.prefix + self.suffix + 2
            && input.starts_with(&self.syntax[..self.prefix])
            && input.ends_with(&self.syntax[self.prefix..self.prefix + self.suffix])
        {
            let value = &input[self.prefix..input.len() - self.suffix];
            // Reuse the routing scanner's complete JSON string validator.
            let mut s = Scanner {
                input: value,
                pos: 0,
                model: None,
                stream: None,
                usage: None,
                usage_span: None,
                options_span: None,
                options_seen: false,
                end: 0,
                members: 0,
                need_model: false,
            };
            let span = s.string().ok()?;
            s.ws();
            if s.pos != value.len() {
                return None;
            }
            simdutf8::basic::from_utf8(value).ok()?;
            return Some(span.len() > 2);
        }
        let (text, span) = scan_text_delta(input)?;
        if let Some(span) = span {
            let suffix = input.len() - span.end;
            if span.start + suffix <= self.syntax.len() {
                self.syntax[..span.start].copy_from_slice(&input[..span.start]);
                self.syntax[span.start..span.start + suffix].copy_from_slice(&input[span.end..]);
                self.prefix = span.start;
                self.suffix = suffix;
            }
        }
        Some(text)
    }
}

fn scan_text_delta(input: &[u8]) -> Option<(bool, Option<Range<usize>>)> {
    let mut s = Scanner {
        input,
        pos: 0,
        model: None,
        stream: None,
        usage: None,
        usage_span: None,
        options_span: None,
        options_seen: false,
        end: 0,
        members: 0,
        need_model: false,
    };
    let mut span = None;
    let mut values = 0;
    let text = s.text_object(0, &mut span, &mut values)?;
    s.ws();
    if s.pos != input.len() {
        return None;
    }
    simdutf8::basic::from_utf8(input).ok()?;
    Some((text, if values == 1 { span } else { None }))
}
impl Scanner<'_> {
    // Root -> one choice -> delta. The small allowlists exclude every field
    // with additional scope/tool/usage semantics. Unknown shapes fall back.
    fn text_object(
        &mut self,
        level: usize,
        span: &mut Option<Range<usize>>,
        values: &mut u8,
    ) -> Option<bool> {
        self.consume(b'{').ok()?;
        let mut fields = 0u8;
        let mut text = false;
        self.ws();
        if self.input.get(self.pos) == Some(&b'}') {
            self.pos += 1;
            return Some(false);
        }
        loop {
            let key = self.string().ok()?;
            let key = &self.input[key.start + 1..key.end - 1];
            self.consume(b':').ok()?;
            self.ws();
            let bit = match (level, key) {
                (0, b"choices") | (1, b"delta") => 1,
                (2, b"content") => 2,
                (2, b"refusal") => 4,
                (
                    0,
                    b"id"
                    | b"object"
                    | b"created"
                    | b"model"
                    | b"system_fingerprint"
                    | b"service_tier",
                )
                | (1, b"index" | b"finish_reason" | b"logprobs")
                | (2, b"role") => 0,
                _ => return None,
            };
            if bit != 0 && fields & bit != 0 {
                return None;
            }
            fields |= bit;
            match (level, bit) {
                (0, 1) => {
                    self.consume(b'[').ok()?;
                    self.ws();
                    if self.input.get(self.pos) == Some(&b']') {
                        self.pos += 1;
                    } else {
                        text = self.text_object(1, span, values)?;
                        // More than one choice has mixed scope; use general parse.
                        self.consume(b']').ok()?;
                    }
                }
                (1, 1) => text = self.text_object(2, span, values)?,
                (2, 2 | 4) => {
                    *values += 1;
                    if self.input.get(self.pos) == Some(&b'n') {
                        self.literal(b"null").ok()?;
                    } else {
                        let value = self.string().ok()?;
                        text |= value.len() > 2;
                        *span = Some(value);
                    }
                }
                _ => {
                    // Numeric metadata must also fit the general SIMD parser.
                    // Complex/large numeric metadata is left to that parser;
                    // the routing scanner deliberately accepts wider numbers.
                    match self.input.get(self.pos) {
                        Some(b'"') => {
                            self.string().ok()?;
                        }
                        Some(b'n') => self.literal(b"null").ok()?,
                        Some(b't') => self.literal(b"true").ok()?,
                        Some(b'f') => self.literal(b"false").ok()?,
                        Some(b'-' | b'0'..=b'9') => {
                            let start = self.pos;
                            self.number().ok()?;
                            let raw = &self.input[start..self.pos];
                            if raw.len() > 15
                                || raw.iter().any(|b| !b.is_ascii_digit() && *b != b'-')
                            {
                                return None;
                            }
                        }
                        _ => return None,
                    }
                }
            }
            self.ws();
            match self.input.get(self.pos) {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Some(text);
                }
                _ => return None,
            }
        }
    }
}

pub fn scan<'a>(input: &'a [u8], path_model: Option<&'a str>) -> Result<Metadata<'a>> {
    scan_inner(input, path_model, false)
}

/// Select the explicit JSON model, or use the route's default when it is omitted.
pub fn model_or<'a>(input: &'a [u8], default: &'a str) -> Result<Cow<'a, str>> {
    let metadata = scan_inner(input, None, true)?;
    Ok(if metadata.model_span.is_some() {
        metadata.model
    } else {
        Cow::Borrowed(default)
    })
}

fn scan_inner<'a>(
    input: &'a [u8],
    path_model: Option<&'a str>,
    optional: bool,
) -> Result<Metadata<'a>> {
    simdutf8::basic::from_utf8(input).map_err(|_| invalid())?;
    let mut s = Scanner {
        input,
        pos: 0,
        model: None,
        stream: None,
        usage: None,
        usage_span: None,
        options_span: None,
        options_seen: false,
        end: 0,
        members: 0,
        need_model: path_model.is_none(),
    };
    s.object(0, ObjectKind::Root)?;
    s.ws();
    if s.pos != input.len() {
        return Err(invalid());
    }
    let model = if let Some(model) = path_model {
        Cow::Borrowed(model)
    } else if optional && s.model.is_none() {
        Cow::Borrowed("")
    } else {
        let span = s
            .model
            .clone()
            .ok_or_else(|| Error::Invalid("model is required".into()))?;
        let raw = &input[span.start + 1..span.end - 1];
        if memchr::memchr(b'\\', raw).is_some() {
            Cow::Owned(super::from_slice::<String>(&input[span])?)
        } else {
            Cow::Borrowed(std::str::from_utf8(raw).map_err(|_| invalid())?)
        }
    };
    if (model.is_empty() && !(optional && s.model.is_none())) || model.len() > 256 {
        return Err(Error::Invalid("model must have 1..=256 bytes".into()));
    }
    Ok(Metadata {
        model,
        stream: s.stream.as_ref().is_some_and(|(_, v)| *v),
        include_usage: s.usage.unwrap_or(false),
        model_span: s.model,
        usage_span: s.usage_span,
        options_span: s.options_span,
        stream_span: s.stream.map(|(r, _)| r),
        end: s.end,
        members: s.members,
    })
}
/// Share untouched Bytes slices and allocate only the tiny replacement literals.
/// The caller sets Content-Length to byte_len when streaming multiple segments.
pub fn rewrite(
    input: Bytes,
    meta: &Metadata<'_>,
    model: Option<&str>,
    stream: Option<bool>,
    limit: usize,
) -> Result<BufferChain> {
    let encoded = model
        .filter(|m| *m != meta.model.as_ref())
        .map(super::to_vec)
        .transpose()?
        .map(Bytes::from);
    rewrite_cached(input, meta, model.zip(encoded.as_ref()), stream, limit)
}
/// Reuses a startup-serialized model literal. The cached Bytes must be the JSON
/// encoding of its paired model string; this is an internal/trusted caller API.
/// Endpoint APIs may omit model. Validate the full JSON, preserve opaque fields,
/// replace a supplied model or insert the fixed model without building a DOM.
pub fn rewrite_optional_model(
    input: Bytes,
    model: &str,
    encoded: &Bytes,
    limit: usize,
) -> Result<BufferChain> {
    let meta = scan_inner(&input, None, true)?;
    if meta.model_span.is_some() {
        return rewrite_cached(input.clone(), &meta, Some((model, encoded)), None, limit);
    }
    let mut insert = Vec::with_capacity(encoded.len() + 9);
    if meta.members != 0 {
        insert.push(b',');
    }
    insert.extend_from_slice(b"\"model\":");
    insert.extend_from_slice(encoded);
    if input.len().saturating_add(insert.len()) > limit {
        return Err(Error::Limit("upstream request bytes"));
    }
    let end = meta.end;
    let mut chain = BufferChain::default();
    chain.push(input.slice(..end));
    chain.push(Bytes::from(insert));
    chain.push(input.slice(end..));
    Ok(chain)
}

pub fn rewrite_cached(
    input: Bytes,
    meta: &Metadata<'_>,
    model: Option<(&str, &Bytes)>,
    stream: Option<bool>,
    limit: usize,
) -> Result<BufferChain> {
    rewrite_cached_with_usage(input, meta, model, stream, false, limit)
}
/// Fuses model/stream/usage rewriting into one borrowed chain. No body gathering.
pub fn rewrite_cached_with_usage(
    input: Bytes,
    meta: &Metadata<'_>,
    model: Option<(&str, &Bytes)>,
    stream: Option<bool>,
    usage: bool,
    limit: usize,
) -> Result<BufferChain> {
    let mut patches: [Option<(Range<usize>, Bytes)>; 3] = [None, None, None];
    if let Some((_, encoded)) = model.filter(|(m, _)| *m != meta.model.as_ref()) {
        let span = meta
            .model_span
            .clone()
            .ok_or_else(|| Error::Invalid("model cannot be rewritten for this protocol".into()))?;
        patches[0] = Some((span, encoded.clone()));
    }
    if let Some(stream) = stream.filter(|s| *s != meta.stream) {
        let (range, replacement) = if let Some(range) = &meta.stream_span {
            (
                range.clone(),
                Bytes::from_static(if stream { b"true" } else { b"false" }),
            )
        } else {
            (
                meta.end..meta.end,
                Bytes::from_static(match (meta.members == 0, stream) {
                    (true, true) => b"\"stream\":true",
                    (true, false) => b"\"stream\":false",
                    (false, true) => b",\"stream\":true",
                    (false, false) => b",\"stream\":false",
                }),
            )
        };
        patches[1] = Some((range, replacement));
    }
    if usage && !meta.include_usage {
        patches[2] = Some(usage_patch(&input, meta));
    }
    if patches[2].is_some() {
        patches.sort_by_key(|p| p.as_ref().map_or(usize::MAX, |p| p.0.start));
    } else if patches[0].as_ref().map_or(usize::MAX, |p| p.0.start)
        > patches[1].as_ref().map_or(usize::MAX, |p| p.0.start)
    {
        patches.swap(0, 1);
    }
    let mut out = BufferChain::default();
    let mut offset = 0;
    let mut len = input.len();
    for (range, replacement) in patches.into_iter().flatten() {
        len = len - range.len() + replacement.len();
        out.push(input.slice(offset..range.start));
        out.push(replacement);
        offset = range.end;
    }
    if len > limit {
        return Err(Error::Limit("upstream request bytes"));
    }
    out.push(input.slice(offset..));
    Ok(out)
}

fn usage_patch(input: &Bytes, meta: &Metadata<'_>) -> (Range<usize>, Bytes) {
    if let Some(span) = &meta.usage_span {
        (span.clone(), Bytes::from_static(b"true"))
    } else if let Some(span) = &meta.options_span {
        if &input[span.clone()] == b"null" {
            (
                span.clone(),
                Bytes::from_static(br#"{"include_usage":true}"#),
            )
        } else {
            let end = span.end - 1;
            let empty = input[span.start + 1..end]
                .iter()
                .all(u8::is_ascii_whitespace);
            (
                end..end,
                Bytes::from_static(if empty {
                    br#""include_usage":true"#
                } else {
                    br#","include_usage":true"#
                }),
            )
        }
    } else {
        (
            meta.end..meta.end,
            Bytes::from_static(if meta.members == 0 {
                br#""stream_options":{"include_usage":true}"#
            } else {
                br#","stream_options":{"include_usage":true}"#
            }),
        )
    }
}
/// Force upstream usage with one splice, preserving unknown fields/number lexemes.
/// Only applies to OpenAI Chat's JSON grammar. Use the original scanned Bytes.
pub fn force_usage(input: Bytes, meta: &Metadata<'_>, limit: usize) -> Result<BufferChain> {
    if input.len() > limit {
        return Err(Error::Limit("upstream request bytes"));
    }
    if meta.include_usage {
        return Ok(input.into());
    }
    let (range, replacement) = usage_patch(&input, meta);
    if input.len() - range.len() + replacement.len() > limit {
        return Err(Error::Limit("upstream request bytes"));
    }
    let mut chain = BufferChain::default();
    chain.push(input.slice(..range.start));
    chain.push(replacement);
    chain.push(input.slice(range.end..));
    Ok(chain)
}

/// Validate the entire immutable JSON document, materializing only selected raw
/// spans. Pointer components are already RFC6901-decoded by the caller.
/// Ambiguous duplicate selected fields are rejected (including escaped aliases).
pub fn select<'a>(input: &'a [u8], paths: &[Vec<String>]) -> Result<Vec<Option<&'a [u8]>>> {
    if paths.len() > 64 || paths.iter().any(|p| p.len() > 64) {
        return Err(Error::Limit("JSON selection paths"));
    }
    simdutf8::basic::from_utf8(input).map_err(|_| invalid())?;
    let mut scanner = Scanner {
        input,
        pos: 0,
        model: None,
        stream: None,
        usage: None,
        usage_span: None,
        options_span: None,
        options_seen: false,
        end: 0,
        members: 0,
        need_model: false,
    };
    let mut spans = vec![None; paths.len()];
    let active: smallvec::SmallVec<[usize; 8]> = (0..paths.len()).collect();
    scanner.selected(0, 0, &active, paths, &mut spans)?;
    scanner.ws();
    if scanner.pos != input.len() {
        return Err(invalid());
    }
    Ok(spans
        .into_iter()
        .map(|s: Option<Range<usize>>| s.map(|r| &input[r]))
        .collect())
}
impl Scanner<'_> {
    fn selected(
        &mut self,
        depth: usize,
        level: usize,
        active: &[usize],
        paths: &[Vec<String>],
        spans: &mut [Option<Range<usize>>],
    ) -> Result<()> {
        if depth > 128 {
            return Err(Error::Limit("JSON selection depth"));
        }
        self.ws();
        let start = self.pos;
        if active.iter().all(|i| paths[*i].len() <= level) {
            self.value(depth)?;
        } else {
            match self.input.get(self.pos) {
                Some(b'{') => {
                    self.pos += 1;
                    self.ws();
                    let mut seen = 0u64;
                    if self.input.get(self.pos) == Some(&b'}') {
                        self.pos += 1;
                    } else {
                        loop {
                            let key = self.string()?;
                            self.consume(b':')?;
                            let raw = &self.input[key.start + 1..key.end - 1];
                            let decoded = if memchr::memchr(b'\\', raw).is_some()
                                && active.iter().any(|i| {
                                    paths[*i]
                                        .get(level)
                                        .is_some_and(|k| raw.len() <= k.len().saturating_mul(6))
                                }) {
                                Some(super::from_slice::<String>(&self.input[key.clone()])?)
                            } else {
                                None
                            };
                            let key = decoded.as_deref().map(str::as_bytes).unwrap_or(raw);
                            let next: smallvec::SmallVec<[usize; 8]> = active
                                .iter()
                                .copied()
                                .filter(|i| {
                                    paths[*i].get(level).is_some_and(|p| p.as_bytes() == key)
                                })
                                .collect();
                            let mask = next.iter().fold(0u64, |mask, i| mask | (1u64 << i));
                            if seen & mask != 0 {
                                return Err(Error::Invalid(
                                    "ambiguous duplicate JSON selection prefix".into(),
                                ));
                            }
                            seen |= mask;
                            if next.is_empty() {
                                self.value(depth + 1)?;
                            } else {
                                self.selected(depth + 1, level + 1, &next, paths, spans)?;
                            }
                            self.ws();
                            match self.input.get(self.pos) {
                                Some(b',') => self.pos += 1,
                                Some(b'}') => {
                                    self.pos += 1;
                                    break;
                                }
                                _ => return Err(invalid()),
                            }
                        }
                    }
                }
                Some(b'[') => {
                    self.pos += 1;
                    self.ws();
                    let mut index = 0usize;
                    if self.input.get(self.pos) == Some(&b']') {
                        self.pos += 1;
                    } else {
                        loop {
                            let next: smallvec::SmallVec<[usize; 8]> = active
                                .iter()
                                .copied()
                                .filter(|i| {
                                    paths[*i].get(level).is_some_and(|p| {
                                        (p == "0" || !p.starts_with('0'))
                                            && p.parse::<usize>() == Ok(index)
                                    })
                                })
                                .collect();
                            if next.is_empty() {
                                self.value(depth + 1)?;
                            } else {
                                self.selected(depth + 1, level + 1, &next, paths, spans)?;
                            }
                            index += 1;
                            self.ws();
                            match self.input.get(self.pos) {
                                Some(b',') => self.pos += 1,
                                Some(b']') => {
                                    self.pos += 1;
                                    break;
                                }
                                _ => return Err(invalid()),
                            }
                        }
                    }
                }
                _ => self.value(depth)?,
            }
        }
        for i in active.iter().copied().filter(|i| paths[*i].len() == level) {
            if spans[i].is_some() {
                return Err(Error::Invalid("ambiguous duplicate JSON selection".into()));
            }
            spans[i] = Some(start..self.pos);
        }
        Ok(())
    }
}

#[cfg(test)]
mod text_delta_tests {
    use super::*;
    #[test]
    fn text_delta_validates_strings_metadata_and_complete_document() {
        for (input, expected) in [
            (r#"{"choices":[{"delta":{"content":"hi"}}]}"#, Some(true)),
            (
                r#"{"choices":[{"delta":{"content":"","refusal":"no"}}]}"#,
                Some(true),
            ),
            (
                r#"{"choices":[{"delta":{"content":null,"role":"assistant"}}]}"#,
                Some(false),
            ),
            (r#"{"choices":[]}"#, Some(false)),
            (
                r#"{"choices":[{"delta":{"content":"\n\u4e16\u754c"}}],"id":"r","model":"m","created":1}"#,
                Some(true),
            ),
            (
                r#"{"choices":[{"delta":{"content":"hi","content":""}}]}"#,
                None,
            ),
            (
                r#"{"choices":[{"delta":{"content":"hi","tool_calls":[]}}]}"#,
                None,
            ),
            (
                r#"{"choices":[{"delta":{"reasoning_content":"thinking"}}]}"#,
                None,
            ),
            (r#"{"choices":[{"delta":{"con\u0074ent":"hi"}}]}"#, None),
            (
                r#"{"choices":[{"delta":{"content":"hi"}},{"delta":{"content":"b"}}]}"#,
                None,
            ),
            (
                r#"{"choices":[{"delta":{"content":"hi"}}],"usage":{}}"#,
                None,
            ),
            (
                r#"{"choices":[{"delta":{"content":"hi"}}],"error":null}"#,
                None,
            ),
            (r#"{"choices":[{"delta":{"content":"\uD800"}}]}"#, None),
            (r#"{"choices":[{"delta":{"content":"hi"}}],"id":01}"#, None),
            (
                r#"{"choices":[{"delta":{"content":"hi"}}],"id":1e999}"#,
                None,
            ),
            (
                r#"{"choices":[{"delta":{"content":"hi"}}],"id":999999999999999999999999999999}"#,
                None,
            ),
            (r#"{"choices":[{"delta":{"content":"hi"}}]} trailing"#, None),
        ] {
            assert_eq!(text_delta(input.as_bytes()), expected, "{input}");
        }
        assert_eq!(
            text_delta(b"{\"choices\":[{\"delta\":{\"content\":\"\xff\"}}]}"),
            None
        );
    }
}
