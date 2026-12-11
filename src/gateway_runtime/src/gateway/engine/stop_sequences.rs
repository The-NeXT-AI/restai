//! Apply client stop sequences when the selected upstream has no stop field.
use crate::{
    Result,
    protocol::{Completion, Content, Delta, StopReason, StreamDecoder},
    sse::Event,
};

pub(super) struct StopSequences {
    sequences: Vec<String>,
    pending: String,
    matched: bool,
    saw_tool: bool,
}

impl StopSequences {
    pub(super) fn new(sequences: Vec<String>) -> Self {
        Self { sequences, pending: String::new(), matched: false, saw_tool: false }
    }

    fn text(&mut self, text: &str) -> String {
        if self.matched {
            return String::new();
        }
        self.pending.push_str(text);
        if let Some((_, end)) = self.sequences.iter()
            .filter_map(|stop| self.pending.find(stop).map(|start| (start + stop.len(), start)))
            .min()
        {
            self.pending.truncate(end);
            self.matched = true;
            return std::mem::take(&mut self.pending);
        }
        // Only a proper prefix of a stop sequence can match across the next chunk.
        let largest = self.sequences.iter().map(String::len).max().unwrap_or(0);
        let start = self.pending.len().saturating_sub(largest.saturating_sub(1));
        let end = (start..self.pending.len()).find(|&i| {
            self.pending.is_char_boundary(i)
                && self.sequences.iter().any(|stop| stop.starts_with(&self.pending[i..]))
        }).unwrap_or(self.pending.len());
        let rest = self.pending.split_off(end);
        std::mem::replace(&mut self.pending, rest)
    }

    pub(super) fn complete(mut self, completion: &mut Completion) {
        let mut kept = Vec::with_capacity(completion.content.len());
        for part in std::mem::take(&mut completion.content) {
            match part {
                Content::Text(text) => {
                    let text = self.text(&text);
                    if !text.is_empty() {
                        kept.push(Content::Text(text));
                    }
                    if self.matched && !self.saw_tool {
                        completion.reason = StopReason::Stop;
                        break;
                    }
                }
                part => {
                    if !self.pending.is_empty() {
                        kept.push(Content::Text(std::mem::take(&mut self.pending)));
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
        if !self.pending.is_empty() {
            kept.push(Content::Text(self.pending));
        }
        completion.content = kept;
    }

    fn deltas(&mut self, input: Vec<Delta>) -> Vec<Delta> {
        let mut out = Vec::with_capacity(input.len());
        for delta in input {
            match delta {
                Delta::Text(text) => {
                    let text = self.text(&text);
                    if !text.is_empty() {
                        out.push(Delta::Text(text));
                    }
                }
                Delta::Usage(_) | Delta::Heartbeat => out.push(delta),
                Delta::Finish(_) if self.matched && !self.saw_tool => out.push(Delta::Finish(StopReason::Stop)),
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
        if !self.pending.is_empty() {
            out.push(Delta::Text(std::mem::take(&mut self.pending)));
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
            Delta::ToolStart { index: 0, id: "id".into(), name: "test".into(), thought_signature: None },
            Delta::Usage(crate::protocol::Usage::new(10, 3)),
            Delta::Finish(StopReason::ToolCalls),
            Delta::End,
        ]);
        assert!(matches!(deltas.as_slice(), [Delta::Text(text), Delta::Usage(_), Delta::Finish(StopReason::Stop), Delta::End] if text == "天气"));
    }

    #[test]
    fn partial_stop_is_delivered_before_finish() {
        let mut stop = StopSequences::new(vec!["done".into()]);
        let deltas = stop.deltas(vec![Delta::Text("do".into()), Delta::Finish(StopReason::Stop), Delta::End]);
        assert!(matches!(deltas.as_slice(), [Delta::Text(text), Delta::Finish(StopReason::Stop), Delta::End] if text == "do"));
    }
}
