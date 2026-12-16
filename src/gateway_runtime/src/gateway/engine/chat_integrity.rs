//! Observe reverse-federated Chat Completions without rewriting provider SSE.
use crate::{buffer::BufferChain, sse};
use bytes::Bytes;
use serde::Deserialize;
use std::collections::BTreeSet;

#[derive(Deserialize)]
struct Request {
    n: Option<usize>,
}

pub(super) fn candidates(chain: &BufferChain) -> usize {
    let mut parts = chain.segments();
    let first = parts.next().unwrap_or_default();
    let joined;
    let body = if chain.len() > 1 {
        joined = chain.segments().flatten().copied().collect::<Vec<_>>();
        &joined[..]
    } else {
        first
    };
    serde_json::from_slice::<Request>(body)
        .ok()
        .and_then(|r| r.n)
        .unwrap_or(1)
        .max(1)
}

#[derive(Deserialize)]
struct Chunk {
    error: Option<serde::de::IgnoredAny>,
    #[serde(rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    choices: Vec<Choice>,
}

#[derive(Deserialize)]
struct Choice {
    index: Option<usize>,
    finish_reason: Option<String>,
}

pub(super) struct Check {
    decoder: sse::Decoder,
    events: Vec<sse::Event>,
    expected: usize,
    finished: BTreeSet<usize>,
    error: bool,
    done: bool,
    invalid: bool,
}

impl Check {
    pub(super) fn new(expected: usize, limit: usize) -> Self {
        Self {
            decoder: sse::Decoder::new(limit),
            events: Vec::new(),
            expected,
            finished: BTreeSet::new(),
            error: false,
            done: false,
            invalid: false,
        }
    }

    pub(super) fn push(&mut self, data: Bytes) {
        if self
            .decoder
            .push_bytes_into(data, &mut self.events)
            .is_err()
        {
            self.invalid = true;
        }
        for event in self.events.drain(..) {
            if event.event.as_deref() == Some("error") {
                self.error = true;
                continue;
            }
            let data = event.data.trim_ascii();
            if data.is_empty() {
                continue;
            }
            self.invalid |= self.done;
            if data == b"[DONE]" {
                self.done = true;
                continue;
            }
            let Ok(chunk) = serde_json::from_slice::<Chunk>(data) else {
                self.invalid = true;
                continue;
            };
            self.error |= chunk.error.is_some() || chunk.kind.as_deref() == Some("error");
            for choice in chunk.choices {
                let index = choice
                    .index
                    .unwrap_or(if self.expected == 1 { 0 } else { usize::MAX });
                if index >= self.expected || self.finished.contains(&index) {
                    self.invalid = true;
                    continue;
                }
                if let Some(reason) = choice.finish_reason.filter(|s| !s.trim().is_empty()) {
                    self.error |= reason == "error";
                    self.finished.insert(index);
                }
            }
        }
    }

    pub(super) fn failure(&mut self, request_id: u64) -> Option<&'static str> {
        self.invalid |= self.decoder.finish().is_err();
        let reason = if self.error {
            "upstream_error_event"
        } else if self.invalid {
            "invalid_chat_stream"
        } else if self.finished.len() != self.expected {
            "missing_finish_reason"
        } else if !self.done {
            "missing_done"
        } else {
            return None;
        };
        tracing::warn!(
            request_id,
            reason,
            done = self.done,
            error_event = self.error,
            finished = self.finished.len(),
            expected = self.expected,
            "chat stream integrity failure"
        );
        Some(reason)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(n: usize, wire: &str) -> Option<&'static str> {
        let mut check = Check::new(n, 4096);
        for byte in wire.as_bytes() {
            check.push(Bytes::copy_from_slice(&[*byte]));
        }
        check.failure(1)
    }

    const STOP: &str = "data: {\"choices\":[{\"index\":0,\"finish_reason\":\"stop\"}]}\n\n";
    const DONE: &str = "data: [DONE]\n\n";

    #[test]
    fn errors_survive_done() {
        for event in [
            "event: error\ndata: oops\n\n",
            "data: {\"error\":{\"message\":\"oops\"}}\n\n",
            "data: {\"type\":\"error\"}\n\n",
        ] {
            assert_eq!(
                check(1, &format!("{STOP}{event}{DONE}")),
                Some("upstream_error_event")
            );
            assert_eq!(check(1, event), Some("upstream_error_event"));
        }
    }

    #[test]
    fn every_requested_candidate_must_finish() {
        let mut chain = BufferChain::default();
        chain.push(Bytes::from_static(b"{\"n\":"));
        chain.push(Bytes::from_static(b"2}"));
        assert_eq!(candidates(&chain), 2);
        let second = "data: {\"choices\":[{\"index\":1,\"finish_reason\":\"length\"}]}\r\n\r\n";
        assert_eq!(
            check(2, &format!("{STOP}{DONE}")),
            Some("missing_finish_reason")
        );
        assert_eq!(
            check(
                2,
                &format!("{second}{STOP}data: {{\"choices\":[]}}\n\n{DONE}")
            ),
            None
        );
        assert_eq!(check(1, STOP), Some("missing_done"));
        assert_eq!(check(1, &format!("{STOP}{DONE}")), None);
        assert_eq!(
            check(1, &format!("{STOP}{DONE}{STOP}")),
            Some("invalid_chat_stream")
        );
    }
}
