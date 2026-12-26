//! Bounded Interactions lifecycle/step codecs. No resume or implicit agent execution.
use super::super::{Content, Delta, StopReason, StreamDecoder, StreamEncoder, Usage};
use crate::{Error, Result, billing::BillingRecord, json::Ref, sse::Event};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
fn invalid(s: &str) -> Error {
    Error::Protocol(format!("Interactions {s}"))
}
fn string<'a>(v: Ref<'a>, key: &str) -> Result<&'a str> {
    v.at(key)
        .as_str()
        .ok_or_else(|| invalid("missing/string field"))
}
fn index(v: Ref<'_>) -> Result<usize> {
    let i = v
        .at("index")
        .as_u64()
        .and_then(|i| usize::try_from(i).ok())
        .ok_or_else(|| invalid("invalid step index"))?;
    if i >= 128 {
        return Err(Error::Limit("Interactions step count"));
    }
    Ok(i)
}
struct Step {
    value: Value,
    arguments: String,
    text: String,
    tool_index: Option<usize>,
    done: bool,
}
pub(super) struct Decoder {
    max: usize,
    retained: usize,
    identity: Option<(String, String)>,
    steps: BTreeMap<usize, Step>,
    tools: usize,
    ended: bool,
    content: bool,
    last_event_id: Option<String>,
    terminal_status: Option<String>,
    billing: BillingRecord,
    observe_usage: bool,
    observed_usage: Option<bool>,
}
impl Decoder {
    pub(super) fn new(max: usize) -> Self {
        Self {
            max,
            retained: 0,
            identity: None,
            steps: BTreeMap::new(),
            tools: 0,
            ended: false,
            content: false,
            last_event_id: None,
            terminal_status: None,
            billing: BillingRecord::default(),
            observe_usage: false,
            observed_usage: None,
        }
    }
    fn retain(&mut self, n: usize) -> Result<()> {
        self.retained = self
            .retained
            .checked_add(n)
            .ok_or(Error::Limit("Interactions retained state"))?;
        if self.retained > self.max {
            return Err(Error::Limit("Interactions retained state"));
        }
        Ok(())
    }
    fn process(&mut self, event: Event) -> Result<Vec<Delta>> {
        if event.data.is_empty() {
            return Ok(vec![]);
        }
        if event.data.len() > self.max {
            return Err(Error::Limit("Interactions event bytes"));
        }
        if self.ended {
            return Err(invalid("event after terminal"));
        }
        crate::json::with_slice(&event.data, |view| {
            self.process_ref(view, event.event.as_deref())
        })
    }
    fn process_ref(&mut self, view: Ref<'_>, event_name: Option<&str>) -> Result<Vec<Delta>> {
        let kind = string(view, "event_type")?;
        if event_name.is_some_and(|name| name != kind) {
            return Err(invalid("SSE type mismatch"));
        }
        if let Some(id) = view.get("event_id") {
            let id = id
                .as_str()
                .filter(|id| !id.is_empty() && id.len() <= 512)
                .ok_or_else(|| invalid("invalid event id"))?;
            if self.last_event_id.as_deref() == Some(id) {
                return Err(invalid("repeated event id"));
            }
            self.last_event_id = Some(id.into());
        }
        if kind == "error" {
            return Err(invalid("upstream failed"));
        }
        if kind != "interaction.created" && self.identity.is_none() {
            return Err(invalid("event before created"));
        }
        if self.terminal_status.is_some() && kind != "interaction.completed" {
            return Err(invalid("event after final status checkpoint"));
        }
        super::observe_billing_ref(&mut self.billing, view)?;
        if self.observe_usage {
            self.observed_usage = Some(kind == "interaction.completed");
        }
        match kind {
            "interaction.created" => {
                if self.identity.is_some() {
                    return Err(invalid("duplicate created"));
                }
                let resource = view.at("interaction");
                if !matches!(
                    resource.at("status").as_str(),
                    Some("in_progress" | "queued")
                ) || resource.get("agent").is_some()
                {
                    return Err(invalid("unsupported created status/agent"));
                }
                let id = string(resource, "id")?;
                let model = string(resource, "model")?;
                if id.is_empty() || id.len() > 512 || model.is_empty() || model.len() > 256 {
                    return Err(invalid("invalid identity"));
                }
                self.retain(id.len() + model.len())?;
                self.identity = Some((id.into(), model.into()));
                Ok(vec![Delta::Start {
                    id: id.into(),
                    model: model.into(),
                    usage: Usage::default(),
                }])
            }
            "step.start" => {
                let i = index(view)?;
                if i != self.steps.len() {
                    return Err(invalid("duplicate/noncontiguous step index"));
                }
                let step = view.at("step");
                let mut out = Vec::new();
                let mut value = step.to_owned();
                let mut arguments = String::new();
                let mut text = String::new();
                let tool_index = match step.at("type").as_str() {
                    Some("thought") => {
                        let Content::Reasoning { text: initial, .. } =
                            super::response::thought(step)?
                        else {
                            unreachable!("thought parser returns reasoning")
                        };
                        if !initial.is_empty() {
                            out.push(Delta::Reasoning(initial.clone()));
                        }
                        text = initial;
                        value = json!({"type":"thought"});
                        None
                    }
                    Some("model_output") => {
                        super::super::request_support::allowed(step, &["type", "content"])?;
                        if step.get("content").is_none() {
                            value["content"] = json!([]);
                        }
                        let wrapped = json!([value]);
                        for c in super::response::content(Ref::Compat(&wrapped))? {
                            if let Content::Text(t) = c {
                                text.push_str(&t);
                                out.push(Delta::Text(t));
                            }
                        }
                        value = json!({"type":"model_output"});
                        None
                    }
                    Some("function_call") => {
                        super::super::request_support::allowed(
                            step,
                            &["type", "id", "name", "arguments"],
                        )?;
                        let id = string(step, "id")?;
                        let name = string(step, "name")?;
                        if id.is_empty()
                            || id.len() > 512
                            || name.is_empty()
                            || name.len() > 256
                            || self
                                .steps
                                .values()
                                .any(|s| s.tool_index.is_some() && s.value["id"] == id)
                        {
                            return Err(invalid("invalid/duplicate tool identity"));
                        }
                        if let Some(args) = step.get("arguments") {
                            if !args.is_object() {
                                return Err(invalid("tool arguments must be object"));
                            }
                            if args.as_object().is_some_and(|o| !o.is_empty()) {
                                arguments = crate::json::to_string(&args.to_owned())?;
                            }
                        }
                        let tool = self.tools;
                        self.tools += 1;
                        out.push(Delta::ToolStart {
                            thought_signature: None,
                            index: tool,
                            id: id.into(),
                            name: name.into(),
                        });
                        if !arguments.is_empty() {
                            out.push(Delta::ToolArguments {
                                index: tool,
                                json: arguments.clone(),
                            });
                        }
                        Some(tool)
                    }
                    _ => {
                        return Err(Error::Unsupported(
                            "Interactions hosted/media step requires native passthrough".into(),
                        ));
                    }
                };
                self.retain(crate::json::to_vec(&value)?.len() + arguments.len() + text.len())?;
                self.content |= !out.is_empty();
                self.steps.insert(
                    i,
                    Step {
                        value,
                        arguments,
                        text,
                        tool_index,
                        done: false,
                    },
                );
                Ok(out)
            }
            "step.delta" => {
                if view
                    .get("metadata")
                    .is_some_and(|m| m.get("total_usage").is_none())
                {
                    return Err(invalid("unknown delta metadata"));
                }
                if let Some(metadata) = view.get("metadata") {
                    super::super::request_support::allowed(metadata, &["total_usage"])?;
                }
                let i = index(view)?;
                let delta = view.at("delta");
                let bytes = delta
                    .at("text")
                    .as_str()
                    .or_else(|| delta.at("arguments").as_str())
                    .or_else(|| delta.at("content").at("text").as_str())
                    .map_or(0, str::len);
                self.retain(bytes)?;
                let step = self
                    .steps
                    .get_mut(&i)
                    .filter(|s| !s.done)
                    .ok_or_else(|| invalid("delta outside open step"))?;
                match (step.tool_index, delta.at("type").as_str()) {
                    (None, Some("text")) if step.value["type"] == "model_output" => {
                        super::super::request_support::allowed(delta, &["type", "text"])?;
                        let t = string(delta, "text")?;
                        step.text.push_str(t);
                        self.content |= !t.is_empty();
                        Ok(vec![Delta::Text(t.into())])
                    }
                    (None, Some("thought_summary")) if step.value["type"] == "thought" => {
                        super::super::request_support::allowed(delta, &["type", "content"])?;
                        let t = super::response::summary_text(delta.at("content"))?;
                        step.text.push_str(t);
                        self.content |= !t.is_empty();
                        Ok(vec![Delta::Reasoning(t.into())])
                    }
                    (Some(tool), Some("arguments_delta")) => {
                        super::super::request_support::allowed(delta, &["type", "arguments"])?;
                        if step.value["arguments"]
                            .as_object()
                            .is_some_and(|a| !a.is_empty())
                        {
                            return Err(invalid("arguments delta after complete start arguments"));
                        }
                        let args = delta
                            .get("arguments")
                            .map(|_| string(delta, "arguments"))
                            .transpose()?
                            .unwrap_or("");
                        step.arguments.push_str(args);
                        Ok(vec![Delta::ToolArguments {
                            index: tool,
                            json: args.into(),
                        }])
                    }
                    _ => Err(Error::Unsupported(
                        "Interactions delta has no lossless mapping".into(),
                    )),
                }
            }
            "step.stop" => {
                let i = index(view)?;
                let step = self
                    .steps
                    .get_mut(&i)
                    .filter(|s| !s.done)
                    .ok_or_else(|| invalid("stop outside open step"))?;
                let mut out = Vec::new();
                if let Some(tool) = step.tool_index {
                    if step.arguments.is_empty() {
                        step.arguments = "{}".into();
                        out.push(Delta::ToolArguments {
                            index: tool,
                            json: "{}".into(),
                        });
                    }
                    let args: Value = crate::json::from_str(&step.arguments)?;
                    if !args.is_object() {
                        return Err(invalid("tool arguments must finish as object"));
                    }
                    step.value["arguments"] = args;
                } else if step.value["type"] == "thought" {
                    out.push(Delta::ReasoningEnd);
                }
                step.done = true;
                Ok(out)
            }
            "interaction.status_update" => {
                let (id, _) = self.identity.as_ref().expect("identity");
                if view.at("interaction_id") != id.as_str()
                    || !matches!(
                        view.at("status").as_str(),
                        Some("in_progress" | "queued" | "requires_action" | "completed")
                    )
                    || view.get("continuation_token").is_some()
                {
                    return Err(invalid("unsupported status update/identity"));
                }
                if matches!(
                    view.at("status").as_str(),
                    Some("completed" | "requires_action")
                ) {
                    if self.steps.values().any(|s| !s.done) {
                        return Err(invalid("final status before step stop"));
                    }
                    self.terminal_status = Some(string(view, "status")?.into());
                }
                Ok(vec![])
            }
            "interaction.completed" => {
                if self.steps.values().any(|s| !s.done) {
                    return Err(invalid("terminal before step stop"));
                }
                let resource = view.at("interaction");
                let (id, model) = self.identity.as_ref().expect("identity");
                if resource.at("id") != id.as_str()
                    || resource.get("model").is_some_and(|m| m != model.as_str())
                    || resource.get("agent").is_some()
                    || resource.get("continuation_token").is_some()
                {
                    return Err(invalid("terminal identity/continuation mismatch"));
                }
                if self
                    .terminal_status
                    .as_deref()
                    .is_some_and(|s| resource.at("status") != s)
                {
                    return Err(invalid("terminal differs from status checkpoint"));
                }
                let reason = super::response::reason(
                    resource.at("status").as_str().unwrap_or(""),
                    self.tools > 0,
                )?;
                if let Some(terminal_steps) = resource.get("steps") {
                    let tracked = Value::Array(self.steps.values().map(|s| {
                        if s.tool_index.is_some() { s.value.clone() }
                        else if s.value["type"] == "thought" { json!({"type":"thought","summary":[{"type":"text","text":s.text}]}) }
                        else { json!({"type":"model_output","content":[{"type":"text","text":s.text}]}) }
                    }).collect());
                    if super::response::content(terminal_steps)?
                        != super::response::content(Ref::Compat(&tracked))?
                    {
                        return Err(invalid("terminal content differs from received deltas"));
                    }
                }
                self.ended = true;
                let mut out = Vec::new();
                if let (Some(input), Some(output)) =
                    (self.billing.input_tokens, self.billing.output_tokens)
                {
                    let mut usage = Usage::new(input, output);
                    usage.cached_input = self.billing.cached_input_tokens;
                    usage.reasoning_output = self
                        .billing
                        .metadata
                        .get("interactions_usage")
                        .and_then(|u| u["total_thought_tokens"].as_u64());
                    out.push(Delta::Usage(usage));
                }
                out.extend([Delta::Finish(reason), Delta::End]);
                Ok(out)
            }
            _ => Err(Error::Unsupported(
                "unknown Interactions SSE event; use native passthrough".into(),
            )),
        }
    }
}
impl StreamDecoder for Decoder {
    fn enable_usage_observation(&mut self) -> bool {
        self.observe_usage = true;
        true
    }
    fn take_usage_observation(&mut self) -> Option<(&BillingRecord, Result<bool>)> {
        Some((&self.billing, Ok(self.observed_usage.take()?)))
    }
    // Expose existing usage observation without claiming bounded financial proof.
    fn enable_billing(&mut self) -> bool {
        true
    }
    fn billing(&self) -> Option<&BillingRecord> {
        Some(&self.billing)
    }
    fn billing_complete(&self) -> bool {
        self.ended && self.billing.input_tokens.is_some() && self.billing.output_tokens.is_some()
    }
    fn decode(&mut self, event: Event) -> Result<Vec<Delta>> {
        self.process(event)
    }
    fn finish(&mut self) -> Result<Vec<Delta>> {
        if self.ended {
            Ok(vec![])
        } else {
            Err(invalid("truncated stream"))
        }
    }
    fn is_complete(&self) -> bool {
        self.ended
    }
    fn has_content(&self) -> bool {
        self.content
    }
}
struct OutputStep {
    tool: Option<usize>,
    args: String,
    done: bool,
}
pub(super) struct Encoder {
    created: u64,
    model: String,
    id: Option<String>,
    max: usize,
    retained: usize,
    steps: Vec<OutputStep>,
    tool_ids: BTreeSet<String>,
    text: Option<usize>,
    thought: Option<usize>,
    usage: Option<Usage>,
    reason: Option<StopReason>,
    ended: bool,
}
impl Encoder {
    pub(super) fn new(model: &str, max: usize) -> Self {
        Self {
            model: model.into(),
            id: None,
            max,
            retained: 0,
            steps: Vec::new(),
            tool_ids: BTreeSet::new(),
            text: None,
            thought: None,
            created: crate::clock::now(),
            usage: None,
            reason: None,
            ended: false,
        }
    }
    fn emit(&self, v: Value) -> Result<Event> {
        let event = Event::json(v["event_type"].as_str(), &v)?;
        if event.data.len() > self.max {
            return Err(Error::Limit("Interactions output event"));
        }
        Ok(event)
    }
    fn add_step(&mut self, tool: Option<usize>) -> Result<usize> {
        if self.steps.len() >= 128 {
            return Err(Error::Limit("Interactions output steps"));
        }
        self.steps.push(OutputStep {
            tool,
            args: String::new(),
            done: false,
        });
        Ok(self.steps.len() - 1)
    }
    fn close_text(&mut self, out: &mut Vec<Event>) -> Result<()> {
        if let Some(i) = self.text.take() {
            self.steps[i].done = true;
            out.push(self.emit(json!({"event_type":"step.stop","index":i}))?);
        }
        Ok(())
    }
    fn close_thought(&mut self, out: &mut Vec<Event>) -> Result<()> {
        if let Some(i) = self.thought.take() {
            self.steps[i].done = true;
            out.push(self.emit(json!({"event_type":"step.stop","index":i}))?);
        }
        Ok(())
    }
}
impl StreamEncoder for Encoder {
    fn encode(&mut self, delta: Delta) -> Result<Vec<Event>> {
        if self.ended {
            return Err(invalid("output after terminal"));
        }
        if matches!(delta, Delta::Heartbeat) {
            return Ok(vec![]);
        }
        if self.id.is_none() && !matches!(delta, Delta::Start { .. }) {
            return Err(invalid("output before start"));
        }
        if self.reason.is_some() && !matches!(delta, Delta::Usage(_) | Delta::End) {
            return Err(invalid("output after finish"));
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
            Delta::ReasoningSignature(_)
            | Delta::RedactedThinking(_)
            | Delta::ReasoningDetails(_) => {
                return Err(Error::Unsupported(
                    "signed/redacted/provider reasoning stream needs native provider events".into(),
                ));
            }
            Delta::Reasoning(text) => {
                let i = if let Some(i) = self.thought {
                    i
                } else {
                    self.close_text(&mut out)?;
                    let i = self.add_step(None)?;
                    self.thought = Some(i);
                    out.push(self.emit(
                        json!({"event_type":"step.start","index":i,"step":{"type":"thought"}}),
                    )?);
                    i
                };
                out.push(self.emit(json!({"event_type":"step.delta","index":i,"delta":{"type":"thought_summary","content":{"type":"text","text":text}}}))?);
            }
            Delta::ReasoningEnd => self.close_thought(&mut out)?,
            Delta::Start { id, usage, .. } => {
                if self.id.is_some() || id.is_empty() || id.len() > 512 {
                    return Err(invalid("invalid/duplicate output start"));
                }
                self.id = Some(id);
                self.usage = Some(usage);
                let timestamp = super::response::timestamp(self.created)?;
                out.push(self.emit(json!({"event_type":"interaction.created","interaction":{"id":self.id,"model":self.model,"status":"in_progress","created":timestamp,"updated":timestamp}}))?);
            }
            Delta::Text(t) => {
                self.close_thought(&mut out)?;
                let i = if let Some(i) = self.text {
                    i
                } else {
                    let i = self.add_step(None)?;
                    self.text = Some(i);
                    out.push(self.emit(
                        json!({"event_type":"step.start","index":i,"step":{"type":"model_output"}}),
                    )?);
                    i
                };
                out.push(self.emit(
                    json!({"event_type":"step.delta","index":i,"delta":{"type":"text","text":t}}),
                )?);
            }
            Delta::ToolStart {
                index, id, name, ..
            } => {
                if self.steps.iter().any(|s| s.tool == Some(index))
                    || id.is_empty()
                    || name.is_empty()
                    || id.len() > 512
                    || name.len() > 256
                {
                    return Err(invalid("invalid/duplicate output tool"));
                }
                if !self.tool_ids.insert(id.clone()) {
                    return Err(invalid("duplicate output tool id"));
                }
                self.retained = self
                    .retained
                    .checked_add(id.len() + name.len())
                    .ok_or(Error::Limit("Interactions output state"))?;
                if self.retained > self.max {
                    return Err(Error::Limit("Interactions output state"));
                }
                self.close_thought(&mut out)?;
                self.close_text(&mut out)?;
                let i = self.add_step(Some(index))?;
                out.push(self.emit(json!({"event_type":"step.start","index":i,"step":{"type":"function_call","id":id,"name":name,"arguments":{}}}))?);
            }
            Delta::ToolArguments { index, json: args } => {
                self.retained = self
                    .retained
                    .checked_add(args.len())
                    .ok_or(Error::Limit("Interactions output state"))?;
                if self.retained > self.max {
                    return Err(Error::Limit("Interactions output state"));
                }
                let i = self
                    .steps
                    .iter()
                    .position(|s| s.tool == Some(index) && !s.done)
                    .ok_or_else(|| invalid("arguments without open output tool"))?;
                self.steps[i].args.push_str(&args);
                out.push(self.emit(json!({"event_type":"step.delta","index":i,"delta":{"type":"arguments_delta","arguments":args}}))?);
            }
            Delta::Usage(u) => self.usage = Some(u),
            Delta::Finish(reason) => {
                let tools = self.steps.iter().any(|s| s.tool.is_some());
                if !matches!(
                    (reason, tools),
                    (StopReason::Stop, false) | (StopReason::ToolCalls, true)
                ) {
                    return Err(Error::Unsupported(
                        "stop reason has no exact Interactions mapping".into(),
                    ));
                }
                self.close_thought(&mut out)?;
                self.close_text(&mut out)?;
                for i in 0..self.steps.len() {
                    if self.steps[i].done {
                        continue;
                    }
                    if self.steps[i].args.is_empty() {
                        self.steps[i].args = "{}".into();
                        out.push(self.emit(json!({"event_type":"step.delta","index":i,"delta":{"type":"arguments_delta","arguments":"{}"}}))?);
                    }
                    let args: Value = crate::json::from_str(&self.steps[i].args)?;
                    if !args.is_object() {
                        return Err(invalid("output arguments must finish as object"));
                    }
                    self.steps[i].done = true;
                    out.push(self.emit(json!({"event_type":"step.stop","index":i}))?);
                }
                self.reason = Some(reason);
            }
            Delta::End => {
                let reason = self
                    .reason
                    .ok_or_else(|| invalid("output end before finish"))?;
                let mut resource = json!({"id":self.id,"model":self.model,"status":if reason == StopReason::ToolCalls { "requires_action" } else { "completed" }});
                resource["created"] = json!(super::response::timestamp(self.created)?);
                resource["updated"] = resource["created"].clone();
                if let Some(u) = self.usage {
                    resource["usage"] = super::response::wire_usage(u)?;
                }
                out.push(
                    self.emit(
                        json!({"event_type":"interaction.completed","interaction":resource}),
                    )?,
                );
                self.ended = true;
            }
            Delta::Refusal(_) => {
                return Err(Error::Unsupported(
                    "Interactions has no lossless refusal delta".into(),
                ));
            }
            Delta::Heartbeat => unreachable!("handled above"),
        }
        Ok(out)
    }
}
