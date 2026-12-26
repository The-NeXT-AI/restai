//! Response-side semantics for source and target dialects with different controls.
use crate::{
    Error, Result,
    protocol::{Completion, Content, Delta, StopReason, StreamDecoder, StreamEncoder},
    sse::Event,
};
use serde_json::Value;

#[derive(Clone, Default)]
pub(super) struct Options {
    pub context: crate::protocol::ResponseContext,
    pub legacy_chat: bool,
    pub serial_tools: bool,
    pub validate_json: bool,
}

fn json_object(text: &str) -> Result<&str> {
    let text = text.trim();
    let text = text
        .strip_prefix("```json")
        .or_else(|| text.strip_prefix("```"))
        .and_then(|body| body.strip_suffix("```"))
        .map(str::trim)
        .unwrap_or(text);
    if !crate::json::from_str::<Value>(text).is_ok_and(|value| value.is_object()) {
        return Err(Error::Protocol(
            "upstream final answer is not a JSON object".into(),
        ));
    }
    Ok(text)
}

impl Options {
    pub(super) fn complete(&self, completion: &mut Completion) -> Result<()> {
        if self.serial_tools {
            let mut have_tool = false;
            completion.content.retain(|part| {
                !matches!(part, Content::ToolCall { .. })
                    || !std::mem::replace(&mut have_tool, true)
            });
        }
        if self.validate_json
            && completion.reason == StopReason::Stop
            && !completion
                .content
                .iter()
                .any(|part| matches!(part, Content::Refusal(_)))
        {
            let mut response = String::new();
            for part in &completion.content {
                if let Content::Text(text) = part {
                    response.push_str(text);
                }
            }
            let mut answer = Some(json_object(&response)?.to_owned());
            completion.content.retain_mut(|part| {
                if let Content::Text(text) = part {
                    if let Some(answer) = answer.take() {
                        *text = answer;
                    } else {
                        return false;
                    }
                }
                true
            });
        }
        Ok(())
    }
}

pub(super) fn legacy_chat(value: &mut Value) {
    if let Some(choices) = value.get_mut("choices").and_then(Value::as_array_mut) {
        for choice in choices {
            if choice["finish_reason"] == "tool_calls" {
                choice["finish_reason"] = Value::String("function_call".into());
            }
            for kind in ["message", "delta"] {
                if let Some(message) = choice.get_mut(kind).and_then(Value::as_object_mut)
                    && let Some(Value::Array(mut calls)) = message.remove("tool_calls")
                    && let Some(function) =
                        calls.first_mut().and_then(|call| call.get_mut("function"))
                {
                    message.insert("function_call".into(), function.take());
                }
            }
        }
    }
}

pub(super) struct Decoder {
    upstream: Box<dyn StreamDecoder>,
    options: Options,
    first_tool: Option<usize>,
    text: String,
    refused: bool,
    max: usize,
}

impl Decoder {
    pub(super) fn new(upstream: Box<dyn StreamDecoder>, options: Options, max: usize) -> Self {
        Self {
            upstream,
            options,
            first_tool: None,
            text: String::new(),
            refused: false,
            max,
        }
    }

    fn transform(&mut self, input: Vec<Delta>) -> Result<Vec<Delta>> {
        let mut out = Vec::with_capacity(input.len());
        for delta in input {
            match delta {
                Delta::Text(text) if self.options.validate_json => {
                    if self.text.len().saturating_add(text.len()) > self.max {
                        return Err(Error::UpstreamLimit("JSON fallback output"));
                    }
                    self.text.push_str(&text);
                }
                Delta::Refusal(_) if self.options.validate_json => {
                    self.refused = true;
                    out.push(delta);
                }
                Delta::Finish(reason) if self.options.validate_json => {
                    let text = std::mem::take(&mut self.text);
                    let text = if reason == StopReason::Stop && !self.refused {
                        json_object(&text)?
                    } else {
                        &text
                    };
                    if !text.is_empty() {
                        out.push(Delta::Text(text.to_owned()));
                    }
                    out.push(Delta::Finish(reason));
                }
                Delta::ToolStart { index, .. } if self.options.serial_tools => {
                    if self.first_tool.is_none() {
                        self.first_tool = Some(index);
                        out.push(delta);
                    }
                }
                Delta::ToolArguments { index, .. }
                    if self.options.serial_tools && self.first_tool != Some(index) => {}
                _ => out.push(delta),
            }
        }
        Ok(out)
    }
}

impl StreamDecoder for Decoder {
    fn decode(&mut self, event: Event) -> Result<Vec<Delta>> {
        let input = self.upstream.decode(event)?;
        self.transform(input)
    }
    fn finish(&mut self) -> Result<Vec<Delta>> {
        let input = self.upstream.finish()?;
        self.transform(input)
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

pub(super) struct LegacyEncoder(pub Box<dyn StreamEncoder>);

impl StreamEncoder for LegacyEncoder {
    fn encode(&mut self, delta: Delta) -> Result<Vec<Event>> {
        let events = self.0.encode(delta)?;
        events
            .into_iter()
            .map(|event| {
                if event.data.first() != Some(&b'{') {
                    return Ok(event);
                }
                let mut chunk = crate::json::from_slice(&event.data)?;
                legacy_chat(&mut chunk);
                Event::json(event.event.as_deref(), &chunk)
            })
            .collect()
    }
}
