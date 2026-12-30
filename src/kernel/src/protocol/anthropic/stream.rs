use super::super::WireProtocol;
use super::super::adapter::{ParsedStreamUsage, observe_stream_usage_ref, stream_usage_candidate};
use super::super::stream_support::{Output, protocol, string};
use super::super::{Delta, StopReason, StreamDecoder, StreamEncoder, Usage};
use crate::json::Ref;
use crate::{Error, Result, sse::Event};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy)]
enum Block {
    Text,
    Thinking { signed: bool },
    Redacted,
    Tool(usize),
}
pub struct Decoder {
    content_seen: bool,
    observe_content: bool,
    billing: Option<crate::billing::BillingRecord>,
    billing_final: bool,
    billing_invalid: bool,
    observed_usage: Option<Box<ParsedStreamUsage>>,
    started: bool,
    ended: bool,
    finished: bool,
    usage: Usage,
    blocks: BTreeMap<usize, Block>,
    tools: BTreeMap<usize, bool>,
    max: usize,
    retained: usize,
    uncached_input: u64,
}
impl Decoder {
    pub fn new(max: usize) -> Self {
        Self {
            content_seen: false,
            observe_content: false,
            billing: None,
            billing_final: false,
            billing_invalid: false,
            observed_usage: None,
            started: false,
            ended: false,
            finished: false,
            usage: Usage::default(),
            blocks: BTreeMap::new(),
            tools: BTreeMap::new(),
            max,
            retained: 0,
            uncached_input: 0,
        }
    }
    fn start(&mut self, v: Ref<'_>, out: &mut Output<'_>) {
        if !self.started {
            self.started = true;
            out.push(Delta::Start {
                id: v
                    .at("id")
                    .as_str()
                    .or(v.at("responseId").as_str())
                    .unwrap_or("restai")
                    .into(),
                model: v
                    .at("model")
                    .as_str()
                    .or(v.at("modelVersion").as_str())
                    .unwrap_or_default()
                    .into(),
                usage: self.usage,
            });
        }
    }
    fn tool(&mut self, index: usize, id: String, name: String, out: &mut Output<'_>) -> Result<()> {
        if id.is_empty() || name.is_empty() || id.len() > 512 || name.len() > 256 {
            return Err(Error::Limit("tool metadata"));
        }
        if self.tools.contains_key(&index) {
            return Err(protocol("duplicate tool start"));
        }
        self.retained = self.retained.saturating_add(id.len() + name.len());
        if self.tools.len() >= 128 || self.retained > self.max {
            return Err(Error::Limit("stream tool state"));
        }
        self.tools.insert(index, true);
        out.push(Delta::ToolStart {
            index,
            id,
            name,
            thought_signature: None,
        });
        Ok(())
    }
}
impl Decoder {
    fn decode_ref(
        &mut self,
        v: Ref<'_>,
        event_kind: Option<&str>,
        out: &mut Output<'_>,
    ) -> Result<()> {
        if self.observe_content && !self.content_seen {
            self.content_seen = v
                .at("delta")
                .at("text")
                .as_str()
                .is_some_and(|t| !t.is_empty())
                || v.at("content_block").at("type") == "tool_use"
                || v.at("delta")
                    .at("partial_json")
                    .as_str()
                    .is_some_and(|t| !t.is_empty());
        }
        if let Some(billing) = &mut self.billing {
            // Messages reports cumulative snapshots. Preserve omitted counters
            // from message_start, including cache reads and writes. An explicit
            // null, a regression or usage in a different event is ambiguous.
            let start = v.at("message").get("usage");
            let delta = v.get("usage");
            if let Some(u) = start.or(delta) {
                self.billing_invalid |= self.finished
                    || (start.is_some() && v.at("type") != "message_start")
                    || (delta.is_some() && v.at("type") != "message_delta")
                    || crate::json::validate_unique(v).is_err()
                    || u.as_object().is_none()
                    || [
                        "input_tokens",
                        "output_tokens",
                        "cache_read_input_tokens",
                        "cache_creation_input_tokens",
                    ]
                    .iter()
                    .any(|k| u.get(k).is_some_and(|n| n.as_u64().is_none()));
            }
            billing.observe_ref("anthropic", v)?;
            self.billing_invalid |= billing.provider_details.as_ref().is_some_and(|d| d.invalid);
        }
        // Ref::get walks the entire SIMD tape object to honor the last key.
        // Collect common fields in one pass, including late error/resumption flags.
        let object = v
            .as_object()
            .ok_or_else(|| protocol("missing event type"))?;
        let (mut kind, mut index, mut delta) = (None, None, None);
        let (mut replayed, mut incomplete, mut metadata) = (false, false, false);
        for (key, value) in object.iter() {
            match key {
                "type" => kind = value.as_str(),
                "index" => index = value.as_u64(),
                "delta" => delta = Some(value),
                "replayed" => replayed = value.as_bool() == Some(true),
                "incomplete" => incomplete = value.as_bool() == Some(true),
                "error" => return Err(protocol("upstream emitted an error event")),
                "id" | "responseId" | "model" | "modelVersion" => metadata = true,
                _ => {}
            }
        }
        if kind == Some("error") {
            return Err(protocol("upstream emitted an error event"));
        }
        if metadata {
            for field in ["id", "responseId", "model", "modelVersion"] {
                if v.at(field).as_str().is_some_and(|s| s.len() > 512) {
                    return Err(Error::Limit("upstream stream metadata"));
                }
            }
        }
        let kind = kind.ok_or_else(|| protocol("missing event type"))?;
        let block_index = || {
            index
                .map(|i| i as usize)
                .ok_or_else(|| protocol("missing block index"))
        };
        if let Some(name) = event_kind
            && name != kind
        {
            return Err(protocol("SSE event/type mismatch"));
        }
        if replayed
            || incomplete
            || delta.is_some_and(|d| d.at("stop_details").at("resumption").get("token").is_some())
        {
            return Err(Error::Unsupported(
                "resumable output requires native Anthropic Messages".into(),
            ));
        }
        match kind {
            "ping" => out.push(Delta::Heartbeat),
            "message_start" => {
                if self.started {
                    return Err(protocol("duplicate message_start"));
                }
                let m = v.at("message");
                super::response::update_usage(
                    m.at("usage"),
                    &mut self.uncached_input,
                    &mut self.usage,
                );
                self.start(m, out);
            }
            "content_block_start" => {
                if !self.started || self.finished {
                    return Err(protocol("content outside active message"));
                }
                let i = block_index()?;
                if self.blocks.contains_key(&i) || self.blocks.len() >= 128 {
                    return Err(protocol("duplicate/excessive content blocks"));
                }
                let b = v.at("content_block");
                match b.at("type").as_str() {
                    Some("thinking") => {
                        self.blocks.insert(i, Block::Thinking { signed: false });
                        let text = string(b, "thinking")?;
                        self.content_seen |= !text.is_empty();
                        out.push(Delta::Reasoning(text));
                        if let Some(signature) = b.get("signature") {
                            let signature = signature
                                .as_str()
                                .ok_or_else(|| protocol("signature must be string"))?;
                            if !signature.is_empty() {
                                self.blocks.insert(i, Block::Thinking { signed: true });
                                self.content_seen = true;
                                out.push(Delta::ReasoningSignature(signature.into()));
                            }
                        }
                    }
                    Some("redacted_thinking") => {
                        self.blocks.insert(i, Block::Redacted);
                        self.content_seen = true;
                        out.push(Delta::RedactedThinking(string(b, "data")?));
                    }
                    Some("text") => {
                        self.blocks.insert(i, Block::Text);
                        if let Some(t) = b.at("text").as_str().filter(|s| !s.is_empty()) {
                            out.text(t);
                        }
                        let citations = super::request::citations(b.at("citations"))?;
                        if !citations.is_empty() {
                            out.push(Delta::Annotations(citations));
                        }
                    }
                    Some("tool_use") => {
                        let ti = self.tools.len();
                        self.tool(ti, string(b, "id")?, string(b, "name")?, out)?;
                        self.blocks.insert(i, Block::Tool(ti));
                        if b.at("input").as_object().is_some_and(|o| !o.is_empty()) {
                            out.push(Delta::ToolArguments {
                                index: ti,
                                json: crate::json::to_string(&b.at("input"))?,
                            });
                        }
                    }
                    _ => return Err(protocol("unsupported Anthropic content block")),
                }
            }
            "content_block_delta" => {
                if self.finished {
                    return Err(protocol("delta after finish"));
                }
                let i = block_index()?;
                let d = delta.ok_or_else(|| protocol("delta does not match open block"))?;
                match (self.blocks.get(&i), d.at("type").as_str()) {
                    (Some(Block::Thinking { signed: false }), Some("thinking_delta")) => {
                        let text = string(d, "thinking")?;
                        self.content_seen |= !text.is_empty();
                        out.push(Delta::Reasoning(text));
                    }
                    (Some(Block::Thinking { .. }), Some("signature_delta")) => {
                        self.blocks.insert(i, Block::Thinking { signed: true });
                        self.content_seen = true;
                        out.push(Delta::ReasoningSignature(string(d, "signature")?));
                    }
                    (Some(Block::Text), Some("citations_delta")) => {
                        out.push(Delta::Annotations(vec![super::request::citation(
                            d.at("citation"),
                        )?]));
                    }
                    (Some(Block::Text), Some("text_delta")) => out.text(
                        d.at("text")
                            .as_str()
                            .ok_or_else(|| protocol("missing text"))?,
                    ),
                    (Some(Block::Tool(ti)), Some("input_json_delta")) => out.arguments(
                        *ti,
                        d.at("partial_json")
                            .as_str()
                            .ok_or_else(|| protocol("missing partial_json"))?,
                    ),
                    _ => return Err(protocol("delta does not match open block")),
                }
            }
            "content_block_stop" => {
                let i = block_index()?;
                match self.blocks.remove(&i) {
                    Some(Block::Thinking { .. }) => out.push(Delta::ReasoningEnd),
                    Some(_) => {}
                    None => return Err(protocol("stop for unopened block")),
                }
            }
            "message_delta" => {
                if !self.started || !self.blocks.is_empty() {
                    return Err(protocol("message_delta before blocks closed"));
                }
                super::response::update_usage(
                    v.at("usage"),
                    &mut self.uncached_input,
                    &mut self.usage,
                );
                out.push(Delta::Usage(self.usage));
                if let Some(s) = v.at("delta").at("stop_reason").as_str() {
                    if self.finished {
                        return Err(protocol("duplicate message finish"));
                    }
                    self.finished = true;
                    out.push(Delta::Finish(super::response::parse_reason(s)?));
                }
            }
            "message_stop" => {
                if !self.finished {
                    return Err(protocol("message_stop without stop_reason"));
                }
                self.ended = true;
                out.push(Delta::End);
            }
            _ => return Err(protocol(format!("unsupported Anthropic event {kind}"))),
        }

        if self.billing.is_some()
            && self.finished
            && (kind == "message_delta" && v.at("usage").at("output_tokens").as_u64().is_some())
        {
            self.billing_final = true;
        }
        Ok(())
    }
}
impl Decoder {
    fn decode_into(&mut self, event: Event, out: &mut Output<'_>) -> Result<()> {
        if event.data.is_empty() {
            out.push(Delta::Heartbeat);
            return Ok(());
        }
        if self.ended {
            return Err(protocol("data after terminal event"));
        }

        let observe = self.observed_usage.is_some() && stream_usage_candidate(&event.data);
        crate::json::with_bytes(event.data, |v| {
            if observe && let Some(usage) = &mut self.observed_usage {
                usage.observe(|record| {
                    observe_stream_usage_ref(record, "anthropic", Some(WireProtocol::Anthropic), v)
                });
            }
            self.decode_ref(v, event.event.as_deref(), out)
        })
        .map_err(|e| match e {
            Error::Json(_) => protocol(format!("invalid stream JSON: {e}")),
            other => other,
        })
    }
}
impl StreamDecoder for Decoder {
    fn enable_usage_observation(&mut self) -> bool {
        self.observed_usage = Some(Box::default());
        true
    }
    fn take_usage_observation(&mut self) -> Option<(&crate::billing::BillingRecord, Result<bool>)> {
        self.observed_usage.as_mut()?.take()
    }
    fn enable_content_observation(&mut self) {
        self.observe_content = true;
    }
    fn has_content(&self) -> bool {
        self.content_seen
    }
    fn billing_complete(&self) -> bool {
        self.ended && self.billing_final && !self.billing_invalid
    }
    fn enable_billing(&mut self) -> bool {
        self.billing = Some(Default::default());
        true
    }
    fn billing(&self) -> Option<&crate::billing::BillingRecord> {
        self.billing.as_ref()
    }

