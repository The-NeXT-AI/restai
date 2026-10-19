//! Incremental SSE codec: LF/CRLF/CR, split UTF-8/BOM, multiline data, comments,
//! event/id/retry fields and bounded incomplete events. No full-stream buffering.
use crate::{Error, Result, buffer::BufferChain};
use bytes::{Bytes, BytesMut};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Event {
    pub event: Option<String>,
    pub data: Bytes,
    pub data_present: bool,
    pub id: Option<String>,
    pub retry: Option<u64>,
    pub comments: Vec<String>,
}
impl Event {
    pub fn data(data: impl Into<Bytes>) -> Self {
        Self {
            data: data.into(),
            data_present: true,
            ..Self::default()
        }
    }
    pub fn json(event: Option<&str>, value: &serde_json::Value) -> Result<Self> {
        Ok(Self {
            event: event.map(str::to_owned),
            data: Bytes::from(crate::json::to_vec(value)?),
            data_present: true,
            ..Self::default()
        })
    }
    pub fn serialized<T: serde::Serialize + ?Sized>(
        event: Option<&str>,
        value: &T,
    ) -> Result<Self> {
        Ok(Self {
            event: event.map(str::to_owned),
            data: Bytes::from(crate::json::to_vec(value)?),
            data_present: true,
            ..Self::default()
        })
    }
    /// Validate and count without constructing/dropping a temporary buffer chain.
    pub fn encoded_len(&self) -> Result<usize> {
        let valid = |s: &str| memchr::memchr3(b'\r', b'\n', 0, s.as_bytes()).is_none();
        let mut n = 1usize;
        for comment in &self.comments {
            if !valid(comment) {
                return Err(Error::Sse("newline in comment"));
            }
            n = n.saturating_add(comment.len() + 2);
        }
        for (field, value) in [("event", &self.event), ("id", &self.id)] {
            if let Some(value) = value {
                if !valid(value) {
                    return Err(Error::Sse("newline or NUL in metadata"));
                }
                n = n.saturating_add(field.len() + 3 + value.len());
            }
        }
        if let Some(retry) = self.retry {
            n = n.saturating_add(8 + retry.checked_ilog10().map_or(1, |n| n as usize + 1));
        }
        if memchr::memchr(b'\r', &self.data).is_some() {
            return Err(Error::Sse("CR in data must be normalized"));
        }
        if self.data_present || !self.data.is_empty() {
            n = n
                .saturating_add(self.data.len())
                .saturating_add(7)
                .saturating_add(6 * memchr::memchr_iter(b'\n', &self.data).count());
        }
        Ok(n)
    }
    /// Append the same wire representation as `encode` to a contiguous batch.
    /// Validation finishes before modifying `out`. This deliberately copies the
    /// payload once so many already-ready events can share one HTTP data frame.
    pub fn encode_into(&self, out: &mut BytesMut) -> Result<()> {
        let len = self.encoded_len()?;
        out.reserve(len);
        for comment in &self.comments {
            out.extend_from_slice(b":");
            out.extend_from_slice(comment.as_bytes());
            out.extend_from_slice(b"\n");
        }
        for (field, value) in [("event", &self.event), ("id", &self.id)] {
            if let Some(value) = value {
                out.extend_from_slice(field.as_bytes());
                out.extend_from_slice(b": ");
                out.extend_from_slice(value.as_bytes());
                out.extend_from_slice(b"\n");
            }
        }
        if let Some(retry) = self.retry {
            out.extend_from_slice(b"retry: ");
            out.extend_from_slice(retry.to_string().as_bytes());
            out.extend_from_slice(b"\n");
        }
        if self.data_present || !self.data.is_empty() {
            let mut start = 0;
            for end in memchr::memchr_iter(b'\n', &self.data) {
                out.extend_from_slice(b"data: ");
                out.extend_from_slice(&self.data[start..end]);
                out.extend_from_slice(b"\n");
                start = end + 1;
            }
            out.extend_from_slice(b"data: ");
            out.extend_from_slice(&self.data[start..]);
            out.extend_from_slice(b"\n");
        }
        out.extend_from_slice(b"\n");
        Ok(())
    }
    /// The payload is sliced, not concatenated into a second large allocation.
    pub fn encode(&self) -> Result<BufferChain> {
        fn valid(s: &str) -> bool {
            memchr::memchr3(b'\r', b'\n', 0, s.as_bytes()).is_none()
        }
        let mut out = BufferChain::default();
        for comment in &self.comments {
            if !valid(comment) {
                return Err(Error::Sse("newline in comment"));
            }
            out.push(Bytes::from(format!(":{comment}\n")));
        }
        for (field, value) in [("event", &self.event), ("id", &self.id)] {
            if let Some(value) = value {
                if !valid(value) {
                    return Err(Error::Sse("newline or NUL in metadata"));
                }
                out.push(Bytes::from(format!("{field}: {value}\n")));
            }
        }
        if let Some(retry) = self.retry {
            out.push(Bytes::from(format!("retry: {retry}\n")));
        }
        if memchr::memchr(b'\r', &self.data).is_some() {
            return Err(Error::Sse("CR in data must be normalized"));
        }
        if self.data_present || !self.data.is_empty() {
            let mut start = 0;
            for i in memchr::memchr_iter(b'\n', &self.data) {
                out.push(Bytes::from_static(b"data: "));
                out.push(self.data.slice(start..i));
                out.push(Bytes::from_static(b"\n"));
                start = i + 1;
            }
            out.push(Bytes::from_static(b"data: "));
            out.push(self.data.slice(start..));
            out.push(Bytes::from_static(b"\n"));
        }
        out.push(Bytes::from_static(b"\n"));
        Ok(out)
    }
}
#[derive(Debug)]
pub struct Decoder {
    line: BytesMut,
    data: BytesMut,
    single: Option<Bytes>,
    current: Event,
    max: usize,
    wire_size: usize,
    skip_lf: bool,
    first_line: bool,
    has_data: bool,
}
impl Decoder {
    pub fn new(max_event_bytes: usize) -> Self {
        Self {
            line: BytesMut::new(),
            data: BytesMut::new(),
            single: None,
            current: Event::default(),
            max: max_event_bytes,
            wire_size: 0,
            skip_lf: false,
            first_line: true,
            has_data: false,
        }
    }
    pub fn push(&mut self, input: &[u8]) -> Result<Vec<Event>> {
        let mut out = Vec::new();
        self.push_impl(input, None, &mut out)?;
        Ok(out)
    }
    /// Complete data lines borrow immutable transport Bytes; only fragmented or
    /// multiline data needs coalescing. Existing slice callers remain compatible.
    pub fn push_bytes(&mut self, input: Bytes) -> Result<Vec<Event>> {
        let mut out = Vec::new();
        self.push_bytes_into(input, &mut out)?;
        Ok(out)
    }
    pub fn push_bytes_into(&mut self, input: Bytes, out: &mut Vec<Event>) -> Result<()> {
        self.push_impl(&input, Some(&input), out)
    }
    fn push_impl(
        &mut self,
        input: &[u8],
        backing: Option<&Bytes>,
        out: &mut Vec<Event>,
    ) -> Result<()> {
        let mut offset = 0;
        while offset < input.len() {
            if self.skip_lf {
                self.skip_lf = false;
                if input[offset] == b'\n' {
                    offset += 1;
                    continue;
                }
            }
            let rest = &input[offset..];
            let end = memchr::memchr2(b'\r', b'\n', rest);
            let count = end.unwrap_or(rest.len());
            self.wire_size = self
                .wire_size
                .saturating_add(count + usize::from(end.is_some()));
            if self.wire_size > self.max {
                return Err(Error::Limit("SSE event bytes"));
            }
            offset += count;
            if let Some(end) = end {
                if self.line.is_empty() {
                    self.finish_line_bytes(
                        &rest[..count],
                        backing.map(|b| (b, offset - count)),
                        out,
                    )?;
                } else {
                    self.line.extend_from_slice(&rest[..count]);
                    let line = std::mem::take(&mut self.line).freeze();
                    self.finish_line_bytes(&line, Some((&line, 0)), out)?;
                }
                self.skip_lf = rest[end] == b'\r';
                offset += 1;
            } else {
                self.line.extend_from_slice(&rest[..count]);
            }
        }
        Ok(())
    }
    fn finish_line_bytes(
        &mut self,
        line: &[u8],
        backing: Option<(&Bytes, usize)>,
        out: &mut Vec<Event>,
    ) -> Result<()> {
        let mut text = simdutf8::basic::from_utf8(line).map_err(|_| Error::Sse("invalid UTF-8"))?;
        if self.first_line {
            self.first_line = false;
            text = text.strip_prefix('\u{feff}').unwrap_or(text);
        }
        if text.is_empty() {
            if self.has_data
                || !self.current.comments.is_empty()
                || self.current.id.is_some()
                || self.current.retry.is_some()
            {
                self.current.data = if let Some(single) = self.single.take() {
                    single
                } else {
                    std::mem::take(&mut self.data).freeze()
                };
                self.current.data_present = self.has_data;
                out.push(std::mem::take(&mut self.current));
            } else {
                self.current = Event::default();
            }
            self.has_data = false;
            self.wire_size = 0;
            return Ok(());
        }
        if let Some(comment) = text.strip_prefix(':') {
            self.current.comments.push(comment.to_owned());
            return Ok(());
        }
        let (field, value) = text.split_once(':').unwrap_or((text, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "data" => {
                if !self.has_data {
                    self.single = Some(if let Some((bytes, start)) = backing {
                        bytes.slice(start + line.len() - value.len()..start + line.len())
                    } else {
                        Bytes::copy_from_slice(value.as_bytes())
                    });
                } else {
                    if let Some(single) = self.single.take() {
                        self.data.extend_from_slice(&single);
                    }
                    self.data.extend_from_slice(b"\n");
                    self.data.extend_from_slice(value.as_bytes());
                }
                self.has_data = true;
            }
            "event" => self.current.event = Some(value.to_owned()),
            "id" if !value.contains('\0') => self.current.id = Some(value.to_owned()),
            "retry" if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) => {
                self.current.retry = value.parse().ok()
            }
            _ => {}
        }
        Ok(())
    }
    /// EOF does not implicitly dispatch an unterminated event. AI converters
    /// additionally verify protocol terminal markers through StreamDecoder::finish.
    pub fn finish(&mut self) -> Result<()> {
        if !self.line.is_empty() || self.has_data {
            return Err(Error::Sse("truncated event at EOF"));
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn flatten(e: &Event) -> Vec<u8> {
        e.encode().unwrap().into_iter().flatten().collect()
    }
    #[test]
    fn parses_every_possible_two_chunk_split() {
        let wire =
            "\u{feff}:beat\r\nevent: delta\r\nid: 7\r\nretry: 42\r\ndata: 你\r\ndata: 好\r\n\r\n";
        for i in 0..=wire.len() {
            let mut d = Decoder::new(1024);
            let mut events = d.push(&wire.as_bytes()[..i]).unwrap();
            events.extend(d.push(&wire.as_bytes()[i..]).unwrap());
            d.finish().unwrap();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].data, "你\n好");
            assert_eq!(events[0].event.as_deref(), Some("delta"));
            assert_eq!(events[0].retry, Some(42));
        }
    }
    #[test]
    fn one_byte_chunks_and_cr_delimiters() {
        let mut d = Decoder::new(1024);
        let mut events = Vec::new();
        for b in b"data: x\r\rdata: y\n\n" {
            events.extend(d.push(&[*b]).unwrap());
        }
        assert_eq!(events.len(), 2);
        assert_eq!(events[1].data, "y");
    }
    #[test]
    fn roundtrip_and_zero_copy_payload() {
        let e = Event::data(Bytes::from_static(b"one\ntwo"));
        let mut d = Decoder::new(1024);
        assert_eq!(d.push(&flatten(&e)).unwrap()[0], e);
    }
    #[test]
    fn enforces_limit_and_rejects_truncated_eof() {
        assert!(Decoder::new(4).push(b"data: hello").is_err());
        let mut d = Decoder::new(100);
        d.push(b"data: hi\n").unwrap();
        assert!(d.finish().is_err());
        assert!(
            Event {
                event: Some("x\ndata: injected".into()),
                ..Event::default()
            }
            .encode()
            .is_err()
        );
    }
}

