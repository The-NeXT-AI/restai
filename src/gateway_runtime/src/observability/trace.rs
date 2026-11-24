//! Strict W3C traceparent parsing and fresh child identities.
use serde::Serialize;

/// Validated W3C version-00 identity. Only traceparent is propagated, never
/// arbitrary baggage/tracestate. A fresh child span is generated per request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct TraceContext {
    pub trace_id: [u8; 16],
    pub span_id: [u8; 8],
    pub parent_span_id: Option<[u8; 8]>,
    pub sampled: bool,
}
impl TraceContext {
    pub fn from_parent(parent: Option<&str>) -> Option<Self> {
        use ring::rand::SecureRandom;
        let mut random = [0u8; 24];
        ring::rand::SystemRandom::new().fill(&mut random).ok()?;
        let mut trace_id: [u8; 16] = random[..16].try_into().ok()?;
        let span_id = random[16..].try_into().ok()?;
        let mut sampled = true;
        let mut parent_span_id = None;
        if let Some(parent) = parent.and_then(parse_parent) {
            trace_id = parent.0;
            parent_span_id = Some(parent.1);
            sampled = parent.2;
        }
        if trace_id.iter().all(|b| *b == 0) || span_id == [0; 8] {
            return None;
        }
        Some(Self {
            trace_id,
            span_id,
            parent_span_id,
            sampled,
        })
    }
    fn encode_header(&self, bytes: &mut [u8; 55]) {
        bytes[2] = b'-';
        bytes[35] = b'-';
        bytes[52] = b'-';
        hex_into(&self.trace_id, &mut bytes[3..35]);
        hex_into(&self.span_id, &mut bytes[36..52]);
        bytes[54] = if self.sampled { b'1' } else { b'0' };
    }
    pub fn header(&self) -> http::HeaderValue {
        let mut bytes = [b'0'; 55];
        self.encode_header(&mut bytes);
        // Allocate payload and reference count together so clones share it.
        http::HeaderValue::from_maybe_shared(bytes::Bytes::from_owner(bytes))
            .expect("hex traceparent")
    }
    /// The values have independent ranges and usual HeaderMap semantics, but
    /// share a single allocation (including through reqwest's map clones).
    pub(crate) fn header_with_length(
        &self,
        mut len: u64,
    ) -> (http::HeaderValue, http::HeaderValue) {
        let mut bytes = [b'0'; 75];
        let (trace, decimal) = bytes.split_at_mut(55);
        self.encode_header(trace.try_into().expect("55-byte traceparent"));
        let mut start = decimal.len();
        loop {
            start -= 1;
            decimal[start] = b'0' + (len % 10) as u8;
            len /= 10;
            if len == 0 {
                break;
            }
        }
        let bytes = bytes::Bytes::from_owner(bytes);
        (
            http::HeaderValue::from_maybe_shared(bytes.slice(55 + start..))
                .expect("decimal content length"),
            http::HeaderValue::from_maybe_shared(bytes.slice(..55)).expect("hex traceparent"),
        )
    }
}
pub(crate) fn hex_string(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    let hex = b"0123456789abcdef";
    for byte in input {
        out.push(char::from(hex[usize::from(byte >> 4)]));
        out.push(char::from(hex[usize::from(byte & 15)]));
    }
    out
}
pub(crate) fn hex_into(input: &[u8], out: &mut [u8]) {
    let hex = b"0123456789abcdef";
    for (v, pair) in input.iter().zip(out.chunks_exact_mut(2)) {
        pair[0] = hex[usize::from(v >> 4)];
        pair[1] = hex[usize::from(v & 15)];
    }
}
pub(crate) fn parse_parent(s: &str) -> Option<([u8; 16], [u8; 8], bool)> {
    let b = s.as_bytes();
    if b.len() != 55 || &b[..3] != b"00-" || b[35] != b'-' || b[52] != b'-' {
        return None;
    }
    let value = |v: u8| -> Option<u8> {
        match v {
            b'0'..=b'9' => Some(v - b'0'),
            b'a'..=b'f' => Some(v - b'a' + 10),
            _ => None,
        }
    };
    let mut trace = [0; 16];
    for (pair, out) in b[3..35].chunks_exact(2).zip(trace.iter_mut()) {
        *out = value(pair[0])? * 16 + value(pair[1])?;
    }
    let mut span = [0; 8];
    for (pair, out) in b[36..52].chunks_exact(2).zip(span.iter_mut()) {
        *out = value(pair[0])? * 16 + value(pair[1])?;
    }
    let flags = value(b[53])? * 16 + value(b[54])?;
    if trace == [0; 16] || span == [0; 8] {
        return None;
    }
    Some((trace, span, flags & 1 != 0))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hex_encoding_uses_one_allocation() {
        let bytes: Vec<u8> = (0..=255).collect();
        let expected: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex_string(&bytes), expected);
        let allocations = allocation_counter::measure(|| {
            std::hint::black_box(hex_string(&bytes));
        });
        assert_eq!(allocations.count_total, 1);
    }
    #[test]
    fn traceparent_is_strict_and_child_is_fresh() {
        let p = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        let t = TraceContext::from_parent(Some(p)).unwrap();
        assert_eq!(&t.header().as_bytes()[3..35], &p.as_bytes()[3..35]);
        assert_ne!(&t.header().as_bytes()[36..52], &p.as_bytes()[36..52]);
        assert!(parse_parent(&p.to_uppercase()).is_none());
        assert!(parse_parent("00-00000000000000000000000000000000-00f067aa0ba902b7-01").is_none());
    }
}

#[cfg(test)]
mod allocation_tests {
    use super::*;
    #[test]
    fn content_length_and_trace_share_one_allocation_without_changing_wire_values() {
        let trace = TraceContext {
            trace_id: [0xab; 16],
            span_id: [0xcd; 8],
            parent_span_id: None,
            sampled: true,
        };
        for len in [0, 1, 31, 1024, u64::MAX] {
            let (length, parent) = trace.header_with_length(len);
            assert_eq!(length, http::HeaderValue::from(len));
            assert_eq!(parent, trace.header());
        }
        let info = allocation_counter::measure(|| {
            for len in 1..=1000 {
                let (length, parent) = trace.header_with_length(len);
                std::hint::black_box((length.clone(), parent.clone(), length, parent));
            }
        });
        assert_eq!(info.count_total, 1000);
        let old = allocation_counter::measure(|| {
            for len in 1u64..=1000 {
                let (length, parent) = (http::HeaderValue::from(len), trace.header());
                std::hint::black_box((length.clone(), parent.clone(), length, parent));
            }
        });
        assert!(old.count_total > info.count_total);
    }
    #[test]
    fn traceparent_and_repeated_header_clones_share_one_owned_allocation() {
        for sampled in [false, true] {
            let trace = TraceContext {
                trace_id: [0xab; 16],
                span_id: [0xcd; 8],
                parent_span_id: None,
                sampled,
            };
            let value = trace.header();
            assert_eq!(
                value.to_str().unwrap(),
                format!(
                    "00-{}-{}-0{}",
                    "ab".repeat(16),
                    "cd".repeat(8),
                    u8::from(sampled)
                )
            );
            let clones = allocation_counter::measure(|| {
                for _ in 0..1000 {
                    std::hint::black_box(value.clone());
                }
            });
            assert_eq!(clones.count_total, 0);
            let allocations = allocation_counter::measure(|| {
                for _ in 0..1000 {
                    let value = trace.header();
                    let clone = value.clone();
                    std::hint::black_box((value, clone));
                }
            });
            assert_eq!(allocations.count_total, 1000);
        }
    }
}
