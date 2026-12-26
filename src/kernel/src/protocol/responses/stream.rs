use super::super::adapter::ParsedStreamUsage;
use super::super::response_support::{token_probs, with_probs};
use super::super::{Completion, Content, Delta, StopReason, StreamDecoder, StreamEncoder, Usage};
use crate::{Error, Result, billing::BillingRecord, json::Ref, sse::Event};
use serde_json::{Value, json};
use std::collections::BTreeMap;
fn invalid(s: &str) -> Error {
    Error::Protocol(s.into())
}
fn string<'a>(v: Ref<'a>, k: &str) -> Result<&'a str> {
    v.at(k)
        .as_str()
        .ok_or_else(|| invalid("Responses missing/string field"))
}
fn index(v: Ref<'_>, k: &str) -> Result<usize> {
    let n = v
        .at(k)
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| invalid("Responses missing/invalid index"))?;
    if n >= 128 {
        return Err(Error::Limit("Responses item/part count"));
    }
    Ok(n)
}
fn arguments_match(left: &str, right: &str) -> Result<bool> {
    if left == right {
        return Ok(true);
    }
    Ok(crate::json::from_str::<Value>(left)? == crate::json::from_str::<Value>(right)?)
}
fn arguments_match_if_complete(left: &str, right: &str) -> bool {
    arguments_match(left, right).unwrap_or(false)
}
struct TrackedPart {
    value: Content,
    text_done: bool,
    part_done: bool,
    annotations: Vec<Value>,
    logprobs: Vec<Value>,
    annotation_events: usize,
}
struct TrackedItem {
    id: String,
    call: Option<(String, String)>,
    reasoning: bool,
    args: String,
    args_done: bool,
    parts: Vec<TrackedPart>,
    done: bool,
}
impl TrackedItem {
    fn content(&self) -> Result<Vec<Content>> {
        if let Some((id, name)) = &self.call {
            let arguments: Value = crate::json::from_str(&self.args)?;
            if !arguments.is_object() {
                return Err(invalid("Responses arguments must be object"));
            }
            Ok(vec![Content::ToolCall {
                thought_signature: None,
                id: id.clone(),
                name: name.clone(),
                arguments,
            }])
        } else {
            let mut content = Vec::new();
            for part in &self.parts {
                content.push(with_probs(part.value.clone(), part.logprobs.clone())?);
                if !part.annotations.is_empty() {
                    content.push(Content::Annotations(part.annotations.clone()));
                }
            }
            Ok(content)
        }
    }
    fn matches(&self, v: Ref<'_>) -> Result<bool> {
        if string(v, "id")? != self.id {
            return Ok(false);
        }
        if let Some((id, name)) = &self.call {
            Ok(v.at("type") == "function_call"
                && string(v, "call_id")? == id
                && string(v, "name")? == name
                && arguments_match(string(v, "arguments")?, &self.args)?)
        } else if self.reasoning {
            if v.at("type") != "reasoning" {
                return Ok(false);
            }
            let parts = v
                .at("summary")
                .as_array()
                .ok_or_else(|| invalid("Responses reasoning summary"))?;
            if parts.len() != self.parts.len() {
                return Ok(false);
            }
            for (raw, stored) in parts.iter().zip(&self.parts) {
                let text = match &stored.value {
                    Content::Reasoning { text, .. } => text.as_str(),
                    _ => return Ok(false),
                };
                if raw.at("type") != "summary_text" || raw.at("text").as_str() != Some(text) {
                    return Ok(false);
                }
            }
            Ok(true)
        } else {
            if v.at("type") != "message" || v.at("role") != "assistant" {
                return Ok(false);
            }
            let parts = v
                .at("content")
                .as_array()
                .ok_or_else(|| invalid("Responses message parts"))?;
            if parts.len() != self.parts.len() {
                return Ok(false);
            }
            for (raw, stored) in parts.iter().zip(&self.parts) {
                if super::super::media::decode_output_part(raw)? != stored.value
                    || token_probs(raw.at("logprobs"))? != stored.logprobs
                    || super::super::media::annotations(raw.at("annotations"))?
                        != stored.annotations
                {
                    return Ok(false);
                }
            }
            Ok(true)
        }
    }
}
pub(super) struct Decoder {
    max: usize,
    identity: Option<(String, String)>,
    progress: bool,
    ended: bool,
    items: BTreeMap<usize, TrackedItem>,
    retained: usize,
    billing: Option<BillingRecord>,
    observed_usage: Option<Box<ParsedStreamUsage>>,
    final_usage: bool,
    content: bool,
    last_sequence: Option<u64>,
}
impl Decoder {
    pub(super) fn new(max: usize) -> Self {
        Self {
            max,
            identity: None,
            progress: false,
            ended: false,
            items: BTreeMap::new(),
            retained: 0,
            billing: None,
            observed_usage: None,
            final_usage: false,
            content: false,
            last_sequence: None,
        }
    }
    fn retain(&mut self, n: usize) -> Result<()> {
        self.retained = self.retained.saturating_add(n);
        if self.retained > self.max {
            return Err(Error::Limit("Responses retained output"));
        }
        Ok(())
    }
    fn item(&mut self, v: Ref<'_>) -> Result<&mut TrackedItem> {
        let i = index(v, "output_index")?;
        let item = self
            .items
            .get_mut(&i)
            .ok_or_else(|| invalid("unknown Responses output item"))?;
        if item.done
            || v.get("item_id")
                .is_some_and(|id| id.as_str() != Some(item.id.as_str()))
        {
            return Err(invalid("Responses item identity/state mismatch"));
        }
        Ok(item)
    }
    fn identity(&self, r: Ref<'_>) -> Result<()> {
        let (id, model) = self
            .identity
            .as_ref()
            .ok_or_else(|| invalid("Responses has not started"))?;
        if string(r, "id")? != id || string(r, "model")? != model {
            return Err(invalid("Responses response identity changed"));
        }
        Ok(())
    }
}
impl StreamDecoder for Decoder {
    fn enable_usage_observation(&mut self) -> bool {
        self.observed_usage = Some(Box::default());
        true
    }
    fn take_usage_observation(&mut self) -> Option<(&BillingRecord, Result<bool>)> {
        self.observed_usage.as_mut()?.take()
    }
    fn enable_billing(&mut self) -> bool {
        self.billing = Some(Default::default());
        true
    }
    fn billing(&self) -> Option<&BillingRecord> {
        self.billing.as_ref()
    }
    fn billing_complete(&self) -> bool {
        self.final_usage
    }
    fn enable_content_observation(&mut self) {}
    fn has_content(&self) -> bool {
        self.content
    }
    fn is_complete(&self) -> bool {
        self.ended
    }
    fn decode(&mut self, event: Event) -> Result<Vec<Delta>> {
        if self.ended {
            return Err(invalid("Responses event after terminal"));
        }
        if event.data.is_empty() {
            return Ok(Vec::new());
        }
        if event.data.len() > self.max {
            return Err(Error::Limit("Responses event bytes"));
        }
        crate::json::with_slice(&event.data, |v| {
            if let Some(usage) = &mut self.observed_usage {
                usage.observe(|record| super::stream_usage_ref(record, v));
            }
            let n = v
                .at("sequence_number")
                .as_u64()
                .ok_or_else(|| invalid("Responses sequence missing/invalid"))?;
            if self.last_sequence.is_some_and(|old| n <= old) {
                return Err(invalid("regressing Responses sequence"));
            }
            self.last_sequence = Some(n);
            let kind = string(v, "type")?;
            if event.event.as_deref().is_some_and(|k| k != kind) {
                return Err(invalid("Responses SSE event/type mismatch"));
            }
            let mut out = Vec::new();
            if self.identity.is_none() {
                if kind != "response.created" {
                    return Err(invalid("Responses stream must start with response.created"));
                }
                let r = v.at("response");
                let id = string(r, "id")?;
                let model = string(r, "model")?;
                if r.at("status") != "in_progress" {
                    return Err(invalid("Responses start status"));
                }
                self.retain(id.len().saturating_add(model.len()))?;
                self.identity = Some((id.into(), model.into()));
                out.push(Delta::Start {
                    id: id.into(),
                    model: model.into(),
                    usage: Usage::default(),
                });
                return Ok(out);
            }
            match kind {
                "response.created" => return Err(invalid("duplicate Responses start")),
                "response.in_progress" => {
                    self.identity(v.at("response"))?;
                    if self.progress
                        || !self.items.is_empty()
                        || v.at("response").at("status") != "in_progress"
                    {
                        return Err(invalid("invalid Responses progress event"));
                    }
                    self.progress = true;
                }
                "response.output_item.added" => {
                    let i = index(v, "output_index")?;
                    if self.items.contains_key(&i) || self.items.len() >= 128 {
                        return Err(invalid("duplicate/too many Responses items"));
                    }
                    let raw = v.at("item");
                    let id = string(raw, "id")?;
                    let (call, reasoning) = match raw.at("type").as_str() {
                        Some("message")
                            if raw.at("role") == "assistant"
                                && raw.at("content").as_array().is_some_and(|a| a.is_empty()) =>
                        {
                            (None, false)
                        }
                        Some("function_call") if raw.at("arguments") == "" => (
                            Some((
                                string(raw, "call_id")?.to_owned(),
                                string(raw, "name")?.to_owned(),
                            )),
                            false,
                        ),
                        // Visible reasoning starts empty and fills through
                        // summary part/delta events; encrypted state stays native.
                        Some("reasoning")
                            if raw.at("summary").as_array().is_some_and(|a| a.is_empty()) =>
                        {
                            (None, true)
                        }
                        _ => return Err(Error::Unsupported(
                            "Responses provider/nonempty initial item requires native passthrough"
                                .into(),
                        )),
                    };
                    self.retain(
                        id.len() + call.as_ref().map_or(0, |(id, name)| id.len() + name.len()),
                    )?;
                    if let Some((id, name)) = &call {
                        out.push(Delta::ToolStart {
                            thought_signature: None,
                            index: i,
                            id: id.clone(),
                            name: name.clone(),
                        });
                    }
                    self.items.insert(
                        i,
                        TrackedItem {
                            id: id.into(),
                            call,
                            reasoning,
                            args: String::new(),
                            args_done: false,
                            parts: Vec::new(),
                            done: false,
                        },
                    );
                }
                "response.content_part.added" => {
                    let p = index(v, "content_index")?;
                    let content = super::super::media::decode_openai(v.at("part"))?;
                    if !matches!(&content, Content::Text(t) | Content::Refusal(t) if t.is_empty()) {
                        return Err(Error::Unsupported(
                            "Responses initial content must be empty text/refusal".into(),
                        ));
                    }
                    let item = self.item(v)?;
                    if item.call.is_some() || p != item.parts.len() {
                        return Err(invalid("invalid Responses content index"));
                    }
                    item.parts.push(TrackedPart {
                        value: content,
                        text_done: false,
                        part_done: false,
                        annotations: Vec::new(),
                        logprobs: Vec::new(),
                        annotation_events: 0,
                    });
                }
                "response.output_text.delta" | "response.refusal.delta" => {
                    let text = string(v, "delta")?;
                    let logprobs = token_probs(v.at("logprobs"))?;
                    if !logprobs.is_empty() {
                        if kind != "response.output_text.delta" {
                            return Err(invalid("unexpected refusal logprobs"));
                        }
                        self.retain(crate::json::to_vec(&logprobs)?.len())?;
                    }
                    self.retain(text.len())?;
                    self.content |= !text.is_empty();
                    let p = index(v, "content_index")?;
                    let part = self
                        .item(v)?
                        .parts
                        .get_mut(p)
                        .ok_or_else(|| invalid("unknown Responses content part"))?;
                    if part.text_done || part.part_done {
                        return Err(invalid("Responses content after done"));
                    }
                    match &mut part.value {
                        Content::Text(all) if kind == "response.output_text.delta" => {
                            all.push_str(text);
                            if logprobs.is_empty() {
                                out.push(Delta::Text(text.into()));
                            } else {
                                part.logprobs.extend_from_slice(&logprobs);
                                out.push(Delta::TextWithLogprobs {
                                    text: text.into(),
                                    logprobs,
                                });
                            }
                        }
                        Content::Refusal(all) if kind == "response.refusal.delta" => {
                            all.push_str(text);
                            out.push(Delta::Refusal(text.into()));
                        }
                        _ => return Err(invalid("Responses content type changed")),
                    }
                }
                "response.output_text.done" | "response.refusal.done" => {
                    let p = index(v, "content_index")?;
                    let part = self
                        .item(v)?
                        .parts
                        .get_mut(p)
                        .ok_or_else(|| invalid("unknown Responses done part"))?;
                    if part.text_done || part.part_done {
                        return Err(invalid("duplicate Responses done content"));
                    }
                    let mut probs = token_probs(v.at("logprobs"))?;
                    if !probs.is_empty() {
                        if kind != "response.output_text.done" || !probs.starts_with(&part.logprobs)
                        {
                            return Err(invalid("Responses output_text.done logprobs mismatch"));
                        }
                        probs.drain(..part.logprobs.len());
                    }
                    let (full, existing, refusal) = match &mut part.value {
                        Content::Text(text) if kind == "response.output_text.done" => {
                            (string(v, "text")?, text, false)
                        }
                        Content::Refusal(text) if kind == "response.refusal.done" => {
                            (string(v, "refusal")?, text, true)
                        }
                        _ => return Err(invalid("Responses done content type mismatch")),
                    };
                    let suffix = full
                        .strip_prefix(existing.as_str())
                        .ok_or_else(|| invalid("Responses done content mismatch"))?;
                    let mut extra = suffix.len();
                    if !suffix.is_empty() {
                        existing.push_str(suffix);
                        if probs.is_empty() {
                            out.push(if refusal {
                                Delta::Refusal(suffix.into())
                            } else {
                                Delta::Text(suffix.into())
                            });
                        } else {
                            extra = extra.saturating_add(crate::json::to_vec(&probs)?.len());
                            part.logprobs.extend_from_slice(&probs);
                            out.push(Delta::TextWithLogprobs {
                                text: suffix.into(),
                                logprobs: probs,
                            });
                        }
                    } else if !probs.is_empty() {
                        return Err(invalid(
                            "Responses done probabilities have no corresponding text",
                        ));
                    }
                    part.text_done = true;
                    self.retain(extra)?;
                    self.content |= !suffix.is_empty();
                }
                "response.output_text.annotation.added" => {
                    let p = index(v, "content_index")?;
                    let annotation_index = index(v, "annotation_index")?;
                    let annotation = json!([v.at("annotation").to_owned()]);
                    let annotations = super::super::media::annotations(Ref::Compat(&annotation))?;
                    self.retain(crate::json::to_vec(&annotation)?.len())?;
                    let part = self
                        .item(v)?
                        .parts
                        .get_mut(p)
                        .ok_or_else(|| invalid("unknown Responses annotated part"))?;
                    if part.part_done
                        || !matches!(part.value, Content::Text(_))
                        || annotation_index != part.annotation_events
                    {
                        return Err(invalid("invalid Responses annotation position"));
                    }
                    part.annotation_events += 1;
                    part.annotations.extend(annotations);
                }
                "response.content_part.done" => {
                    let p = index(v, "content_index")?;
                    let raw = v.at("part");
                    let content = super::super::media::decode_output_part(raw)?;
                    let logprobs = token_probs(raw.at("logprobs"))?;
                    let annotations = super::super::media::annotations(raw.at("annotations"))?;
                    self.retain(crate::json::to_vec(&annotations)?.len())?;
                    let part = self
                        .item(v)?
                        .parts
                        .get_mut(p)
                        .ok_or_else(|| invalid("unknown Responses done part"))?;
                    if part.part_done
                        || !annotations.starts_with(&part.annotations)
                        || logprobs != part.logprobs
                    {
                        return Err(invalid("Responses content_part.done mismatch"));
                    }
                    let mut extra = 0;
                    if part.value != content {
                        let (full, seen, refusal) = match (&content, &part.value) {
                            (Content::Text(full), Content::Text(seen)) => (full, seen, false),
                            (Content::Refusal(full), Content::Refusal(seen)) => (full, seen, true),
                            _ => return Err(invalid("Responses final part type mismatch")),
                        };
                        let suffix = full
                            .strip_prefix(seen.as_str())
                            .filter(|_| !part.text_done)
                            .ok_or_else(|| invalid("Responses final part contradicts text"))?;
                        extra = suffix.len();
                        if !suffix.is_empty() {
                            out.push(if refusal {
                                Delta::Refusal(suffix.into())
                            } else {
                                Delta::Text(suffix.into())
                            });
                        }
                    }
                    part.value = content;
                    part.text_done = true;
                    if !annotations.is_empty() {
                        out.push(Delta::Annotations(annotations.clone()));
                    }
                    part.annotations = annotations;
                    part.part_done = true;
                    self.retain(extra)?;
                    self.content |= extra > 0;
                }
                "response.reasoning_summary_part.added" => {
                    let p = index(v, "summary_index")?;
                    if v.at("part").at("type") != "summary_text"
                        || v.at("part").at("text").as_str() != Some("")
                    {
                        return Err(Error::Unsupported(
                            "Responses initial reasoning summary must be empty text".into(),
                        ));
                    }
                    let item = self.item(v)?;
                    if item.call.is_some() || !item.reasoning || p != item.parts.len() {
                        return Err(invalid("invalid Responses reasoning summary index"));
                    }
                    item.parts.push(TrackedPart {
                        value: Content::Reasoning {
                            text: String::new(),
                            signature: None,
                        },
                        text_done: false,
                        part_done: false,
                        annotations: Vec::new(),
                        logprobs: Vec::new(),
                        annotation_events: 0,
                    });
                }
                "response.reasoning_summary_text.delta" => {
                    let text = string(v, "delta")?;
                    self.retain(text.len())?;
                    self.content |= !text.is_empty();
                    let p = index(v, "summary_index")?;
                    let part = self
                        .item(v)?
                        .parts
                        .get_mut(p)
                        .ok_or_else(|| invalid("unknown Responses reasoning summary part"))?;
                    if part.text_done || part.part_done {
                        return Err(invalid("Responses reasoning after done"));
                    }
                    match &mut part.value {
                        Content::Reasoning { text: all, .. } => {
                            all.push_str(text);
                            out.push(Delta::Reasoning(text.into()));
                        }
                        _ => return Err(invalid("Responses reasoning type changed")),
                    }
                }
                "response.reasoning_summary_text.done" => {
                    let p = index(v, "summary_index")?;
                    let part = self
                        .item(v)?
                        .parts
                        .get_mut(p)
                        .ok_or_else(|| invalid("unknown Responses reasoning done part"))?;
                    let matches = match &part.value {
                        Content::Reasoning { text, .. } => string(v, "text")? == text,
                        _ => false,
                    };
                    if part.text_done || !matches {
                        return Err(invalid("Responses reasoning done mismatch"));
                    }
                    part.text_done = true;
                }
                "response.reasoning_summary_part.done" => {
                    let p = index(v, "summary_index")?;
                    let text = v.at("part").at("text").as_str();
                    let part = self
                        .item(v)?
                        .parts
                        .get_mut(p)
                        .ok_or_else(|| invalid("unknown Responses reasoning done part"))?;
                    let matches = match &part.value {
                        Content::Reasoning { text: all, .. } => {
                            v.at("part").at("type") == "summary_text" && text == Some(all.as_str())
                        }
                        _ => false,
                    };
                    if !part.text_done || part.part_done || !matches {
                        return Err(invalid("Responses reasoning part done mismatch"));
                    }
                    part.part_done = true;
                }
                "response.function_call_arguments.delta" => {
                    let text = string(v, "delta")?;
                    self.retain(text.len())?;
                    self.content |= !text.is_empty();
                    let item = self.item(v)?;
                    if item.call.is_none() || item.args_done {
                        return Err(invalid("Responses arguments outside active call"));
                    }
                    item.args.push_str(text);
                    out.push(Delta::ToolArguments {
                        index: index(v, "output_index")?,
                        json: text.into(),
                    });
                }
                "response.function_call_arguments.done" => {
                    let arguments = string(v, "arguments")?;
                    let i = index(v, "output_index")?;
                    let item = self.item(v)?;
                    if item.call.is_none() || item.args_done {
                        return Err(invalid("Responses arguments.done mismatch"));
                    }
                    let mut extra = 0;
                    if !arguments_match_if_complete(arguments, &item.args) {
                        let suffix = arguments
                            .strip_prefix(item.args.as_str())
                            .ok_or_else(|| invalid("Responses arguments.done mismatch"))?;
                        extra = suffix.len();
                        item.args.push_str(suffix);
                        if !suffix.is_empty() {
                            out.push(Delta::ToolArguments {
                                index: i,
                                json: suffix.into(),
                            });
                        }
                    }
                    item.content()?;
                    item.args_done = true;
                    self.retain(extra)?;
                    self.content |= extra > 0;
                }
                "response.output_item.done" => {
                    let raw = v.at("item");
                    let i = index(v, "output_index")?;
                    let item = self.item(v)?;
                    let mut extra = 0;
                    if item.call.is_some() && !item.args_done {
                        let full = string(raw, "arguments")?;
                        if !arguments_match_if_complete(full, &item.args) {
                            let suffix =
                                full.strip_prefix(item.args.as_str()).ok_or_else(|| {
                                    invalid("Responses item contradicts tool arguments")
                                })?;
                            extra = suffix.len();
                            item.args.push_str(suffix);
                            if !suffix.is_empty() {
                                out.push(Delta::ToolArguments {
                                    index: i,
                                    json: suffix.into(),
                                });
                            }
                        }
                        item.content()?;
                        item.args_done = true;
                    }
                    if item.parts.iter().any(|p| !p.part_done) || !item.matches(raw)? {
                        return Err(invalid("Responses output_item.done mismatch"));
                    }
                    item.done = true;
                    self.retain(extra)?;
                    self.content |= extra > 0;
                }
                "response.completed" | "response.incomplete" => {
                    let r = v.at("response");
                    self.identity(r)?;
                    if r.at("status").as_str() != kind.strip_prefix("response.") {
                        return Err(invalid("Responses terminal status mismatch"));
                    }
                    let raw = r
                        .at("output")
                        .as_array()
                        .ok_or_else(|| invalid("Responses terminal output"))?;
                    if raw.len() != self.items.len() || self.items.values().any(|i| !i.done) {
                        return Err(invalid("Responses terminal missing output lifecycle"));
                    }
                    let mut expected = Vec::new();
                    for (raw, item) in raw.iter().zip(self.items.values()) {
                        if !item.matches(raw)? {
                            return Err(invalid("Responses terminal item mismatch"));
                        }
                        expected.extend(item.content()?);
                    }
                    let c = super::response::decode(r)?;
                    if c.content != expected {
                        return Err(invalid("Responses terminal differs from deltas"));
                    }
                    if let Some(b) = &mut self.billing {
                        super::response::usage(b, r)?;
                        self.final_usage = b.input_tokens.is_some() && b.output_tokens.is_some();
                    }
                    if let Some(metadata) = c.openai_metadata {
                        out.push(Delta::OpenaiMetadata(metadata));
                    }
                    out.extend([Delta::Usage(c.usage), Delta::Finish(c.reason), Delta::End]);
                    self.ended = true;
                }
                "error" | "response.failed" => return Err(invalid("Responses upstream failed")),
                _ => {
                    return Err(Error::Unsupported(format!(
                        "Responses stream event {kind} requires native passthrough"
                    )));
                }
            }
            Ok(out)
        })
    }
    fn finish(&mut self) -> Result<Vec<Delta>> {
        if !self.ended {
            return Err(invalid("truncated Responses stream"));
        }
        Ok(Vec::new())
    }
}

