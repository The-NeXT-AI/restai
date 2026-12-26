use super::super::WireProtocol;
use super::super::adapter::{ParsedStreamUsage, observe_stream_usage_ref, stream_usage_candidate};
use super::super::stream_support::{Output, protocol, string};
use super::super::{Delta, StopReason, StreamDecoder, StreamEncoder, Usage};
use crate::json::Ref;
use crate::{Error, Result, sse::Event};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub struct Decoder {
    content_seen: bool,
    observe_content: bool,
    billing: Option<crate::billing::BillingRecord>,
    billing_final: bool,
    observed_usage: Option<Box<ParsedStreamUsage>>,
    started: bool,
    ended: bool,
    finished: bool,
    usage: Usage,
    tools: BTreeMap<usize, bool>,
    max: usize,
    retained: usize,
    saw_tool: bool,
}
impl Decoder {
    pub fn new(max: usize) -> Self {
        Self {
            content_seen: false,
            observe_content: false,
            billing: None,
            billing_final: false,
            observed_usage: None,
            started: false,
            ended: false,
            finished: false,
            usage: Usage::default(),
            tools: BTreeMap::new(),
            max,
            retained: 0,
            saw_tool: false,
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
    fn tool(
        &mut self,
        index: usize,
        id: String,
        name: String,
        thought_signature: Option<String>,
        out: &mut Output<'_>,
    ) -> Result<()> {
        if id.is_empty() || name.is_empty() || id.len() > 512 || name.len() > 256 {
            return Err(Error::Limit("tool metadata"));
        }
        if self.tools.contains_key(&index) {
            return Err(protocol("duplicate tool start"));
        }
        self.retained = self.retained.saturating_add(
            id.len() + name.len() + thought_signature.as_ref().map_or(0, String::len),
        );
        if self.tools.len() >= 128 || self.retained > self.max {
            return Err(Error::Limit("stream tool state"));
        }
        self.tools.insert(index, true);
        self.saw_tool = true;
        out.push(Delta::ToolStart {
            index,
            id,
            name,
            thought_signature,
        });
        Ok(())
    }
}
impl Decoder {
    fn decode_ref(
        &mut self,
        v: Ref<'_>,
        _event_kind: Option<&str>,
        out: &mut Output<'_>,
    ) -> Result<()> {
        if !v.is_object() {
            return Err(protocol("Gemini stream event must be object"));
        }
        if self.observe_content && !self.content_seen {
            self.content_seen = v.at("candidates").as_array().is_some_and(|a| {
                a.iter().any(|c| {
                    c.at("content").at("parts").as_array().is_some_and(|parts| {
                        parts.iter().any(|p| {
                            p.at("text").as_str().is_some_and(|t| !t.is_empty())
                                || p.get("functionCall").is_some()
                        })
                    })
                })
            });
        }
        if let Some(billing) = &mut self.billing {
            billing.observe_ref("gemini", v)?;
        }
        if v.get("error").is_some() || v.at("type") == "error" {
            return Err(protocol("upstream emitted an error event"));
        }
        for field in ["id", "responseId", "model", "modelVersion"] {
            if v.at(field).as_str().is_some_and(|s| s.len() > 512) {
                return Err(Error::Limit("upstream stream metadata"));
            }
        }
        self.start(v, out);
        if let Some(candidates) = v.at("candidates").as_array() {
            if candidates.len() > 1 {
                return Err(protocol("multiple Gemini streaming candidates"));
            }
            for c in candidates {
                if c.at("index").as_u64().unwrap_or(0) != 0 {
                    return Err(protocol("nonzero candidate index"));
                }
                if let Some(parts) = c.at("content").at("parts").as_array() {
                    if self.finished && !parts.is_empty() {
                        return Err(protocol("content after Gemini finish"));
                    }
                    for part in parts {
                        let fields = part
                            .as_object()
                            .ok_or_else(|| protocol("Gemini part must be object"))?;
                        if part.get("thought").is_some_and(|b| !b.is_boolean()) {
                            return Err(protocol("thought must be boolean"));
                        }
                        if fields
                            .keys()
                            .filter(|k| !matches!(*k, "thought" | "thoughtSignature"))
                            .count()
                            != 1
                        {
                            return Err(protocol("Gemini part needs exactly one data field"));
                        }
                        for key in fields.keys() {
                            if ![
                                "text",
                                "functionCall",
                                "functionResponse",
                                "thought",
                                "thoughtSignature",
                            ]
                            .contains(&key)
                            {
                                return Err(protocol(format!("unsupported Gemini part {key}")));
                            }
                        }
                        if part.at("thought").as_bool() == Some(true) {
                            let text = string(part, "text")?;
                            self.content_seen |= !text.is_empty();
                            out.push(Delta::Reasoning(text));
                            out.push(Delta::ReasoningEnd);
                        } else if let Some(t) = part.get("text") {
                            out.text(
                                t.as_str()
                                    .ok_or_else(|| protocol("Gemini text must be string"))?,
                            );
                        } else if let Some(f) = part.get("functionCall") {
                            let fields = f
                                .as_object()
                                .ok_or_else(|| protocol("functionCall must be object"))?;
                            for key in fields.keys() {
                                if !["id", "name", "args"].contains(&key) {
                                    return Err(protocol(format!(
                                        "unsupported functionCall field {key}"
                                    )));
                                }
                            }
                            let i = self.tools.len();
                            let id = if let Some(id) = f.get("id") {
                                id.as_str()
                                    .ok_or_else(|| protocol("tool id must be string"))?
                                    .to_owned()
                            } else {
                                format!("call_{i}")
                            };
                            let signature = super::super::model::request::thought_signature(
                                part.at("thoughtSignature"),
                            )?;
                            self.tool(i, id, string(f, "name")?, signature, out)?;
                            let args = f.get("args");
                            if args.is_some_and(|a| !a.is_object()) {
                                return Err(protocol("tool arguments must be object"));
                            }
                            // FunctionCall.args is optional in the official REST schema.
                            let args = match args {
                                Some(args) => crate::json::to_string(&args)?,
                                None => "{}".into(),
                            };
                            out.arguments(i, &args);
                        } else {
                            return Err(protocol("unsupported Gemini output part"));
                        }
                    }
                }
                if let Some(reason) = c.at("finishReason").as_str() {
                    if self.finished {
                        return Err(protocol("duplicate Gemini finish"));
                    }
                    self.finished = true;
                    let mut reason = super::response::parse_reason(reason)?;
                    if reason == StopReason::Stop && self.saw_tool {
                        reason = StopReason::ToolCalls;
                    }
                    out.push(Delta::Finish(reason));
                }
            }
        }
        if let Some(u) = v.get("usageMetadata") {
            let mut usage = super::response::usage(u)?;
            if u.get("promptTokenCount").is_none() {
                usage.input = self.usage.input;
            }
            if u.get("candidatesTokenCount").is_none() {
                usage.output = self.usage.output;
            }
            usage.cached_input = usage.cached_input.or(self.usage.cached_input);
            usage.reasoning_output = usage.reasoning_output.or(self.usage.reasoning_output);
            self.usage = usage;
            out.push(Delta::Usage(self.usage));
        }
        if super::response::prompt_blocked(v) {
            if self.finished || self.saw_tool {
                return Err(protocol("unexpected Gemini block after output"));
            }
            self.finished = true;
            out.push(Delta::Finish(StopReason::ContentFilter));
        }

        if self.billing.is_some()
            && self.finished
            && (v
                .at("usageMetadata")
                .at("promptTokenCount")
                .as_u64()
                .is_some()
                && v.at("usageMetadata")
                    .at("candidatesTokenCount")
                    .as_u64()
                    .is_some())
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
                    observe_stream_usage_ref(record, "gemini", Some(WireProtocol::Gemini), v)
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
        self.ended && self.billing_final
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
        if self.finished && !self.ended {
            self.ended = true;
            return Ok(vec![Delta::End]);
        }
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
    thought_signature: Option<String>,
}
pub struct Encoder {
    id: String,
    model: String,
    usage: Usage,
    started: bool,
    ended: bool,
    reason: Option<StopReason>,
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
            started: false,
            ended: false,
            reason: None,
            tools: BTreeMap::new(),
            max,
            retained: 0,
        }
    }

    fn gemini(&self, parts: Vec<Value>, finish: Option<&str>, usage: bool) -> Result<Event> {
        let mut c = json!({"index":0,"content":{"role":"model","parts":parts}});
        if let Some(f) = finish {
            c["finishReason"] = json!(f);
        }
        let mut v = json!({"responseId":self.id,"modelVersion":self.model,"candidates":[c]});
        if usage {
            v["usageMetadata"] = super::response::wire_usage(self.usage);
        }
        Event::json(None, &v)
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
        out.push(Event::serialized(
            None,
            &GeminiChunk {
                response_id: &self.id,
                model_version: &self.model,
                candidates: [GeminiCandidate {
                    index: 0,
                    content: GeminiContent {
                        role: "model",
                        parts: [GeminiText { text: t }],
                    },
                }],
            },
        )?);

        Ok(())
    }
    fn encode_arguments_into(
        &mut self,
        index: usize,
        args: &str,
        _out: &mut Vec<Event>,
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
        self.retain(args.len())?;
        self.tools
            .get_mut(&index)
            .expect("known tool")
            .args
            .push_str(args);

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
            Delta::Annotations(_) => {}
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
            }
            Delta::Heartbeat => {
                out.push(Event {
                    comments: vec![" restai heartbeat".into()],
                    ..Event::default()
                });
            }
            Delta::Text(t) => return self.encode_text(&t),
            Delta::Reasoning(text) => {
                if !self.started || self.reason.is_some() {
                    return Err(protocol("reasoning outside active stream"));
                }
                out.push(self.gemini(vec![json!({"text":text,"thought":true})], None, false)?);
            }
            Delta::ReasoningEnd => {
                if !self.started || self.reason.is_some() {
                    return Err(protocol("reasoning end outside active stream"));
                }
            }
            Delta::ReasoningSignature(_)
            | Delta::RedactedThinking(_)
            | Delta::ReasoningDetails(_) => {
                return Err(Error::Unsupported(
                    "opaque reasoning has no lossless Gemini stream mapping".into(),
                ));
            }
            Delta::Refusal(_) => {
                return Err(Error::Unsupported(
                    "target protocol has no lossless refusal delta".into(),
                ));
            }
            Delta::ToolStart {
                index,
                id,
                name,
                thought_signature,
            } => {
                if !self.started
                    || self.reason.is_some()
                    || self.tools.contains_key(&index)
                    || self.tools.len() >= 128
                {
                    return Err(protocol("invalid ToolStart"));
                }
                self.retain(
                    id.len() + name.len() + thought_signature.as_ref().map_or(0, String::len),
                )?;

                self.tools.insert(
                    index,
                    ToolState {
                        id,
                        name,
                        args: String::new(),
                        thought_signature,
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
                let mut parts = Vec::new();
                for t in self.tools.values() {
                    let args: Value = if t.args.is_empty() {
                        json!({})
                    } else {
                        crate::json::from_str(&t.args)
                            .map_err(|_| protocol("incomplete tool arguments"))?
                    };
                    if !args.is_object() {
                        return Err(protocol("tool arguments must be object"));
                    }
                    parts.push(super::request::function_call(
                        &t.id,
                        &t.name,
                        &args,
                        t.thought_signature.as_deref(),
                    ));
                }
                out.push(self.gemini(parts, Some(super::response::wire_reason(reason)?), true)?);

                self.ended = true;
            }
        }
        Ok(out)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GeminiChunk<'a> {
    response_id: &'a str,
    model_version: &'a str,
    candidates: [GeminiCandidate<'a>; 1],
}
#[derive(Serialize)]
struct GeminiCandidate<'a> {
    index: usize,
    content: GeminiContent<'a>,
}
#[derive(Serialize)]
struct GeminiContent<'a> {
    role: &'static str,
    parts: [GeminiText<'a>; 1],
}
#[derive(Serialize)]
struct GeminiText<'a> {
    text: &'a str,
}
