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
    pub fn header(&self) -> http::HeaderValue {
        let mut bytes = [b'0'; 55];
        bytes[2] = b'-';
        bytes[35] = b'-';
        bytes[52] = b'-';
        hex_into(&self.trace_id, &mut bytes[3..35]);
        hex_into(&self.span_id, &mut bytes[36..52]);
        bytes[54] = if self.sampled { b'1' } else { b'0' };
        http::HeaderValue::from_bytes(&bytes).expect("hex traceparent")
    }
}
fn hex_into(input: &[u8], out: &mut [u8]) {
    let hex = b"0123456789abcdef";
    for (v, pair) in input.iter().zip(out.chunks_exact_mut(2)) {
        pair[0] = hex[usize::from(v >> 4)];
        pair[1] = hex[usize::from(v & 15)];
    }
}
fn parse_parent(s: &str) -> Option<([u8; 16], [u8; 8], bool)> {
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
    fn traceparent_is_strict_and_child_is_fresh() {
        let p = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        let t = TraceContext::from_parent(Some(p)).unwrap();
        assert_eq!(&t.header().as_bytes()[3..35], &p.as_bytes()[3..35]);
        assert_ne!(&t.header().as_bytes()[36..52], &p.as_bytes()[36..52]);
        assert!(parse_parent(&p.to_uppercase()).is_none());
        assert!(parse_parent("00-00000000000000000000000000000000-00f067aa0ba902b7-01").is_none());
    }
}