    fn decode(&mut self, event: Event) -> Result<Vec<Delta>> {
        let mut out = Output::Deltas(Vec::with_capacity(1));
        self.decode_into(event, &mut out)?;
        if let Output::Deltas(out) = out {
            Ok(out)
        } else {
            unreachable!()
        }
    }
    fn transcode(&mut self, event: Event, encoder: &mut dyn StreamEncoder) -> Result<Vec<Event>> {
        let mut events = Vec::with_capacity(1);
        self.transcode_into(event, encoder, &mut events)?;
        Ok(events)
    }
    fn transcode_into(
        &mut self,
        event: Event,
        encoder: &mut dyn StreamEncoder,
        events: &mut Vec<Event>,
    ) -> Result<()> {
        let mut out = Output::Events {
            encoder,
            events,
            error: None,
        };
        self.decode_into(event, &mut out)?;
        if let Output::Events {
            error: Some(error), ..
        } = out
        {
            Err(error)
        } else {
            Ok(())
        }
    }
    fn is_complete(&self) -> bool {
        self.ended
    }
    fn finish(&mut self) -> Result<Vec<Delta>> {
        if !self.ended {
            return Err(protocol("upstream stream ended before terminal marker"));
        }
        Ok(Vec::new())
    }
}
struct ToolState {
    id: String,
    name: String,
    args: String,
}
pub struct Encoder {
    id: String,
    model: String,
    usage: Usage,
    refused: bool,
    started: bool,
    ended: bool,
    reason: Option<StopReason>,
    text_block: Option<usize>,
    thinking_block: Option<(usize, bool)>,
    tool_blocks: BTreeMap<usize, usize>,
    next_block: usize,
    tools: BTreeMap<usize, ToolState>,
    max: usize,
    retained: usize,
}
impl Encoder {
    pub fn new(model: &str, _include_usage: bool, max: usize) -> Self {
        Self {
            id: "restai".into(),
            model: model.into(),
            usage: Usage::default(),
            refused: false,
            started: false,
            ended: false,
            reason: None,
            text_block: None,
            thinking_block: None,
            tool_blocks: BTreeMap::new(),
            next_block: 0,
            tools: BTreeMap::new(),
            max,
            retained: 0,
        }
    }

