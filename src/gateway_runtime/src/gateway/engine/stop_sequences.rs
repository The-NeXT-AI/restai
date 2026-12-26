//! Apply client stop sequences when the selected upstream has no stop field.
use crate::{
    Result,
    protocol::{Completion, Content, Delta, StopReason, StreamDecoder},
    sse::Event,
};

use serde_json::Value;
use std::collections::VecDeque;

struct Segment {
    text: String,
    logprobs: Vec<Value>,
}

impl Segment {
    fn delta(self) -> Delta {
        if self.logprobs.is_empty() {
            Delta::Text(self.text)
        } else {
            Delta::TextWithLogprobs {
                text: self.text,
                logprobs: self.logprobs,
            }
        }
    }

    fn content(self) -> Content {
        if self.logprobs.is_empty() {
            Content::Text(self.text)
        } else {
            Content::TextWithLogprobs {
                text: self.text,
                logprobs: self.logprobs,
            }
        }
    }
}

pub(super) struct StopSequences {
    sequences: Vec<String>,
    pending: String,
    // End offsets count UTF-8 bytes. A token can end inside a Unicode scalar.
    probabilities: VecDeque<(usize, usize, Value)>,
    emitted: usize,
    matched: bool,
    saw_tool: bool,
}

impl StopSequences {
    pub(super) fn new(sequences: Vec<String>) -> Self {
        Self {
            sequences,
            pending: String::new(),
            probabilities: VecDeque::new(),
            emitted: 0,
            matched: false,
            saw_tool: false,
        }
    }

    fn text(&mut self, text: &str, logprobs: Vec<Value>) -> Option<Segment> {
        if self.matched {
            return None;
        }
        let base = self.emitted + self.pending.len();
        if !logprobs.is_empty() {
            let mut cursor = 0;
            let mark = self.probabilities.len();
            for token in logprobs {
                let rest = &text.as_bytes()[cursor..];
                let len = if let Some(bytes) = token["bytes"].as_array().filter(|b| !b.is_empty()) {
                    if bytes.len() <= rest.len()
                        && bytes
                            .iter()
                            .zip(rest)
                            .all(|(n, b)| n.as_u64() == Some(*b as u64))
                    {
                        bytes.len()
                    } else {
                        0
                    }
                } else {
                    token["token"]
                        .as_str()
                        .filter(|s| rest.starts_with(s.as_bytes()))
                        .map_or(0, str::len)
                };
                if len == 0 {
                    // No reliable alignment. Never attach unverified tokens to a
                    // shortened answer, even when the provider omits byte data.
                    self.probabilities.truncate(mark);
                    break;
                }
                cursor += len;
                self.probabilities
                    .push_back((base + cursor - len, base + cursor, token));
            }
        }
        self.pending.push_str(text);
        if let Some((_, end)) = self
            .sequences
            .iter()
            .filter_map(|stop| {
                self.pending
                    .find(stop)
                    .map(|start| (start + stop.len(), start))
            })
            .min()
        {
            self.pending.truncate(end);
            self.matched = true;
            let segment = self.drain(end);
            self.probabilities.clear();
            return segment;
        }
        let largest = self.sequences.iter().map(String::len).max().unwrap_or(0);
        let start = self.pending.len().saturating_sub(largest.saturating_sub(1));
        let end = (start..self.pending.len())
            .find(|&i| {
                self.pending.is_char_boundary(i)
                    && self
                        .sequences
                        .iter()
                        .any(|stop| stop.starts_with(&self.pending[i..]))
            })
            .unwrap_or(self.pending.len());
        // A pending prefix can start in the middle of a token. Until it
        // matches, retain that whole token so a later mismatch still emits
        // the text and its probability in the same event.
        let mut safe = end;
        for &(start, finish, _) in self.probabilities.iter().rev() {
            if finish <= self.emitted + safe {
                break;
            }
            if start < self.emitted + safe {
                safe = start - self.emitted;
                while safe > 0 && !self.pending.is_char_boundary(safe) {
                    safe -= 1;
                }
            }
        }
        self.drain(safe)
    }

    fn drain(&mut self, end: usize) -> Option<Segment> {
        if end == 0 {
            return None;
        }
        let rest = self.pending.split_off(end);
        let text = std::mem::replace(&mut self.pending, rest);
        self.emitted += end;
        let mut logprobs = Vec::new();
        while self
            .probabilities
            .front()
            .is_some_and(|(_, end, _)| *end <= self.emitted)
        {
            logprobs.push(self.probabilities.pop_front().unwrap().2);
        }
        Some(Segment { text, logprobs })
    }

    pub(super) fn complete(mut self, completion: &mut Completion) {
        let mut kept = Vec::with_capacity(completion.content.len());
        for part in std::mem::take(&mut completion.content) {
            match part {
                part @ (Content::Text(_) | Content::TextWithLogprobs { .. }) => {
                    let segment = match part {
                        Content::Text(text) => self.text(&text, Vec::new()),
                        Content::TextWithLogprobs { text, logprobs } => self.text(&text, logprobs),
                        _ => unreachable!(),
                    };
                    if let Some(segment) = segment {
                        kept.push(segment.content());
                    }
                    if self.matched && !self.saw_tool {
                        completion.reason = StopReason::Stop;
                        break;
                    }
                }
                part => {
                    if let Some(segment) = self.drain(self.pending.len()) {
                        kept.push(segment.content());
                    }
                    if matches!(part, Content::ToolCall { .. }) {
                        self.saw_tool = true;
                        kept.push(part);
                    } else if !self.matched {
                        kept.push(part);
                    }
                }
            }
        }
        if let Some(segment) = self.drain(self.pending.len()) {
            kept.push(segment.content());
        }
        completion.content = kept;
    }

