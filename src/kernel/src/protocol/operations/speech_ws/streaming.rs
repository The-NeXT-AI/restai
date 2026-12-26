//! Bounded native DashScope task state, shared by ASR and TTS; no model-name dispatch.
use super::{Backend, Event, OutputFormat, frames::Frames, invalid, protocol};
use crate::{
    Result,
    billing::speech::{Meter, Unit, Usage},
};
use serde_json::Value;

/// Validate duplicates recursively before materializing/forwarding a JSON object.
/// The wire frame is independently byte-bounded by the caller.
pub fn parse_message(bytes: &[u8]) -> Result<Value> {
    crate::json::with_slice(bytes, |v| {
        crate::json::validate_unique(v)?;
        if !v.is_object() {
            return Err(invalid("speech event must be an object"));
        }
        Ok(v.to_owned())
    })
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Waiting,
    Starting,
    Active,
    Finishing,
    Cancelling,
    Done,
}

/// One native task per connection. No transcript or audio is accumulated here.
pub struct StreamingSession {
    backend: Backend,
    phase: Phase,
    id: Option<String>,
    rate: u32,
    audio_bytes: u64,
    frames: Option<Frames>,
    text_bytes: usize,
    max_audio_seconds: u64,
    max_text_bytes: usize,
    max_output_bytes: usize,
    funded_units: Option<u64>,
    meter: Meter,
}
impl StreamingSession {
    pub fn new(
        backend: Backend,
        max_audio_seconds: u64,
        max_text_bytes: usize,
        max_output_bytes: usize,
        funded_units: Option<u64>,
    ) -> Self {
        Self {
            backend,
            phase: Phase::Waiting,
            id: None,
            rate: 0,
            audio_bytes: 0,
            frames: None,
            text_bytes: 0,
            max_audio_seconds,
            max_text_bytes,
            max_output_bytes,
            funded_units,
            meter: Meter::streaming(match backend {
                Backend::Paraformer => Unit::Seconds,
                Backend::Cosyvoice => Unit::Characters,
            }),
        }
    }
    pub fn task_id(&self) -> Option<&str> {
        self.id.as_deref()
    }
    pub fn waiting_started(&self) -> bool {
        self.phase == Phase::Starting
    }
    pub fn waiting_run(&self) -> bool {
        self.phase == Phase::Waiting
    }
    pub fn complete(&self) -> bool {
        self.phase == Phase::Done
    }
    pub fn billing_usage(&self) -> &Usage {
        self.meter.usage()
    }
    pub fn coverage_floor(&self) -> u64 {
        if self.backend == Backend::Paraformer && self.rate != 0 {
            // Integer supplier seconds can omit a fractional input second.
            // This is a lower-bound cross-check, not a billable unit estimate;
            // audio() still enforces the exact bounded input exposure.
            (self.audio_bytes / (u64::from(self.rate) * 2)).max(1)
        } else {
            1
        }
    }
    fn header(&self, v: &Value) -> Result<()> {
        if v.pointer("/header/task_id").and_then(Value::as_str) != self.id.as_deref() {
            return Err(protocol("speech task ID mismatch"));
        }
        Ok(())
    }
    pub fn client(&mut self, v: &mut Value, model: &str) -> Result<()> {
        if v.pointer("/header/streaming").and_then(Value::as_str) != Some("duplex") {
            return Err(invalid("speech streaming must be duplex"));
        }
        match v.pointer("/header/action").and_then(Value::as_str) {
            Some("run-task") if self.phase == Phase::Waiting => {
                let id = v
                    .pointer("/header/task_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| invalid("missing speech task ID"))?;
                if id.len() != 36
                    || !id.bytes().enumerate().all(|(i, b)| {
                        if [8, 13, 18, 23].contains(&i) {
                            b == b'-'
                        } else {
                            b.is_ascii_hexdigit()
                        }
                    })
                {
                    return Err(invalid("speech task ID must be a UUID"));
                }
                let (task, function) = match self.backend {
                    Backend::Paraformer => ("asr", "recognition"),
                    Backend::Cosyvoice => ("tts", "SpeechSynthesizer"),
                };
                if v.pointer("/payload/task_group").and_then(Value::as_str) != Some("audio")
                    || v.pointer("/payload/task").and_then(Value::as_str) != Some(task)
                    || v.pointer("/payload/function").and_then(Value::as_str) != Some(function)
                {
                    return Err(invalid("speech task/function does not match route"));
                }
                let p = &v["payload"]["parameters"];
                let encoding = match (self.backend, p.get("format")) {
                    (_, Some(f)) if f == "pcm" => None,
                    (Backend::Cosyvoice, None) => Some(OutputFormat::Mp3),
                    (Backend::Cosyvoice, Some(f)) if f == "mp3" => Some(OutputFormat::Mp3),
                    (Backend::Cosyvoice, Some(f)) if f == "opus" => Some(OutputFormat::Opus),
                    _ => return Err(invalid("unsupported live speech format")),
                };
                let rate = if self.backend == Backend::Cosyvoice && p.get("sample_rate").is_none() {
                    22050
                } else {
                    p["sample_rate"]
                        .as_u64()
                        .and_then(|n| u32::try_from(n).ok())
                        .ok_or_else(|| invalid("speech requires explicit sample_rate"))?
                };
                let rates: &[u32] = match self.backend {
                    Backend::Paraformer => &[8000, 16000, 24000, 48000],
                    Backend::Cosyvoice => &[8000, 16000, 22050, 24000, 44100, 48000],
                };
                if !rates.contains(&rate)
                    || ["channels", "channel_count", "audio_channels"]
                        .iter()
                        .any(|k| p.get(*k).is_some_and(|n| n.as_u64() != Some(1)))
                {
                    return Err(invalid("unsupported speech sample rate/channels"));
                }
                let input = v["payload"]["input"]
                    .as_object()
                    .ok_or_else(|| invalid("speech input must be an object"))?;
                match self.backend {
                    Backend::Paraformer if input.keys().any(|k| k != "context") => {
                        return Err(invalid("ASR input only accepts context"));
                    }
                    Backend::Cosyvoice
                        if !input.is_empty()
                            || p["voice"].as_str().is_none_or(|s| {
                                s.is_empty() || s.len() > 256 || s.chars().any(char::is_control)
                            })
                            || p.get("text_type").is_some_and(|s| s != "PlainText")
                            || p.get("enable_ssml").is_some_and(|s| s != false) =>
                    {
                        return Err(invalid(
                            "TTS requires explicit voice, empty input and plain text",
                        ));
                    }
                    _ => {}
                }
                self.id = Some(id.to_owned());
                self.rate = rate;
                self.frames = encoding.map(|f| Frames::new(f, rate, self.max_audio_seconds));
                v["payload"]["model"] = Value::String(model.into());
                if self.backend == Backend::Cosyvoice {
                    v["payload"]["parameters"]["text_type"] = Value::String("PlainText".into());
                    v["payload"]["parameters"]["enable_ssml"] = Value::Bool(false);
                }
                self.meter.require_coverage(1);
                self.phase = Phase::Starting;
            }
            Some("continue-task") if self.phase == Phase::Active => {
                self.header(v)?;
                let payload = v["payload"]
                    .as_object()
                    .ok_or_else(|| invalid("invalid speech payload"))?;
                let input = v["payload"]["input"]
                    .as_object()
                    .ok_or_else(|| invalid("invalid speech input"))?;
                if payload.keys().any(|k| k != "input") {
                    return Err(invalid("continue-task cannot change speech configuration"));
                }
                if self.backend == Backend::Cosyvoice {
                    if input.keys().any(|k| k != "text") {
                        return Err(invalid("TTS input only accepts text"));
                    }
                    let text = input
                        .get("text")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| invalid("TTS text is empty"))?;
                    if text.chars().count() > 20000 {
                        return Err(invalid("TTS chunk exceeds character limit"));
                    }
                    self.text_bytes = self
                        .text_bytes
                        .checked_add(text.len())
                        .filter(|n| {
                            *n <= self.max_text_bytes
                                && self.funded_units.is_none_or(|m| *n as u64 <= m)
                        })
                        .ok_or(crate::Error::Limit("live speech text"))?;
                } else if input.keys().any(|k| k != "context") {
                    return Err(invalid("ASR continue-task only accepts context"));
                }
            }
            Some("finish-task") if self.phase == Phase::Active => {
                self.header(v)?;
                let payload = &v["payload"];
                let cancel = self.backend == Backend::Cosyvoice
                    && payload["input"] == serde_json::json!({"directive":"cancel"});
                if payload.as_object().is_none_or(|o| o.len() != 1)
                    || (!cancel && !payload["input"].as_object().is_some_and(|o| o.is_empty()))
                {
                    return Err(invalid("invalid finish-task input"));
                }
                if cancel {
                    self.meter.require_coverage(self.coverage_floor());
                    self.phase = Phase::Cancelling;
                    return Ok(());
                }
                if self.backend == Backend::Paraformer
                    && (self.audio_bytes == 0 || !self.audio_bytes.is_multiple_of(2))
                    || self.backend == Backend::Cosyvoice && self.text_bytes == 0
                {
                    return Err(invalid("speech input is empty or incomplete PCM16"));
                }
                self.meter.require_coverage(self.coverage_floor());
                self.phase = Phase::Finishing;
            }
            _ => return Err(invalid("unknown or out-of-order speech client event")),
        }
        Ok(())
    }
    fn audio(&mut self, bytes: &[u8]) -> Result<()> {
        if bytes.is_empty() {
            return Err(invalid("empty speech audio frame"));
        }
        let duration = if self.backend == Backend::Paraformer {
            self.funded_units
                .map_or(self.max_audio_seconds, |n| n.min(self.max_audio_seconds))
        } else {
            self.max_audio_seconds
        };
        self.audio_bytes = self
            .audio_bytes
            .checked_add(bytes.len() as u64)
            .filter(|n| {
                (self.frames.is_some()
                    || *n
                        <= duration
                            .saturating_mul(u64::from(self.rate))
                            .saturating_mul(2))
                    && (self.backend == Backend::Paraformer || *n <= self.max_output_bytes as u64)
            })
            .ok_or(crate::Error::Limit("live speech audio"))?;
        Ok(())
    }
    pub fn client_binary(&mut self, bytes: &[u8]) -> Result<()> {
        if self.backend != Backend::Paraformer || self.phase != Phase::Active {
            return Err(invalid("unexpected speech input audio"));
        }
        self.audio(bytes)
    }
    pub fn server_binary(&mut self, bytes: &[u8]) -> Result<()> {
        if self.backend != Backend::Cosyvoice
            || !matches!(self.phase, Phase::Active | Phase::Finishing)
        {
            return Err(protocol("unexpected speech output audio"));
        }
        if let Some(frames) = &mut self.frames {
            frames.push(bytes)?;
        }
        self.audio(bytes)
            .map_err(|_| protocol("speech output audio exceeds bounds"))
    }
    pub fn server(&mut self, v: &Value) -> Result<Event> {
        self.header(v)?;
        let event = v.pointer("/header/event").and_then(Value::as_str);
        if event == Some("task-failed") {
            return Err(protocol("speech upstream task failed"));
        }
        self.meter.observe(
            v,
            matches!(self.phase, Phase::Finishing | Phase::Cancelling),
        )?;
        match event {
            Some("task-started") if self.phase == Phase::Starting => {
                self.phase = Phase::Active;
                Ok(Event::Started)
            }
            Some("result-generated") if matches!(self.phase, Phase::Active | Phase::Finishing) => {
                if self.backend == Backend::Paraformer {
                    let s = &v["payload"]["output"]["sentence"];
                    if s["heartbeat"] != true
                        && (s["text"].as_str().is_none()
                            || s["sentence_end"].as_bool().is_none()
                            || s["begin_time"].as_u64().is_none())
                    {
                        return Err(protocol("invalid ASR sentence"));
                    }
                } else if !matches!(
                    v.pointer("/payload/output/type").and_then(Value::as_str),
                    Some("sentence-begin" | "sentence-synthesis" | "sentence-end")
                ) {
                    return Err(protocol("unsupported TTS result event"));
                }
                Ok(Event::Progress)
            }
            Some("task-finished") if self.phase == Phase::Cancelling => {
                self.phase = Phase::Done;
                Ok(Event::Finished)
            }
            Some("task-finished") if self.phase == Phase::Finishing => {
                if let Some(frames) = &self.frames {
                    frames.finish()?;
                } else if self.backend == Backend::Cosyvoice
                    && (self.audio_bytes == 0 || !self.audio_bytes.is_multiple_of(2))
                {
                    return Err(protocol("TTS output is empty or incomplete PCM16"));
                }
                self.phase = Phase::Done;
                Ok(Event::Finished)
            }
            _ => Err(protocol("unknown or out-of-order speech upstream event")),
        }
    }
}