#[cfg(test)]
mod metadata_tests {
    use super::*;
    #[test]
    fn metadata_only_events_never_become_data_messages() {
        let mut d = Decoder::new(1024);
        let events = d.push(b"id: x\nretry: 1\n\n: ping\n\ndata:\n\n").unwrap();
        assert_eq!(events.len(), 3);
        assert!(!events[0].data_present);
        assert!(!events[1].data_present);
        assert!(events[2].data_present);
        let wire: Vec<u8> = events[0].encode().unwrap().into_iter().flatten().collect();
        assert!(!String::from_utf8(wire).unwrap().contains("data:"));
    }
    #[test]
    fn invalid_utf8_and_nul_ids_are_handled() {
        let mut d = Decoder::new(1024);
        assert!(d.push(b"data: \xff\n\n").is_err());
        let mut d = Decoder::new(1024);
        let e = d.push(b"id: bad\0id\ndata: hi\n\n").unwrap();
        assert_eq!(e[0].id, None);
    }
}

#[cfg(test)]
mod contiguous_encoding_tests {
    use super::*;

    #[test]
    fn contiguous_encoding_matches_shared_chains_and_encoded_length() {
        let payloads = ["", "hello", "\n", "one\ntwo\n", "你好🌏\nnext", "a\nb\nc"];
        for payload in payloads {
            for metadata in [false, true] {
                for present in [false, true] {
                    let event = Event {
                        data: Bytes::copy_from_slice(payload.as_bytes()),
                        data_present: present,
                        event: metadata.then(|| "delta".into()),
                        id: metadata.then(|| "7".into()),
                        retry: metadata.then_some(u64::MAX),
                        comments: if metadata {
                            vec!["".into(), "keepalive".into()]
                        } else {
                            Vec::new()
                        },
                    };
                    let expected: Vec<u8> = event.encode().unwrap().into_iter().flatten().collect();
                    let mut output = BytesMut::from(&b"prefix:"[..]);
                    event.encode_into(&mut output).unwrap();
                    assert_eq!(&output[..7], b"prefix:");
                    assert_eq!(&output[7..], expected);
                    assert_eq!(output.len() - 7, event.encoded_len().unwrap());
                }
            }
        }
        // Exercise metadata lengths and payload newline positions, not just fixed fixtures.
        for index in 0..256 {
            let event = Event {
                id: Some(index.to_string()),
                retry: Some(index),
                comments: vec![format!("case {index}")],
                ..Event::data(Bytes::from(format!(
                    "{}\n{}",
                    "x".repeat(index as usize),
                    "你".repeat(index as usize % 19)
                )))
            };
            let mut output = BytesMut::new();
            event.encode_into(&mut output).unwrap();
            assert_eq!(output.len(), event.encoded_len().unwrap());
            assert_eq!(
                output.as_ref(),
                event
                    .encode()
                    .unwrap()
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn invalid_event_does_not_partially_modify_a_batch() {
        for event in [
            Event {
                comments: vec!["bad\ncomment".into()],
                ..Event::default()
            },
            Event {
                event: Some("bad\revent".into()),
                ..Event::default()
            },
            Event {
                id: Some("bad\0id".into()),
                ..Event::default()
            },
            Event::data("bad\rdata"),
        ] {
            let mut output = BytesMut::from(&b"previous event\n\n"[..]);
            let original = output.clone();
            assert!(event.encode_into(&mut output).is_err());
            assert_eq!(output, original);
            assert!(event.encode().is_err());
        }
    }
}
