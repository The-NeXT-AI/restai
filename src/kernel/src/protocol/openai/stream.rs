use super::super::WireProtocol;
use super::super::adapter::{ParsedStreamUsage, observe_stream_usage_ref, stream_usage_candidate};
use super::super::stream_support::{Output, array, protocol, string};
use super::super::{Delta, StopReason, StreamDecoder, StreamEncoder, Usage};
use crate::json::Ref;
use crate::{Error, Result, sse::Event};
use bytes::Bytes;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::Write;

pub struct Decoder {
    reasoning_open: bool,
    content_seen: bool,
    annotations: Vec<Value>,
    legacy_call: bool,
    observe_content: bool,
    billing: Option<crate::billing::BillingRecord>,
    billing_final: bool,
    billing_invalid: bool,
    observed_usage: Option<Box<ParsedStreamUsage>>,
    started: bool,
    ended: bool,
    finished: bool,
    usage: Usage,
    tools: BTreeMap<usize, bool>,
    max: usize,
    retained: usize,
}
impl Decoder {
    pub fn new(max: usize) -> Self {
        Self {
            reasoning_open: false,
            content_seen: false,
            annotations: Vec::new(),
            legacy_call: false,
            observe_content: false,
            billing: None,
            billing_final: false,
            billing_invalid: false,
            observed_usage: None,
            started: false,
            ended: false,
            finished: false,
            usage: Usage::default(),
            tools: BTreeMap::new(),
            max,
            retained: 0,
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
        if self.observe_content && !self.content_seen {
            self.content_seen = v.at("choices").as_array().is_some_and(|a| {
                a.iter().any(|c| {
                    c.at("delta")
                        .at("content")
                        .as_str()
                        .is_some_and(|t| !t.is_empty())
                        || c.at("delta")
                            .at("tool_calls")
                            .as_array()
                            .is_some_and(|a| !a.is_empty())
                })
            });
        }
        if let Some(billing) = &mut self.billing {
            // A second final snapshot may be replayed verbatim, never revised.
            // Keep ambiguous evidence sticky even if a later chunk looks valid.
            let previous = self.billing_final.then(|| billing.clone());
            if let Some(u) = v.get("usage") {
                let pair = u
                    .at("prompt_tokens")
                    .as_u64()
                    .zip(u.at("completion_tokens").as_u64());
                self.billing_invalid |= crate::json::validate_unique(v).is_err()
                    || (u.is_null() && self.finished)
                    || (!u.is_null() && pair.is_none());
            } else if self.finished && v.at("choices").as_array().is_some_and(|a| a.is_empty()) {
                self.billing_invalid = true;
            }
            billing.observe_ref("openai", v)?;
            self.billing_invalid |= previous.as_ref().is_some_and(|old| old != billing)
                || billing.provider_details.as_ref().is_some_and(|d| d.invalid);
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
        if let Some(metadata) = super::super::serving::read(v, true)? {
            out.push(Delta::OpenaiMetadata(metadata));
        }
        let choices = array(v, "choices").map_err(|e| protocol(e.to_string()))?;
        if choices.len() > 1 {
            return Err(protocol("multiple streaming choices"));
        }
        for choice in choices {
            if choice.at("index").as_u64().unwrap_or(0) != 0 {
                return Err(protocol("only choice index 0 is supported"));
            }
            let d = choice.at("delta");
            if let Some(fields) = d.as_object() {
                for key in fields.keys() {
                    if ![
                        "role",
                        "content",
                        "tool_calls",
                        "refusal",
                        "reasoning_content",
                        "reasoning",
                        "reasoning_details",
                        "annotations",
                        "file_annotations",
                        "function_call",
                    ]
                    .contains(&key)
                    {
                        return Err(protocol(format!("unsupported OpenAI delta field {key}")));
                    }
                }
            }
            let mut reasoning = Vec::new();
            super::super::reasoning::chat_content(d, &mut reasoning)?;
            if self.finished && !reasoning.is_empty() {
                return Err(protocol("reasoning after finish_reason"));
            }
            for part in reasoning {
                match part {
                    super::super::Content::Reasoning { text, .. } => {
                        self.content_seen |= !text.is_empty();
                        self.reasoning_open = true;
                        out.push(Delta::Reasoning(text));
                    }
                    super::super::Content::ReasoningDetails(details) => {
                        self.content_seen |= !details.is_empty();
                        out.push(Delta::ReasoningDetails(details));
                    }
                    _ => unreachable!(),
                }
            }
            if self.reasoning_open
                && (d.at("content").as_str().is_some_and(|s| !s.is_empty())
                    || d.get("function_call").is_some_and(|v| !v.is_null())
                    || d.get("refusal").is_some_and(|v| !v.is_null())
                    || d.at("tool_calls").as_array().is_some_and(|a| !a.is_empty())
                    || choice.at("finish_reason").is_string())
            {
                self.reasoning_open = false;
                out.push(Delta::ReasoningEnd);
            }
            if d.get("content")
                .is_some_and(|v| !v.is_null() && !v.is_string())
            {
                return Err(protocol("non-text OpenAI delta"));
            }
            if let Some(refusal) = d.get("refusal").filter(|r| !r.is_null()) {
                if self.finished {
                    return Err(protocol("refusal after finish_reason"));
                }
                let refusal = refusal
                    .as_str()
                    .ok_or_else(|| protocol("refusal must be string"))?;
                self.content_seen |= !refusal.is_empty();
                out.push(Delta::Refusal(refusal.into()));
            }
            let logprobs = super::super::response_support::chat_probs(choice)?;
            if !logprobs.is_empty() && d.at("content").as_str().is_none() {
                return Err(protocol("token probabilities without Chat content"));
            }
            if let Some(text) = d.at("content").as_str() {
                if self.finished {
                    return Err(protocol("content after finish_reason"));
                }
                if !logprobs.is_empty() {
                    out.push(Delta::TextWithLogprobs {
                        text: text.into(),
                        logprobs,
                    });
                } else if !text.is_empty() {
                    out.text(text);
                }
            }
            for field in ["annotations", "file_annotations"] {
                let annotations = super::super::media::annotations(d.at(field))?;
                if (self.finished && !annotations.is_empty())
                    || self.annotations.len() + annotations.len() > 128
                {
                    return Err(protocol("invalid streaming annotation position or count"));
                }
                for annotation in annotations {
                    let bytes = crate::json::to_vec(&annotation)?.len();
                    self.retained = self.retained.saturating_add(bytes);
                    if self.retained > self.max {
                        return Err(Error::Limit("stream annotation state"));
                    }
                    self.annotations.push(annotation);
                }
            }
            if let Some(call) = d.get("function_call").filter(|call| !call.is_null()) {
                if self.finished || (!self.tools.is_empty() && !self.legacy_call) {
                    return Err(protocol("invalid legacy Chat function delta"));
                }
                if !self.legacy_call {
                    self.tool(0, "call_legacy_0".into(), string(call, "name")?, None, out)?;
                    self.legacy_call = true;
                }
                if let Some(args) = call.at("arguments").as_str().filter(|s| !s.is_empty()) {
                    out.arguments(0, args);
                }
            }
            if let Some(calls) = d.at("tool_calls").as_array() {
                if self.finished || self.legacy_call {
                    return Err(protocol("invalid modern Chat tool delta"));
                }
                for call in calls {
                    let index = call
                        .at("index")
                        .as_u64()
                        .ok_or_else(|| protocol("tool delta missing index"))?
                        as usize;
                    if !self.tools.contains_key(&index) {
                        self.tool(
                            index,
                            string(call, "id").map_err(|e| protocol(e.to_string()))?,
                            string(call.at("function"), "name")
                                .map_err(|e| protocol(e.to_string()))?,
                            super::google_tool_signature(call)?,
                            out,
                        )?;
                    } else if call.get("id").is_some_and(|v| !v.is_null())
                        || call
                            .at("function")
                            .get("name")
                            .is_some_and(|v| !v.is_null())
                    {
                        return Err(protocol("repeated tool metadata"));
                    }
                    if let Some(args) = call
                        .at("function")
                        .at("arguments")
                        .as_str()
                        .filter(|s| !s.is_empty())
                    {
                        out.arguments(index, args);
                    }
                }
            }
            if let Some(reason) = choice.at("finish_reason").as_str() {
                if self.finished {
                    return Err(protocol("duplicate finish_reason"));
                }
                if !self.annotations.is_empty() {
                    out.push(Delta::Annotations(std::mem::take(&mut self.annotations)));
                }
                self.finished = true;
                out.push(Delta::Finish(super::response::parse_reason(reason)?));
            }
        }
        if let Some(u) = v.get("usage").filter(|u| !u.is_null()) {
            self.usage = super::response::usage(u);
            out.push(Delta::Usage(self.usage));
        }

        if self.billing.is_some()
            && self.finished
            && (v.at("usage").at("prompt_tokens").as_u64().is_some()
                && v.at("usage").at("completion_tokens").as_u64().is_some())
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
        if event.data == "[DONE]" {
            if !self.finished {
                return Err(protocol("[DONE] without finish_reason"));
            }
            self.ended = true;
            out.push(Delta::End);
            return Ok(());
        }
        let observe = self.observed_usage.is_some() && stream_usage_candidate(&event.data);
        crate::json::with_bytes(event.data, |v| {
            if observe && let Some(usage) = &mut self.observed_usage {
                usage.observe(|record| {
                    observe_stream_usage_ref(record, "openai", Some(WireProtocol::Openai), v)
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
    args_seen: bool,
}
pub struct Encoder {
    id: String,
    model: String,
    usage: Usage,
    include_usage: bool,
    started: bool,
    ended: bool,
    reason: Option<StopReason>,
    tools: BTreeMap<usize, ToolState>,
    max: usize,
    retained: usize,
    created: u64,
    chat_prefix: Bytes,
    context: super::super::ResponseContext,
    service_tier: Option<String>,
}
impl Encoder {
    pub fn new(model: &str, include_usage: bool, max: usize) -> Self {
        Self {
            id: "restai".into(),
            model: model.into(),
            usage: Usage::default(),
            include_usage,
            started: false,
            ended: false,
            reason: None,
            tools: BTreeMap::new(),
            max,
            retained: 0,
            created: super::super::now(),
            chat_prefix: Bytes::new(),
            context: Default::default(),
            service_tier: None,
        }
    }
    fn cache_chat_prefix(&mut self) -> Result<()> {
        let mut prefix = Vec::with_capacity(self.id.len() + self.model.len() + 128);
        prefix.extend_from_slice(br#"{"id":"#);
        simd_json::to_writer(&mut prefix, &self.id)?;
        prefix.extend_from_slice(br#", "object":"chat.completion.chunk","created":"#);
        simd_json::to_writer(&mut prefix, &self.created)?;
        prefix.extend_from_slice(br#", "model":"#);
        simd_json::to_writer(&mut prefix, &self.model)?;
        prefix.extend_from_slice(br#", "choices":[{"index":0,"delta":"#);
        self.chat_prefix = Bytes::from(prefix);
        Ok(())
    }
    fn chat_text(&self, text: &str) -> Result<Event> {
        let mut data = Vec::with_capacity(
            self.context
                .delta_capacity(self.chat_prefix.len() + text.len() + 48),
        );
        data.extend_from_slice(&self.chat_prefix);
        data.extend_from_slice(br#"{"content":"#);
        simd_json::to_writer(&mut data, text)?;
        data.extend_from_slice(br#"},"finish_reason":null}]}"#);
        self.context.pad_delta_json(&mut data);
        Ok(Event::data(Bytes::from(data)))
    }
    fn chat_arguments(&self, index: usize, args: &str) -> Result<Event> {
        let mut data = Vec::with_capacity(
            self.context
                .delta_capacity(self.chat_prefix.len() + args.len() + 104),
        );
        data.extend_from_slice(&self.chat_prefix);
        data.extend_from_slice(br#"{"tool_calls":[{"index":"#);
        write!(&mut data, "{index}")?;
        data.extend_from_slice(br#", "function":{"arguments":"#);
        simd_json::to_writer(&mut data, args)?;
        data.extend_from_slice(br#"}}]},"finish_reason":null}]}"#);
        self.context.pad_delta_json(&mut data);
        Ok(Event::data(Bytes::from(data)))
    }
    fn chat<D: Serialize>(&self, delta: D, finish: Value) -> Result<Event> {
        let active = finish.is_null();
        let event = Event::serialized(
            None,
            &ChatChunk {
                id: &self.id,
                object: "chat.completion.chunk",
                created: self.created,
                model: &self.model,
                service_tier: self.service_tier.as_deref(),
                choices: [ChatChoice {
                    index: 0,
                    delta,
                    finish_reason: finish,
                }],
            },
        )?;
        Ok(if active {
            self.context.pad_delta(event)
        } else {
            event
        })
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
    fn set_response_context(&mut self, context: super::super::ResponseContext) {
        self.context = context;
    }
    fn encode_text_into(&mut self, t: &str, out: &mut Vec<Event>) -> Result<()> {
        if self.ended {
            return Err(protocol("encode after End"));
        }
        if !self.started || self.reason.is_some() {
            return Err(protocol("Text outside active stream"));
        }
        out.push(self.chat_text(t)?);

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
        if !args.is_empty() {
            self.tools.get_mut(&index).expect("known tool").args_seen = true;
        }
        // Accumulate only when the target requires a complete object.

        out.push(self.chat_arguments(index, args)?);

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
                self.cache_chat_prefix()?;

                out.push(self.chat(json!({"role":"assistant","content":""}), Value::Null)?);
            }
            Delta::Heartbeat => {
                out.push(Event {
                    comments: vec![" restai heartbeat".into()],
                    ..Event::default()
                });
            }
            Delta::Text(t) => return self.encode_text(&t),
            Delta::TextWithLogprobs { text, logprobs } => {
                if !self.started || self.reason.is_some() {
                    return Err(protocol("text outside active stream"));
                }
                let chunk = json!({"id":self.id,"object":"chat.completion.chunk","created":self.created,
                    "model":self.model,"choices":[{"index":0,"delta":{"content":text},
                    "logprobs":{"content":logprobs,"refusal":null},"finish_reason":null}]});
                out.push(self.context.pad_delta(Event::json(None, &chunk)?));
            }
            Delta::Reasoning(t) => {
                if !self.started || self.reason.is_some() {
                    return Err(protocol("reasoning outside active stream"));
                }
                out.push(self.chat(json!({"reasoning_content":t}), Value::Null)?);
            }
            Delta::ReasoningDetails(details) => {
                if !self.started || self.reason.is_some() {
                    return Err(protocol("reasoning outside active stream"));
                }
                if details.iter().any(|d| !d.is_object()) {
                    return Err(protocol("reasoning detail must be object"));
                }
                out.push(self.chat(json!({"reasoning_details":details}), Value::Null)?);
            }
            Delta::ReasoningEnd => {
                if !self.started || self.reason.is_some() {
                    return Err(protocol("reasoning end outside active stream"));
                }
            }
            Delta::ReasoningSignature(_) | Delta::RedactedThinking(_) => {
                return Err(Error::Unsupported(
                    "signed/redacted thinking requires native Messages".into(),
                ));
            }
            Delta::Annotations(annotations) => {
                if !self.started || self.reason.is_some() {
                    return Err(protocol("annotations outside active stream"));
                }
                let mut delta = json!({});
                super::response::attach_annotations(&mut delta, annotations);
                out.push(self.chat(delta, Value::Null)?);
            }
            Delta::Refusal(t) => {
                if !self.started || self.reason.is_some() {
                    return Err(protocol("refusal outside active stream"));
                }
                out.push(self.chat(json!({"refusal":t}), Value::Null)?);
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
                let mut call = json!({"index":index,"id":id,"type":"function","function":{"name":name,"arguments":""}});
                super::attach_google_tool_signature(&mut call, thought_signature.as_deref());
                out.push(self.chat(json!({"tool_calls":[call]}), Value::Null)?);

                self.tools.insert(index, ToolState { args_seen: false });
            }
            Delta::ToolArguments { index, json: args } => {
                return self.encode_arguments(index, &args);
            }
            Delta::OpenaiMetadata(metadata) => {
                if !self.started {
                    return Err(protocol("serving metadata before start"));
                }
                if let Some(tier) = &metadata.service_tier {
                    self.service_tier = Some(tier.clone());
                }
                if metadata.moderation.is_some() {
                    let mut event = json!({"id":self.id, "object":"chat.completion.chunk",
                        "model":self.model, "created":self.created, "choices":[]});
                    super::super::serving::write(Some(&metadata), true, &mut event)?;
                    out.push(Event::json(None, &event)?);
                }
            }
            Delta::Usage(u) => self.usage = u,
            Delta::Finish(reason) => {
                if !self.started || self.reason.is_some() {
                    return Err(protocol("invalid Finish"));
                }
                for (index, tool) in &self.tools {
                    if !tool.args_seen {
                        out.push(self.chat(
                            json!({"tool_calls":[{"index":index,"function":{"arguments":"{}"}}]}),
                            Value::Null,
                        )?);
                    }
                }

                self.reason = Some(reason);
                out.push(self.chat(json!({}), json!(super::response::wire_reason(reason)?))?);
            }
            Delta::End => {
                self.reason.ok_or_else(|| protocol("End without Finish"))?;
                if self.include_usage {
                    out.push(Event::json(None,&json!({"id":self.id,"object":"chat.completion.chunk","created":self.created,"model":self.model,"choices":[],"usage":super::response::wire_usage(self.usage)}))?);
                }
                out.push(Event::data("[DONE]"));

                self.ended = true;
            }
        }
        Ok(out)
    }
}

#[derive(Serialize)]
struct ChatChunk<'a, D> {
    id: &'a str,
    object: &'static str,
    created: u64,
    model: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    service_tier: Option<&'a str>,
    choices: [ChatChoice<D>; 1],
}
#[derive(Serialize)]
struct ChatChoice<D> {
    index: usize,
    delta: D,
    finish_reason: Value,
}
