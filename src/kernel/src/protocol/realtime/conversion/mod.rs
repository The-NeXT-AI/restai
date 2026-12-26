//! Explicit common-subset duplex conversion. Raw same-format traffic stays native.
mod gemini;
mod openai;
mod settings;
use super::{
    Protocol,
    audio::{AudioConverter, AudioFormat},
};
use crate::{Error, Result, billing::realtime::Usage};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Default)]
pub struct Duplex {
    pub upstream: Vec<Value>,
    pub downstream: Vec<Value>,
}
/// Per-connection state only. The gateway meters unmodified provider events independently.
pub struct RealtimeBridge {
    client: Protocol,
    upstream: Protocol,
    model: String,
    session_id: String,
    max: usize,
    strict: bool,
    strict_conversion: bool,
    output_limit: Option<u64>,
    setup: bool,
    ready: bool,
    manual: bool,
    input_open: bool,
    committed: bool,
    active: bool,
    inflight: bool,
    cancelled: bool,
    turn: u64,
    event: u64,
    pending: Vec<Value>,
    source_session: Value,
    audio_in: AudioFormat,
    audio_out: AudioFormat,
    input_converter: Option<(AudioFormat, AudioConverter)>,
    output_converter: Option<AudioConverter>,
    response_text: String,
    output_audio: bool,
    output_started: bool,
    tools: BTreeMap<String, String>,
    seen_tools: BTreeSet<String>,
    emitted_tools: BTreeMap<String, Value>,
    tool_order: Vec<String>,
    native_response: Option<String>,
    native_completed: BTreeMap<String, (Option<Usage>, String)>,
    handoff: bool,
    tool_results: Vec<Value>,
}
pub(super) fn reject<T>(reason: &str) -> Result<T> {
    Err(Error::Unsupported(reason.into()))
}
pub(super) fn fields(value: &Value, allowed: &[&str]) -> Result<()> {
    for (key, value) in value
        .as_object()
        .ok_or_else(|| Error::Invalid("realtime event must be an object".into()))?
    {
        if !allowed.contains(&key.as_str()) && !value.is_null() {
            return reject(&format!("realtime conversion cannot represent field {key}"));
        }
    }
    Ok(())
}
pub(super) fn string<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Invalid(format!("missing realtime string {key}")))
}
impl RealtimeBridge {
    pub fn new(
        client: Protocol,
        upstream: Protocol,
        model: &str,
        session_id: &str,
        max: usize,
        strict: bool,
    ) -> Result<Self> {
        if !client.enabled() || !upstream.enabled() || !client.can_convert(upstream) {
            return reject("unsupported or uncompiled realtime protocol pair");
        }
        if model.is_empty() || model.len() > 256 || session_id.len() > 256 || max == 0 {
            return Err(Error::Invalid(
                "invalid realtime bridge limits/model".into(),
            ));
        }
        Ok(Self {
            client,
            upstream,
            model: model.into(),
            session_id: session_id.into(),
            max,
            strict,
            strict_conversion: false,
            output_limit: None,
            setup: false,
            ready: false,
            manual: true,
            input_open: false,
            committed: false,
            active: false,
            inflight: false,
            cancelled: false,
            turn: 0,
            event: 0,
            pending: Vec::new(),
            source_session: json!({}),
            audio_in: AudioFormat::Pcm16(24000),
            audio_out: AudioFormat::Pcm16(24000),
            input_converter: None,
            output_converter: None,
            response_text: String::new(),
            output_audio: false,
            output_started: false,
            tools: BTreeMap::new(),
            seen_tools: BTreeSet::new(),
            emitted_tools: BTreeMap::new(),
            tool_order: Vec::new(),
            native_response: None,
            native_completed: BTreeMap::new(),
            handoff: false,
            tool_results: Vec::new(),
        })
    }
    /// Optional setting compatibility is independent of financial metering.
    pub fn with_strict_conversion(mut self, strict: bool) -> Self {
        self.strict_conversion = strict;
        self
    }
    /// Apply the actual upstream policy before either setup is translated.
    pub fn set_output_limit(&mut self, cap: u64) -> Result<()> {
        if self.setup || cap == 0 {
            return reject("output limit must be set before setup");
        }
        self.output_limit = Some(cap);
        Ok(())
    }
    pub fn converted(&self) -> bool {
        self.client != self.upstream
    }
    pub fn initial(&mut self) -> Result<Vec<Value>> {
        if self.converted() && self.client == Protocol::OpenaiRealtime {
            let event = json!({"type":"session.created","session":self.openai_session()});
            return Ok(vec![self.stamp(event)?]);
        }
        Ok(Vec::new())
    }
    pub fn client(&mut self, value: Value) -> Result<Duplex> {
        self.check(&value)?;
        let result = if !self.converted() {
            Duplex {
                upstream: vec![value],
                downstream: vec![],
            }
        } else if self.client == Protocol::OpenaiRealtime {
            self.openai_client(value)?
        } else {
            self.gemini_client(value)?
        };
        self.check_batch(&result.upstream)?;
        self.check_batch(&result.downstream)?;
        self.retain(0)?;
        Ok(result)
    }
    pub fn server(&mut self, value: Value) -> Result<Duplex> {
        self.check(&value)?;
        let mut out = if !self.converted() {
            Duplex {
                upstream: vec![],
                downstream: vec![value],
            }
        } else if self.upstream == Protocol::GeminiLive {
            self.gemini_server(value)?
        } else {
            self.openai_server(value)?
        };
        if self.converted() && self.client == Protocol::OpenaiRealtime {
            for value in &mut out.downstream {
                *value = self.stamp(std::mem::take(value))?;
            }
        }
        self.check_batch(&out.upstream)?;
        self.check_batch(&out.downstream)?;
        self.retain(0)?;
        Ok(out)
    }
    fn check(&self, v: &Value) -> Result<()> {
        if !v.is_object() {
            return Err(Error::Invalid("WS JSON event must be an object".into()));
        }
        if crate::json::to_vec(v)?.len() > self.max {
            return Err(Error::Limit("realtime event bytes"));
        }
        Ok(())
    }
    fn check_batch(&self, values: &[Value]) -> Result<()> {
        if values.len() > 64 {
            return Err(Error::Limit("realtime event expansion"));
        }
        let mut sum = 0usize;
        for v in values {
            self.check(v)?;
            sum = sum.saturating_add(crate::json::to_vec(v)?.len());
        }
        if sum > self.max {
            return Err(Error::Limit("realtime batch bytes"));
        }
        Ok(())
    }
    fn retain(&self, n: usize) -> Result<()> {
        let mut bytes = crate::json::to_vec(&self.source_session)?
            .len()
            .saturating_add(self.response_text.len())
            .saturating_add(n);
        bytes = bytes.saturating_add(self.seen_tools.iter().map(String::len).sum::<usize>());
        bytes = bytes.saturating_add(
            self.native_completed
                .keys()
                .map(|s| s.len() + std::mem::size_of::<Option<Usage>>())
                .sum::<usize>(),
        );
        for (id, name) in &self.tools {
            bytes = bytes.saturating_add(id.len() + name.len());
        }
        for (id, item) in &self.emitted_tools {
            bytes = bytes.saturating_add(id.len() + crate::json::to_vec(item)?.len());
        }
        bytes = bytes.saturating_add(self.tool_order.iter().map(String::len).sum::<usize>());
        for v in self.pending.iter().chain(&self.tool_results) {
            bytes = bytes.saturating_add(crate::json::to_vec(v)?.len());
        }
        if bytes > self.max {
            return Err(Error::Limit("realtime retained state"));
        }
        Ok(())
    }
    fn queue(&mut self, value: Value) -> Result<()> {
        self.retain(crate::json::to_vec(&value)?.len())?;
        if self.pending.len() >= 16 {
            return Err(Error::Limit("realtime setup queue"));
        }
        self.pending.push(value);
        Ok(())
    }
    fn drain(&mut self) -> Result<Duplex> {
        let pending = std::mem::take(&mut self.pending);
        let mut out = Duplex::default();
        for event in pending {
            let next = self.client(event)?;
            out.upstream.extend(next.upstream);
            out.downstream.extend(next.downstream);
            self.check_batch(&out.upstream)?;
            self.check_batch(&out.downstream)?;
        }
        Ok(out)
    }
    fn stamp(&mut self, mut v: Value) -> Result<Value> {
        self.event = self
            .event
            .checked_add(1)
            .ok_or(Error::Limit("realtime event IDs"))?;
        v["event_id"] = json!(format!("{}-e{}", self.session_id, self.event));
        Ok(v)
    }
    fn response_id(&self) -> String {
        format!("{}-r{}", self.session_id, self.turn)
    }
    fn item_id(&self) -> String {
        format!("{}-message", self.response_id())
    }
    fn openai_session(&self) -> Value {
        let mut session = json!({"id":self.session_id,"type":"realtime","model":self.model,"output_modalities":self.source_session.get("output_modalities").cloned().unwrap_or_else(||json!(["audio"])),"audio":{"input":{"format":wire_format(self.audio_in),"turn_detection":null},"output":{"format":wire_format(self.audio_out)}}});
        for key in ["instructions", "tools", "tool_choice", "max_output_tokens"] {
            if let Some(v) = self.source_session.get(key) {
                session[key] = v.clone();
            }
        }
        if session.get("max_output_tokens").is_none()
            && let Some(cap) = self.output_limit
        {
            session["max_output_tokens"] = json!(cap);
        }
        session
    }
    fn begin_output(&mut self, out: &mut Vec<Value>) -> Result<()> {
        if self.active {
            return Ok(());
        }
        self.turn = self
            .turn
            .checked_add(1)
            .ok_or(Error::Limit("realtime turns"))?;
        self.active = true;
        self.inflight = true;
        self.response_text.clear();
        self.output_audio = false;
        self.output_started = false;
        self.emitted_tools.clear();
        self.tool_order.clear();
        out.push(json!({"type":"response.created","response":{"id":self.response_id(),"object":"realtime.response","status":"in_progress","output":[]}}));
        Ok(())
    }
    fn begin_message(&mut self, out: &mut Vec<Value>, audio: bool) -> Result<()> {
        self.begin_output(out)?;
        if !self.output_started && !self.tool_order.is_empty() {
            return reject(
                "message output after tool items cannot preserve translated output indexes",
            );
        }
        if !self.output_started && !self.cancelled {
            self.output_started = true;
            self.output_audio = audio;
            out.push(json!({"type":"response.output_item.added","response_id":self.response_id(),"output_index":0,"item":{"id":self.item_id(),"type":"message","role":"assistant","status":"in_progress","content":[]}}));
            out.push(json!({"type":"response.content_part.added","response_id":self.response_id(),"item_id":self.item_id(),"output_index":0,"content_index":0,"part":if audio {json!({"type":"audio","transcript":""})} else {json!({"type":"text","text":""})}}));
        }
        if self.output_started && self.output_audio != audio {
            return reject("one translated response cannot mix text and audio content lanes");
        }
        Ok(())
    }
    fn finish_openai(&mut self, usage: Option<Usage>, cancelled: bool) -> Result<Vec<Value>> {
        let mut out = Vec::new();
        self.begin_output(&mut out)?;
        let status = if cancelled || self.cancelled {
            "cancelled"
        } else {
            "completed"
        };
        let mut items = Vec::new();
        if self.output_started {
            let part = if self.output_audio {
                json!({"type":"audio","transcript":self.response_text})
            } else {
                json!({"type":"text","text":self.response_text})
            };
            let mut done = json!({"type":if self.output_audio {"response.output_audio.done"} else {"response.output_text.done"},"response_id":self.response_id(),"item_id":self.item_id(),"output_index":0,"content_index":0});
            if self.output_audio {
                out.push(done);
                out.push(json!({"type":"response.output_audio_transcript.done","response_id":self.response_id(),"item_id":self.item_id(),"output_index":0,"content_index":0,"transcript":self.response_text}));
            } else {
                done["text"] = json!(self.response_text);
                out.push(done);
            }
            out.push(json!({"type":"response.content_part.done","response_id":self.response_id(),"item_id":self.item_id(),"output_index":0,"content_index":0,"part":part}));
            let item = json!({"id":self.item_id(),"type":"message","role":"assistant","status":if self.cancelled{"incomplete"}else{"completed"},"content":[part]});
            out.push(json!({"type":"response.output_item.done","response_id":self.response_id(),"output_index":0,"item":item}));
            items.push(item);
        }
        items.extend(
            self.tool_order
                .iter()
                .filter_map(|id| self.emitted_tools.get(id).cloned()),
        );
        out.push(json!({"type":"response.done","response":{"id":self.response_id(),"object":"realtime.response","status":status,"output":items,"usage":usage.map(openai_usage).transpose()?}}));
        self.response_text.clear();
        self.emitted_tools.clear();
        self.tool_order.clear();
        self.active = false;
        self.inflight = false;
        self.cancelled = false;
        self.output_converter = None;
        Ok(out)
    }
    fn audio(&mut self, encoded: &str, format: AudioFormat, input: bool) -> Result<String> {
        if encoded.len() > self.max {
            return Err(Error::Limit("realtime base64 audio"));
        }
        let bytes = STANDARD
            .decode(encoded)
            .map_err(|_| Error::Invalid("invalid realtime base64 audio".into()))?;
        if input {
            let to = if self.upstream == Protocol::OpenaiRealtime {
                AudioFormat::Pcm16(24000)
            } else {
                AudioFormat::Pcm16(16000)
            };
            if self
                .input_converter
                .as_ref()
                .is_some_and(|(f, _)| *f != format)
            {
                return reject("audio format cannot change within an input turn");
            }
            if self.input_converter.is_none() {
                self.input_converter = Some((format, AudioConverter::new(format, to)?));
            }
            Ok(STANDARD.encode(
                self.input_converter
                    .as_mut()
                    .expect("converter")
                    .1
                    .push(&bytes)?,
            ))
        } else {
            if format != AudioFormat::Pcm16(24000) {
                return reject("Gemini output audio must be mono PCM16 at 24kHz");
            }
            if self.output_converter.is_none() {
                self.output_converter = Some(AudioConverter::new(format, self.audio_out)?);
            }
            Ok(STANDARD.encode(
                self.output_converter
                    .as_mut()
                    .expect("converter")
                    .push(&bytes)?,
            ))
        }
    }
    fn flush_input(&mut self) -> Result<String> {
        let bytes = if let Some((_, mut c)) = self.input_converter.take() {
            c.finish()?
        } else {
            Vec::new()
        };
        Ok(STANDARD.encode(bytes))
    }
    fn tool(&mut self, id: &str, name: &str) -> Result<()> {
        if id.is_empty()
            || name.is_empty()
            || id.len() > 256
            || name.len() > 256
            || self.tools.len() >= 64
            || self.seen_tools.contains(id)
            || self.seen_tools.len() >= 4096
        {
            return reject("invalid, duplicate or excessive realtime tool call");
        }
        self.retain(id.len() + name.len())?;
        self.seen_tools.insert(id.into());
        self.tools.insert(id.into(), name.into());
        Ok(())
    }
    fn take_tool(&mut self, id: &str) -> Result<String> {
        let name = self
            .tools
            .remove(id)
            .ok_or_else(|| Error::Invalid("unknown realtime tool call ID".into()))?;
        Ok(name)
    }
}
fn openai_usage(u: Usage) -> Result<Value> {
    let input = u.input.total()?;
    let output = u.output.total()?;
    Ok(
        json!({"input_tokens":input,"output_tokens":output,"total_tokens":input.checked_add(output).ok_or(Error::Limit("usage"))?,"input_token_details":{"text_tokens":u.input.text,"audio_tokens":u.input.audio,"image_tokens":u.input.image,"cached_tokens":u.cached.total()?,"cached_tokens_details":{"text_tokens":u.cached.text,"audio_tokens":u.cached.audio,"image_tokens":u.cached.image}},"output_token_details":{"text_tokens":u.output.text,"audio_tokens":u.output.audio,"image_tokens":u.output.image}}),
    )
}
fn google_usage(u: Usage) -> Result<Value> {
    let details = |t: &crate::billing::realtime::Tokens| {
        t.entries()
            .into_iter()
            .filter(|(_, n)| *n != 0)
            .map(|(m, n)| json!({"modality":format!("{m:?}").to_uppercase(),"tokenCount":n}))
            .collect::<Vec<_>>()
    };
    let i = u.input.total()?;
    let o = u.output.total()?;
    Ok(
        json!({"promptTokenCount":i,"responseTokenCount":o,"totalTokenCount":i.checked_add(o).ok_or(Error::Limit("usage"))?,"cachedContentTokenCount":u.cached.total()?,"promptTokensDetails":details(&u.input),"responseTokensDetails":details(&u.output),"cacheTokensDetails":details(&u.cached)}),
    )
}

fn wire_format(format: AudioFormat) -> Value {
    match format {
        AudioFormat::Pcm16(rate) => json!({"type":"audio/pcm","rate":rate}),
        AudioFormat::MuLaw => json!({"type":"audio/pcmu"}),
        AudioFormat::ALaw => json!({"type":"audio/pcma"}),
    }
}