    fn deltas(&mut self, input: Vec<Delta>) -> Vec<Delta> {
        let mut out = Vec::with_capacity(input.len());
        for delta in input {
            match delta {
                Delta::Text(text) => {
                    if let Some(segment) = self.text(&text, Vec::new()) {
                        out.push(segment.delta());
                    }
                }
                Delta::TextWithLogprobs { text, logprobs } => {
                    if let Some(segment) = self.text(&text, logprobs) {
                        out.push(segment.delta());
                    }
                }
                Delta::Usage(_) | Delta::Heartbeat | Delta::OpenaiMetadata(_) => out.push(delta),
                Delta::Finish(_) if self.matched && !self.saw_tool => {
                    out.push(Delta::Finish(StopReason::Stop))
                }
                Delta::Finish(_) if self.matched => out.push(delta),
                Delta::ToolStart { .. } if !self.matched || self.saw_tool => {
                    self.flush(&mut out);
                    self.saw_tool = true;
                    out.push(delta);
                }
                Delta::ToolArguments { .. } if self.saw_tool => out.push(delta),
                Delta::End => {
                    self.flush(&mut out);
                    out.push(Delta::End);
                }
                _ if self.matched => {}
                delta => {
                    self.flush(&mut out);
                    out.push(delta);
                }
            }
        }
        out
    }

    fn flush(&mut self, out: &mut Vec<Delta>) {
        if let Some(segment) = self.drain(self.pending.len()) {
            out.push(segment.delta());
        }
    }
}

pub(super) struct Decoder {
    pub upstream: Box<dyn StreamDecoder>,
    pub stop: StopSequences,
}

impl StreamDecoder for Decoder {
    fn decode(&mut self, event: Event) -> Result<Vec<Delta>> {
        let deltas = self.upstream.decode(event)?;
        Ok(self.stop.deltas(deltas))
    }
    fn finish(&mut self) -> Result<Vec<Delta>> {
        let deltas = self.upstream.finish()?;
        Ok(self.stop.deltas(deltas))
    }
    fn enable_content_observation(&mut self) {
        self.upstream.enable_content_observation();
    }
    fn has_content(&self) -> bool {
        self.upstream.has_content()
    }
    fn enable_usage_observation(&mut self) -> bool {
        self.upstream.enable_usage_observation()
    }
    fn take_usage_observation(&mut self) -> Option<(&crate::billing::BillingRecord, Result<bool>)> {
        self.upstream.take_usage_observation()
    }
    fn enable_billing(&mut self) -> bool {
        self.upstream.enable_billing()
    }
    fn billing(&self) -> Option<&crate::billing::BillingRecord> {
        self.upstream.billing()
    }
    fn billing_complete(&self) -> bool {
        self.upstream.billing_complete()
    }
    fn is_complete(&self) -> bool {
        self.upstream.is_complete()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stop_matches_across_utf8_chunks_and_preserves_reported_usage() {
        let mut stop = StopSequences::new(vec!["结束".into(), "end".into()]);
        let deltas = stop.deltas(vec![
            Delta::Text("天气结".into()),
            Delta::Text("束ignored".into()),
            Delta::ToolStart {
                index: 0,
                id: "id".into(),
                name: "test".into(),
                thought_signature: None,
            },
            Delta::Usage(crate::protocol::Usage::new(10, 3)),
            Delta::Finish(StopReason::ToolCalls),
            Delta::End,
        ]);
        assert!(
            matches!(deltas.as_slice(), [Delta::Text(text), Delta::Usage(_), Delta::Finish(StopReason::Stop), Delta::End] if text == "天气")
        );
    }

    #[test]
    fn partial_token_is_delayed_and_hidden_suffix_is_never_copied() {
        let token = |t: &str| Delta::TextWithLogprobs {
            text: t.into(),
            logprobs: vec![serde_json::json!({"token":t,"logprob":-0.2})],
        };
        let mut stop = StopSequences::new(vec!["done".into()]);
        assert!(stop.deltas(vec![token("wordo")]).is_empty());
        let out = stop.deltas(vec![token("not")]);
        assert!(
            matches!(&out[..], [Delta::TextWithLogprobs { text, logprobs }] if text=="wordonot" && logprobs.len()==2)
        );
        let mut stop = StopSequences::new(vec!["done".into()]);
        let out = stop.deltas(vec![token("wordo"), token("ne secret"), token("tail")]);
        assert!(matches!(&out[..], [Delta::Text(t)] if t=="wor"));
    }

    #[test]
    fn partial_stop_is_delivered_before_finish() {
        let mut stop = StopSequences::new(vec!["done".into()]);
        let deltas = stop.deltas(vec![
            Delta::Text("do".into()),
            Delta::Finish(StopReason::Stop),
            Delta::End,
        ]);
        assert!(
            matches!(deltas.as_slice(), [Delta::Text(text), Delta::Finish(StopReason::Stop), Delta::End] if text == "do")
        );
    }
}