    fn anthropic(kind: &str, mut v: Value) -> Result<Event> {
        v["type"] = json!(kind);
        Event::json(Some(kind), &v)
    }

    fn close_thinking(&mut self, out: &mut Vec<Event>) -> Result<()> {
        if let Some((i, _)) = self.thinking_block.take() {
            out.push(Self::anthropic("content_block_stop", json!({"index":i}))?);
        }
        Ok(())
    }
    fn close_text(&mut self, out: &mut Vec<Event>) -> Result<()> {
        if let Some(i) = self.text_block.take() {
            out.push(Self::anthropic("content_block_stop", json!({"index":i}))?);
        }
        Ok(())
    }
    fn retain(&mut self, n: usize) -> Result<()> {
        self.retained = self.retained.saturating_add(n);
        if self.retained > self.max {
            return Err(Error::Limit("protocol encoder state"));
        }
        Ok(())
    }
}
impl StreamEncoder for Encoder {
    fn encode_text_into(&mut self, t: &str, out: &mut Vec<Event>) -> Result<()> {
        if self.ended {
            return Err(protocol("encode after End"));
        }
        if !self.started || self.reason.is_some() {
            return Err(protocol("Text outside active stream"));
        }
        if !self.tool_blocks.is_empty() {
            return Err(protocol(
                "interleaved text/tool output cannot be represented as Messages",
            ));
        }
        self.close_thinking(out)?;
        let i = if let Some(i) = self.text_block {
            i
        } else {
            let i = self.next_block;
            self.next_block += 1;
            self.text_block = Some(i);
            out.push(Self::anthropic(
                "content_block_start",
                json!({"index":i,"content_block":{"type":"text","text":""}}),
            )?);
            i
        };
        out.push(Event::serialized(
            Some("content_block_delta"),
            &AnthDelta {
                kind: "content_block_delta",
                index: i,
                delta: AnthText {
                    kind: "text_delta",
                    text: t,
                },
            },
        )?);

        Ok(())
    }
    fn encode_arguments_into(
        &mut self,
        index: usize,
        args: &str,
        out: &mut Vec<Event>,
    ) -> Result<()> {
        if self.ended {
            return Err(protocol("encode after End"));
        }
        if self.reason.is_some() {
            return Err(protocol("tool args after finish"));
        }
        if !self.tools.contains_key(&index) {
            return Err(protocol("arguments for unknown tool"));
        }
        // Accumulate only when the target requires a complete object.
        if !self.tool_blocks.contains_key(&index) {
            self.retain(args.len())?;
            self.tools
                .get_mut(&index)
                .expect("known tool")
                .args
                .push_str(args);
        }
        if let Some(b) = self.tool_blocks.get(&index) {
            out.push(Event::serialized(
                Some("content_block_delta"),
                &AnthDelta {
                    kind: "content_block_delta",
                    index: *b,
                    delta: AnthArguments {
                        kind: "input_json_delta",
                        partial_json: args,
                    },
                },
            )?);
        }

        Ok(())
    }