struct Item {
    output_index: usize,
    part: Content,
    args: String,
    annotations: Vec<Value>,
    logprobs: Vec<Value>,
}
pub(super) struct Encoder {
    context: super::super::ResponseContext,
    metadata: Option<Box<super::super::OpenaiResponseMetadata>>,
    model: String,
    id: String,
    created: u64,
    max: usize,
    retained: usize,
    sequence: u64,
    started: bool,
    ended: bool,
    reason: Option<StopReason>,
    usage: Usage,
    items: Vec<Item>,
    tools: BTreeMap<usize, usize>,
    text: Option<usize>,
    refusal: Option<usize>,
    reasoning: Option<usize>,
}
impl Encoder {
    pub(super) fn new(model: &str, max: usize) -> Self {
        Self {
            model: model.into(),
            id: String::new(),
            created: crate::clock::now(),
            context: Default::default(),
            metadata: None,
            max,
            retained: model.len(),
            sequence: 0,
            started: false,
            ended: false,
            reason: None,
            usage: Usage::default(),
            items: Vec::new(),
            tools: BTreeMap::new(),
            text: None,
            refusal: None,
            reasoning: None,
        }
    }
    fn retain(&mut self, n: usize) -> Result<()> {
        self.retained = self.retained.saturating_add(n);
        if self.retained > self.max {
            return Err(Error::Limit("Responses retained output"));
        }
        Ok(())
    }
    fn event(&mut self, kind: &str, mut v: Value) -> Result<Event> {
        if matches!(
            kind,
            "response.output_text.delta" | "response.output_text.done"
        ) && v.get("logprobs").is_none()
        {
            v["logprobs"] = json!([]);
        }
        if let Some(response) = v.get_mut("response") {
            self.context.apply(response);
        }
        v["type"] = json!(kind);
        v["sequence_number"] = json!(self.sequence);
        self.sequence = self
            .sequence
            .checked_add(1)
            .ok_or(Error::Limit("Responses sequence"))?;
        let event = Event::json(Some(kind), &v)?;
        Ok(if kind.ends_with(".delta") {
            self.context.pad_delta(event)
        } else {
            event
        })
    }
    fn response(&self, status: &str, output: Vec<Value>) -> Value {
        json!({"id":self.id,"object":"response","created_at":self.created,"status":status,"error":null,"incomplete_details":null,"model":self.model,"output":output,"usage":null,"tools":[],"tool_choice":"auto","parallel_tool_calls":true})
    }
    fn item_value(&self, index: usize, done: bool) -> Result<Value> {
        let item = &self.items[index];
        match &item.part {
            Content::Refusal(text) => Ok(
                json!({"type":"message","id":format!("msg_{}_{}",self.id,index),"status":if done{"completed"}else{"in_progress"},"role":"assistant","content":if done{vec![json!({"type":"refusal","refusal":text})]}else{vec![]}}),
            ),
            Content::Text(text) => Ok(
                json!({"type":"message","id":format!("msg_{}_{}",self.id,index),"status":if done{"completed"}else{"in_progress"},"role":"assistant","content":if done{vec![json!({"type":"output_text","text":text,"annotations":item.annotations,"logprobs":item.logprobs})]}else{vec![]}}),
            ),
            Content::ToolCall { id, name, .. } => Ok(
                json!({"type":"function_call","id":format!("fc_{}_{}",self.id,index),"status":if done{"completed"}else{"in_progress"},"call_id":id,"name":name,"arguments":if done{item.args.as_str()}else{""}}),
            ),
            Content::Reasoning { text, .. } => Ok(
                json!({"type":"reasoning","id":format!("rs_{}_{}",self.id,index),"summary":if done{vec![json!({"type":"summary_text","text":text})]}else{vec![]}}),
            ),
            _ => Err(Error::Unsupported("Responses stream content".into())),
        }
    }
    /// Closes the active reasoning summary part (text.done + part.done). No-op
    /// when no reasoning item is open; chat upstreams may omit ReasoningEnd
    /// only when they never started reasoning.
    fn close_reasoning(&mut self, out: &mut Vec<Event>) -> Result<()> {
        let index = match self.reasoning.take() {
            Some(index) => index,
            None => return Ok(()),
        };
        let text = match &self.items[index].part {
            Content::Reasoning { text, .. } => text.clone(),
            _ => return Err(invalid("Responses reasoning slot corrupted")),
        };
        out.push(self.event("response.reasoning_summary_text.done", json!({"item_id":format!("rs_{}_{}",self.id,index),"output_index":index,"summary_index":0,"text":text}))?);
        out.push(self.event("response.reasoning_summary_part.done", json!({"item_id":format!("rs_{}_{}",self.id,index),"output_index":index,"summary_index":0,"part":{"type":"summary_text","text":text}}))?);
        Ok(())
    }
}
impl StreamEncoder for Encoder {
    fn set_response_context(&mut self, context: super::super::ResponseContext) {
        self.context = context;
    }
    fn encode(&mut self, delta: Delta) -> Result<Vec<Event>> {
        if self.ended {
            return Err(invalid("Responses encode after terminal"));
        }
        let mut out = Vec::new();
        match delta {
            // Unsigned visible reasoning (chat-upstream reasoning_content
            // deltas) surfaces as a native reasoning item with one
            // summary_text part. Signed/redacted/structured reasoning holds
            // opaque provider state and stays native-only.
            Delta::Reasoning(text) => {
                if !self.started || self.reason.is_some() {
                    return Err(invalid("Responses reasoning outside active stream"));
                }
                self.retain(text.len())?;
                let index = match self.reasoning {
                    Some(index) => index,
                    None => {
                        if self.items.len() >= 128 {
                            return Err(Error::Limit("Responses output items"));
                        }
                        let index = self.items.len();
                        self.items.push(Item {
                            output_index: index,
                            part: Content::Reasoning {
                                text: String::new(),
                                signature: None,
                            },
                            args: String::new(),
                            annotations: Vec::new(),
                            logprobs: Vec::new(),
                        });
                        self.reasoning = Some(index);
                        self.text = None;
                        self.refusal = None;
                        out.push(self.event(
                            "response.output_item.added",
                            json!({"output_index":index,"item":self.item_value(index,false)?}),
                        )?);
                        out.push(self.event("response.reasoning_summary_part.added", json!({"item_id":format!("rs_{}_{}",self.id,index),"output_index":index,"summary_index":0,"part":{"type":"summary_text","text":""}}))?);
                        index
                    }
                };
                if let Content::Reasoning { text: all, .. } = &mut self.items[index].part {
                    all.push_str(&text);
                } else {
                    return Err(invalid("Responses reasoning slot corrupted"));
                }
                out.push(self.event("response.reasoning_summary_text.delta", json!({"item_id":format!("rs_{}_{}",self.id,index),"output_index":index,"summary_index":0,"delta":text}))?);
            }
            Delta::ReasoningEnd => self.close_reasoning(&mut out)?,
            Delta::ReasoningSignature(_)
            | Delta::RedactedThinking(_)
            | Delta::ReasoningDetails(_) => {
                return Err(Error::Unsupported(
                    "reasoning stream needs native provider events".into(),
                ));
            }
            Delta::Start { id, model, usage } => {
                if self.started {
                    return Err(invalid("duplicate Responses start"));
                }
                self.retain(id.len())?;
                self.id = id;
                if self.model.is_empty() {
                    self.retain(model.len())?;
                    self.model = model;
                }
                self.usage = usage;
                self.started = true;
                out.push(self.event(
                    "response.created",
                    json!({"response":self.response("in_progress",vec![])}),
                )?);
                out.push(self.event(
                    "response.in_progress",
                    json!({"response":self.response("in_progress",vec![])}),
                )?);
            }
            Delta::Heartbeat => out.push(Event {
                comments: vec![" restai heartbeat".into()],
                ..Default::default()
            }),
            delta @ (Delta::Text(_) | Delta::TextWithLogprobs { .. } | Delta::Refusal(_)) => {
                let (text, refusal, logprobs) = match delta {
                    Delta::Text(t) => (t, false, Vec::new()),
                    Delta::TextWithLogprobs { text, logprobs } => (text, false, logprobs),
                    Delta::Refusal(t) => (t, true, Vec::new()),
                    _ => unreachable!(),
                };
                let kind = if refusal { "refusal" } else { "output_text" };
                if !self.started || self.reason.is_some() {
                    return Err(invalid("Responses text outside active stream"));
                }
                self.close_reasoning(&mut out)?;
                self.retain(text.len())?;
                let index = if let Some(index) = if refusal { self.refusal } else { self.text } {
                    index
                } else {
                    if self.items.len() >= 128 {
                        return Err(Error::Limit("Responses output items"));
                    }
                    let index = self.items.len();
                    self.items.push(Item {
                        output_index: index,
                        part: if refusal {
                            Content::Refusal(String::new())
                        } else {
                            Content::Text(String::new())
                        },
                        args: String::new(),
                        annotations: Vec::new(),
                        logprobs: Vec::new(),
                    });
                    if refusal {
                        self.refusal = Some(index);
                        self.text = None;
                    } else {
                        self.text = Some(index);
                        self.refusal = None;
                    }
                    out.push(self.event(
                        "response.output_item.added",
                        json!({"output_index":index,"item":self.item_value(index,false)?}),
                    )?);
                    out.push(self.event("response.content_part.added",json!({"item_id":format!("msg_{}_{}",self.id,index),"output_index":index,"content_index":0,"part":if refusal { json!({"type":"refusal","refusal":""}) } else { json!({"type":"output_text","text":"","annotations":[]}) }}))?);
                    index
                };
                let all = match &mut self.items[index].part {
                    Content::Text(t) | Content::Refusal(t) => t,
                    _ => unreachable!(),
                };
                all.push_str(&text);
                let mut payload = json!({"item_id":format!("msg_{}_{}",self.id,index),"output_index":index,"content_index":0,"delta":text});
                if !logprobs.is_empty() {
                    self.retain(crate::json::to_vec(&logprobs)?.len())?;
                    self.items[index].logprobs.extend_from_slice(&logprobs);
                    payload["logprobs"] = Value::Array(logprobs);
                }
                out.push(self.event(&format!("response.{kind}.delta"), payload)?);
            }
            Delta::Annotations(annotations) => {
                if annotations
                    .iter()
                    .any(|a| a["type"].as_str().is_some_and(|s| s.ends_with("_location")))
                {
                    return Err(Error::Unsupported(
                        "document citation requires native Messages offsets".into(),
                    ));
                }
                let index = self.text.or_else(|| {
                    self.items
                        .iter()
                        .rposition(|item| matches!(item.part, Content::Text(_)))
                });
                if let Some(index) = index {
                    for annotation in annotations {
                        self.retain(crate::json::to_vec(&annotation)?.len())?;
                        let number = self.items[index].annotations.len();
                        self.items[index].annotations.push(annotation.clone());
                        out.push(self.event("response.output_text.annotation.added",json!({"item_id":format!("msg_{}_{}",self.id,index),"output_index":index,"content_index":0,"annotation_index":number,"annotation":annotation}))?);
                    }
                }
            }
            Delta::ToolStart {
                index, id, name, ..
            } => {
                if !self.started
                    || self.reason.is_some()
                    || self.tools.contains_key(&index)
                    || self.items.len() >= 128
                {
                    return Err(invalid("Responses invalid tool start"));
                }
                self.close_reasoning(&mut out)?;
                self.retain(id.len() + name.len())?;
                let i = self.items.len();
                self.text = None;
                self.refusal = None;
                self.tools.insert(index, i);
                self.items.push(Item {
                    output_index: i,
                    part: Content::ToolCall {
                        thought_signature: None,
                        id,
                        name,
                        arguments: json!({}),
                    },
                    args: String::new(),
                    annotations: Vec::new(),
                    logprobs: Vec::new(),
                });
                out.push(self.event(
                    "response.output_item.added",
                    json!({"output_index":i,"item":self.item_value(i,false)?}),
                )?);
            }
            Delta::ToolArguments { index, json: args } => {
                if self.reason.is_some() {
                    return Err(invalid("Responses tool args after finish"));
                }
                self.retain(args.len())?;
                let i = *self
                    .tools
                    .get(&index)
                    .ok_or_else(|| invalid("unknown Responses tool index"))?;
                self.items[i].args.push_str(&args);
                out.push(self.event(
                    "response.function_call_arguments.delta",
                    json!({"item_id":format!("fc_{}_{}",self.id,i),"output_index":i,"delta":args}),
                )?);
            }
            Delta::OpenaiMetadata(metadata) => {
                if !self.started {
                    return Err(invalid("serving metadata before start"));
                }
                if let Some(moderation) = &metadata.moderation {
                    self.retain(crate::json::to_vec(moderation)?.len())?;
                }
                let current = self.metadata.get_or_insert_with(Default::default);
                if metadata.service_tier.is_some() {
                    current.service_tier = metadata.service_tier;
                }
                if metadata.moderation.is_some() {
                    current.moderation = metadata.moderation;
                }
            }
            Delta::Usage(usage) => self.usage = usage,
            Delta::Finish(reason) => {
                if !self.started || self.reason.replace(reason).is_some() {
                    return Err(invalid("invalid Responses finish"));
                }
            }
            Delta::End => {
                let reason = self
                    .reason
                    .ok_or_else(|| invalid("Responses end without finish"))?;
                let mut output = Vec::new();
                let mut canonical = Vec::new();
                for index in 0..self.items.len() {
                    let i = self.items[index].output_index;
                    match self.items[index].part.clone() {
                        content @ (Content::Text(_) | Content::Refusal(_)) => {
                            let (text, refusal) = match &content {
                                Content::Text(t) => (t.clone(), false),
                                Content::Refusal(t) => (t.clone(), true),
                                _ => unreachable!(),
                            };
                            let kind = if refusal { "refusal" } else { "output_text" };
                            let mut done = json!({"item_id":format!("msg_{}_{}",self.id,i),"output_index":i,"content_index":0});
                            done[if refusal { "refusal" } else { "text" }] = json!(text);
                            if !refusal {
                                done["logprobs"] = json!(self.items[index].logprobs);
                            }
                            out.push(self.event(&format!("response.{kind}.done"), done)?);
                            out.push(self.event("response.content_part.done",json!({"item_id":format!("msg_{}_{}",self.id,i),"output_index":i,"content_index":0,"part":if refusal {json!({"type":"refusal","refusal":text})} else {json!({"type":"output_text","text":text,"annotations":self.items[index].annotations,"logprobs":self.items[index].logprobs})}}))?);
                            canonical.push(content);
                        }
                        content @ Content::Reasoning { .. } => {
                            let text = match &content {
                                Content::Reasoning { text, .. } => text.clone(),
                                _ => unreachable!(),
                            };
                            // An upstream that never sent ReasoningEnd still
                            // needs the summary part closed before item.done.
                            if self.reasoning == Some(index) {
                                self.reasoning = None;
                                out.push(self.event("response.reasoning_summary_text.done", json!({"item_id":format!("rs_{}_{}",self.id,i),"output_index":i,"summary_index":0,"text":text}))?);
                                out.push(self.event("response.reasoning_summary_part.done", json!({"item_id":format!("rs_{}_{}",self.id,i),"output_index":i,"summary_index":0,"part":{"type":"summary_text","text":text}}))?);
                            }
                            canonical.push(content);
                        }
                        Content::ToolCall { id, name, .. } => {
                            if self.items[index].args.is_empty() {
                                self.items[index].args = "{}".into();
                                out.push(self.event("response.function_call_arguments.delta", json!({"item_id":format!("fc_{}_{}",self.id,i),"output_index":i,"delta":"{}"}))?);
                            }
                            let arguments: Value = crate::json::from_str(&self.items[index].args)?;
                            if !arguments.is_object() {
                                return Err(invalid("Responses tool args must be object"));
                            }
                            canonical.push(Content::ToolCall {
                                thought_signature: None,
                                id,
                                name,
                                arguments,
                            });
                            out.push(self.event("response.function_call_arguments.done",json!({"item_id":format!("fc_{}_{}",self.id,i),"output_index":i,"arguments":self.items[index].args}))?);
                        }
                        _ => unreachable!(),
                    };
                    let item = self.item_value(index, true)?;
                    out.push(self.event(
                        "response.output_item.done",
                        json!({"output_index":i,"item":item}),
                    )?);
                    output.push(self.item_value(index, true)?);
                }
                let mut response = super::response::encode(&Completion {
                    openai_metadata: self.metadata.take(),
                    id: self.id.clone(),
                    model: self.model.clone(),
                    content: canonical,
                    reason,
                    usage: self.usage,
                })?;
                response["created_at"] = json!(self.created);
                response["output"] = json!(output);
                let kind = if response["status"] == "incomplete" {
                    "response.incomplete"
                } else {
                    "response.completed"
                };
                out.push(self.event(kind, json!({"response":response}))?);
                self.ended = true;
            }
        }
        Ok(out)
    }
}