    fn encode_text(&mut self, t: &str) -> Result<Vec<Event>> {
        let mut out = Vec::with_capacity(1);
        self.encode_text_into(t, &mut out)?;
        Ok(out)
    }
    fn encode_arguments(&mut self, index: usize, args: &str) -> Result<Vec<Event>> {
        let mut out = Vec::with_capacity(1);
        self.encode_arguments_into(index, args, &mut out)?;
        Ok(out)
    }
    fn encode(&mut self, delta: Delta) -> Result<Vec<Event>> {
        if self.ended {
            return Err(protocol("encode after End"));
        }
        let mut out = Vec::new();
        match delta {
            Delta::OpenaiMetadata(metadata) => {
                if metadata.moderation.is_some() {
                    return Err(Error::Unsupported(
                        "moderation results require an OpenAI client".into(),
                    ));
                }
            }
            Delta::TextWithLogprobs { .. } => {
                return Err(Error::Unsupported(
                    "target cannot preserve token log probabilities".into(),
                ));
            }
            Delta::Annotations(items) => {
                for item in items {
                    if item["type"]
                        .as_str()
                        .is_some_and(|s| s.ends_with("_location"))
                    {
                        let index = self
                            .text_block
                            .ok_or_else(|| protocol("citation outside text block"))?;
                        let citation = super::request::citation(Ref::Compat(&item))?;
                        out.push(Self::anthropic("content_block_delta",json!({"index":index,"delta":{"type":"citations_delta","citation":citation}}))?);
                    }
                }
            }
            Delta::Start { id, model, usage } => {
                if self.started {
                    return Err(protocol("duplicate Start"));
                }
                if id.len() > 512 || model.len() > 512 {
                    return Err(Error::Limit("stream metadata"));
                }
                self.started = true;
                self.id = id;
                if self.model.is_empty() {
                    self.model = model;
                }
                self.usage = usage;

                out.push(Self::anthropic("message_start",json!({"message":{"id":self.id,"type":"message","role":"assistant","model":self.model,"content":[],"stop_reason":null,"stop_sequence":null,"usage":super::response::wire_usage(Usage { output: 0, ..usage })}}))?);
            }
            Delta::Heartbeat => {
                out.push(Event {
                    comments: vec![" restai heartbeat".into()],
                    ..Event::default()
                });
            }
            Delta::Text(t) => return self.encode_text(&t),
            Delta::Reasoning(t) => {
                if !self.started || self.reason.is_some() || !self.tool_blocks.is_empty() {
                    return Err(protocol("thinking outside active sequential block"));
                }
                self.close_text(&mut out)?;
                let i = if let Some((i, signed)) = self.thinking_block {
                    if signed {
                        return Err(protocol("thinking text after signature"));
                    }
                    i
                } else {
                    let i = self.next_block;
                    self.next_block += 1;
                    self.thinking_block = Some((i, false));
                    out.push(Self::anthropic(
                        "content_block_start",
                        json!({"index":i,"content_block":{"type":"thinking","thinking":""}}),
                    )?);
                    i
                };
                out.push(Self::anthropic(
                    "content_block_delta",
                    json!({"index":i,"delta":{"type":"thinking_delta","thinking":t}}),
                )?);
            }
            Delta::ReasoningSignature(signature) => {
                if !self.started || self.reason.is_some() {
                    return Err(protocol("signature outside active stream"));
                }
                let (i, _) = self
                    .thinking_block
                    .ok_or_else(|| protocol("signature without thinking block"))?;
                self.thinking_block = Some((i, true));
                out.push(Self::anthropic(
                    "content_block_delta",
                    json!({"index":i,"delta":{"type":"signature_delta","signature":signature}}),
                )?);
            }
            Delta::ReasoningEnd => {
                if !self.started || self.reason.is_some() {
                    return Err(protocol("thinking end outside active stream"));
                }
                self.close_thinking(&mut out)?;
            }
            Delta::RedactedThinking(data) => {
                if !self.started || self.reason.is_some() || !self.tool_blocks.is_empty() {
                    return Err(protocol(
                        "redacted thinking outside active sequential block",
                    ));
                }
                self.close_thinking(&mut out)?;
                self.close_text(&mut out)?;
                let i = self.next_block;
                self.next_block += 1;
                out.push(Self::anthropic(
                    "content_block_start",
                    json!({"index":i,"content_block":{"type":"redacted_thinking","data":data}}),
                )?);
                out.push(Self::anthropic("content_block_stop", json!({"index":i}))?);
            }
            Delta::ReasoningDetails(_) => {
                return Err(Error::Unsupported(
                    "structured Chat reasoning requires native Chat".into(),
                ));
            }
            Delta::Refusal(text) => {
                self.refused = true;
                return self.encode_text(&text);
            }
            Delta::ToolStart {
                index, id, name, ..
            } => {
                if !self.started
                    || self.reason.is_some()
                    || self.tools.contains_key(&index)
                    || self.tools.len() >= 128
                {
                    return Err(protocol("invalid ToolStart"));
                }
                self.retain(id.len() + name.len())?;
                self.close_thinking(&mut out)?;
                self.close_text(&mut out)?;
                // Messages blocks must be sequential. Stream the first tool,
                // buffer subsequent interleaved tools under the state budget.
                if self.tool_blocks.is_empty() {
                    let b = self.next_block;
                    self.next_block += 1;
                    self.tool_blocks.insert(index, b);
                    out.push(Self::anthropic("content_block_start",json!({"index":b,"content_block":{"type":"tool_use","id":id,"name":name,"input":{}}}))?);
                }

                self.tools.insert(
                    index,
                    ToolState {
                        id,
                        name,
                        args: String::new(),
                    },
                );
            }
            Delta::ToolArguments { index, json: args } => {
                return self.encode_arguments(index, &args);
            }
            Delta::Usage(u) => self.usage = u,
            Delta::Finish(reason) => {
                if !self.started || self.reason.is_some() {
                    return Err(protocol("invalid Finish"));
                }

                self.reason = Some(reason);
            }
            Delta::End => {
                let reason = self.reason.ok_or_else(|| protocol("End without Finish"))?;
                self.close_thinking(&mut out)?;
                self.close_text(&mut out)?;
                for b in self.tool_blocks.values() {
                    out.push(Self::anthropic("content_block_stop", json!({"index":b}))?);
                }
                for (index, t) in &self.tools {
                    if !self.tool_blocks.contains_key(index) {
                        let b = self.next_block;
                        self.next_block += 1;
                        out.push(Self::anthropic("content_block_start",json!({"index":b,"content_block":{"type":"tool_use","id":t.id,"name":t.name,"input":{}}}))?);
                        if !t.args.is_empty() {
                            out.push(Self::anthropic("content_block_delta",json!({"index":b,"delta":{"type":"input_json_delta","partial_json":t.args}}))?);
                        }
                        out.push(Self::anthropic("content_block_stop", json!({"index":b}))?);
                    }
                }
                out.push(Self::anthropic("message_delta",json!({"delta":{"stop_reason":super::response::wire_reason(if self.refused { StopReason::ContentFilter } else { reason })?,"stop_sequence":null},"usage":super::response::wire_usage(self.usage)}))?);
                out.push(Self::anthropic("message_stop", json!({}))?);

                self.ended = true;
            }
        }
        Ok(out)
    }
}

#[derive(Serialize)]
struct AnthDelta<D> {
    #[serde(rename = "type")]
    kind: &'static str,
    index: usize,
    delta: D,
}
#[derive(Serialize)]
struct AnthText<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    text: &'a str,
}
#[derive(Serialize)]
struct AnthArguments<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    partial_json: &'a str,
}
