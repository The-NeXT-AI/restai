//! Task-oriented speech WS and HTTP bridge protocol. No networking or codec processes.
//! Protocol framing and deliberately restricted HTTP mapping.
mod frames;
mod streaming;
use super::multipart;
use crate::protocol::realtime::audio::{AudioConverter, AudioFormat};
use crate::{Error, Result};
use bytes::Bytes;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
pub use streaming::{StreamingSession, parse_message};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Paraformer,
    Cosyvoice,
}
impl Backend {
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "dashscope-asr-ws" => Some(Self::Paraformer),
            "dashscope-tts-ws" => Some(Self::Cosyvoice),
            _ => None,
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    Json,
    VerboseJson,
    Text,
    Srt,
    Vtt,
    Pcm,
    Mp3,
    Opus,
    Wav,
    Gemini,
    GeminiWav,
    GeminiConverted { format: AudioFormat, wav: bool },
}
/// Audio is a slice of the bounded HTTP upload, not another copy of the file.
pub struct SpeechRequest {
    pub backend: Backend,
    pub audio: Bytes,
    pub text: String,
    pub speed: Option<f64>,
    pub instructions: Option<String>,
    pub voice: String,
    pub language: Option<String>,
    pub sample_rate: u32,
    pub output: OutputFormat,
}
/// OpenAI names have no implied identity on another provider.
pub fn openai_voice(voice: &str) -> bool {
    matches!(
        voice,
        "alloy"
            | "ash"
            | "ballad"
            | "coral"
            | "echo"
            | "fable"
            | "nova"
            | "onyx"
            | "sage"
            | "shimmer"
            | "verse"
            | "marin"
            | "cedar"
    )
}
fn invalid(s: &str) -> Error {
    Error::Invalid(s.into())
}
fn protocol(s: &str) -> Error {
    Error::Protocol(s.into())
}
fn field<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key]
        .as_str()
        .ok_or_else(|| invalid("speech parameter must be a string"))
}
fn rate(s: &str) -> Result<u32> {
    let rate = s
        .parse()
        .map_err(|_| invalid("invalid audio sample_rate"))?;
    if ![8000, 16000, 24000, 48000].contains(&rate) {
        return Err(Error::Unsupported(
            "ASR sample_rate must be 8/16/24/48 kHz".into(),
        ));
    }
    Ok(rate)
}
impl SpeechRequest {
    /// Normalize an explicitly supported HTTP client without changing the
    /// upstream task, voice identity or trusted supplier billing evidence.
    pub fn parse_client(
        source: super::Spec,
        backend: Backend,
        body: Bytes,
        content_type: &str,
        max_audio_seconds: u64,
        max_text_bytes: usize,
    ) -> Result<Self> {
        Self::parse_client_with_policy(
            source,
            backend,
            body,
            content_type,
            max_audio_seconds,
            max_text_bytes,
            true,
        )
    }

    pub fn parse_client_with_policy(
        source: super::Spec,
        backend: Backend,
        body: Bytes,
        content_type: &str,
        max_audio_seconds: u64,
        max_text_bytes: usize,
        strict: bool,
    ) -> Result<Self> {
        if source.format == super::Format::Openai {
            return Self::parse_with_policy(
                backend,
                body,
                content_type,
                max_audio_seconds,
                max_text_bytes,
                strict,
            );
        }
        if source.name != "gemini-speech"
            || source.format != super::Format::Gemini
            || backend != Backend::Cosyvoice
        {
            return Err(Error::Unsupported("unsupported HTTP speech client".into()));
        }
        if !content_type
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .eq_ignore_ascii_case("application/json")
        {
            return Err(invalid("TTS bridge requires application/json"));
        }
        // Check nested duplicates before normalizing. A Portal dynamic entry
        // selects its public model in the body; it never overrides the fixed
        // upstream model passed to run_task.
        let mut value = parse_message(&body)?;
        if let Some(model) = value
            .as_object_mut()
            .expect("validated object")
            .remove("model")
        {
            if model.as_str().is_none_or(|m| m.is_empty() || m.len() > 256) {
                return Err(invalid("model must be a bounded string"));
            }
        }
        crate::protocol::normalize_generate_content(&mut value)?;
        let target = super::Spec {
            name: "openai-speech",
            operation: super::Operation::Speech,
            format: super::Format::Openai,
        };
        if !strict {
            super::adapt_options(source, target, &mut value, "bridge");
        }
        let normalized = super::convert_json_request(source, target, &value, "bridge")?;
        let mut input = Self::parse(
            backend,
            crate::json::to_vec(&normalized)?.into(),
            "application/json",
            max_audio_seconds,
            max_text_bytes,
        )?;
        let config = &value["generationConfig"];
        input.output = gemini_encoding(
            &config["responseFormat"]["audio"],
            config["speechConfig"]["voiceConfig"].get("voice").is_some(),
        )?;
        Ok(input)
    }

    pub fn parse(
        backend: Backend,
        body: Bytes,
        content_type: &str,
        max_audio_seconds: u64,
        max_text_bytes: usize,
    ) -> Result<Self> {
        Self::parse_with_policy(
            backend,
            body,
            content_type,
            max_audio_seconds,
            max_text_bytes,
            true,
        )
    }

    fn parse_with_policy(
        backend: Backend,
        body: Bytes,
        content_type: &str,
        max_audio_seconds: u64,
        max_text_bytes: usize,
        strict: bool,
    ) -> Result<Self> {
        let mut r = Self {
            backend,
            audio: Bytes::new(),
            text: String::new(),
            speed: None,
            instructions: None,
            voice: String::new(),
            language: None,
            sample_rate: 24000,
            output: OutputFormat::Pcm,
        };
        if backend == Backend::Cosyvoice {
            if !content_type
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case("application/json")
            {
                return Err(invalid("TTS bridge requires application/json"));
            }
            let v = crate::json::with_slice(&body, |v| {
                let object = v
                    .as_object()
                    .ok_or_else(|| invalid("speech JSON must be an object"))?;
                let mut keys = HashSet::new();
                let mut mapped = serde_json::Map::new();
                for (key, value) in object.iter() {
                    if !keys.insert(key) {
                        return Err(invalid("duplicate speech JSON parameter"));
                    }
                    if ![
                        "model",
                        "input",
                        "voice",
                        "response_format",
                        "speed",
                        "instructions",
                        "stream_format",
                        "sample_rate",
                        "stream",
                    ]
                    .contains(&key)
                    {
                        // Optional controls without an upstream mapping are
                        // ignored, never copied into a provider command.
                        continue;
                    }
                    if value.is_array() || value.is_object() {
                        return Err(invalid("speech parameters must be scalar"));
                    }
                    mapped.insert(key.into(), value.to_owned());
                }
                Ok(Value::Object(mapped))
            })?;
            if v.get("model")
                .is_some_and(|v| v.as_str().is_none_or(|v| v.is_empty() || v.len() > 256))
            {
                return Err(invalid("model must be a string"));
            }
            if v.get("stream").is_some_and(|v| v != false) {
                return Err(Error::Unsupported(
                    "HTTP speech bridge is non-streaming".into(),
                ));
            }
            if v.get("speed")
                .is_some_and(|v| v.as_f64().is_none_or(|n| !n.is_finite() || n <= 0.0))
            {
                return Err(invalid("speech speed must be a positive number"));
            }
            if v.get("stream_format").is_some_and(|v| v != "audio") {
                return Err(Error::Unsupported(
                    "HTTP speech bridge cannot emit SSE".into(),
                ));
            }
            if let Some(n) = v["speed"].as_f64() {
                if strict && !(0.5..=2.0).contains(&n) {
                    return Err(invalid("CosyVoice rate must be 0.5..=2"));
                }
                r.speed = Some(n.clamp(0.5, 2.0));
            }
            if let Some(instruction) = v.get("instructions").filter(|v| !v.is_null()) {
                r.instructions = Some(
                    instruction
                        .as_str()
                        .ok_or_else(|| invalid("instructions must be text"))?
                        .to_owned(),
                );
            }
            r.output = match v.get("response_format").filter(|f| !f.is_null()) {
                None => OutputFormat::Mp3,
                Some(f) if f == "mp3" => OutputFormat::Mp3,
                Some(f) if f == "opus" => OutputFormat::Opus,
                Some(f) if f == "pcm" => OutputFormat::Pcm,
                Some(f) if f == "wav" => OutputFormat::Wav,
                _ => {
                    return Err(Error::Unsupported(
                        "CosyVoice requires mp3, opus, pcm or wav".into(),
                    ));
                }
            };
            if let Some(n) = v.get("sample_rate") {
                r.sample_rate = n
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .filter(|n| [8000, 16000, 22050, 24000, 44100, 48000].contains(n))
                    .ok_or_else(|| invalid("unsupported TTS sample_rate"))?;
            }
            let text = field(&v, "input")?;
            if text.trim().is_empty() || text.len() > max_text_bytes || text.chars().count() > 20000
            {
                return Err(Error::Limit("TTS text length"));
            }
            let voice = field(&v, "voice")?;
            if voice.is_empty() || voice.len() > 256 || voice.chars().any(char::is_control) {
                return Err(invalid(
                    "voice must be an explicit bounded provider voice ID",
                ));
            }
            r.text = text.into();
            r.voice = voice.into();
            return Ok(r);
        }
        let boundary = multipart::boundary(content_type)?;
        let parts = multipart::parse(&body, boundary)?;
        let mut seen = HashSet::new();
        let mut file = None;
        let mut format = None;
        let mut sample_rate = None;
        r.output = OutputFormat::Json;
        for part in parts {
            if !seen.insert(part.name) {
                return Err(invalid("duplicate transcription field"));
            }
            if part.name == "file" {
                file = Some(body.slice(part.data));
                continue;
            }
            if part.filename.is_some() {
                return Err(invalid("only file may contain an uploaded file"));
            }
            let value = std::str::from_utf8(&body[part.data])
                .map_err(|_| invalid("non-UTF8 transcription parameter"))?;
            match part.name {
                "model" => {
                    if value.is_empty() || value.len() > 256 {
                        return Err(invalid("model must be a bounded string"));
                    }
                } // fixed route model wins
                "response_format" => {
                    r.output = match value {
                        "json" => OutputFormat::Json,
                        "verbose_json" if !strict => OutputFormat::VerboseJson,
                        "text" => OutputFormat::Text,
                        "srt" => OutputFormat::Srt,
                        "vtt" => OutputFormat::Vtt,
                        _ => {
                            return Err(Error::Unsupported(
                                "ASR bridge supports json, text, srt and vtt".into(),
                            ));
                        }
                    }
                }
                "language" => {
                    if ["zh", "en", "ja", "yue", "ko", "de", "fr", "ru"].contains(&value) {
                        r.language = Some(value.into());
                    }
                }
                "sample_rate" => sample_rate = Some(rate(value)?),
                "audio_format" => {
                    if !["pcm", "wav"].contains(&value) {
                        return Err(Error::Unsupported(
                            "ASR audio_format must be pcm or wav".into(),
                        ));
                    }
                    format = Some(value.to_owned())
                }
                "stream" => {
                    if value != "false" {
                        return Err(Error::Unsupported(
                            "HTTP speech bridge is non-streaming".into(),
                        ));
                    }
                }
                // Prompt, temperature, timestamps and vendor-specific optional
                // controls have no mapping to this task backend.
                _ => {}
            }
        }
        let file = file.ok_or_else(|| invalid("transcription requires one file"))?;
        let is_wav = file.starts_with(b"RIFF");
        if format.as_deref() == Some("wav") || (format.is_none() && is_wav) {
            let (audio, wav_rate) = read_wav(file)?;
            if sample_rate.is_some_and(|n| n != wav_rate) {
                return Err(invalid("sample_rate disagrees with WAV header"));
            }
            r.audio = audio;
            r.sample_rate = wav_rate;
        } else if format.as_deref() == Some("pcm") && !is_wav {
            r.audio = file;
            r.sample_rate =
                sample_rate.ok_or_else(|| invalid("raw PCM requires explicit sample_rate"))?;
        } else {
            return Err(Error::Unsupported(
                "ASR requires PCM WAV or explicit audio_format=pcm and sample_rate".into(),
            ));
        }
        if r.audio.is_empty() || !r.audio.len().is_multiple_of(2) {
            return Err(invalid(
                "ASR requires non-empty, sample-aligned mono PCM16LE",
            ));
        }
        if r.audio.len() as u64
            > u64::from(r.sample_rate)
                .saturating_mul(2)
                .saturating_mul(max_audio_seconds)
        {
            return Err(Error::Limit("ASR audio duration"));
        }
        Ok(r)
    }
    pub fn run_task(&self, id: &str, model: &str) -> Value {
        let format = match self.output {
            OutputFormat::Mp3 => "mp3",
            OutputFormat::Opus => "opus",
            _ => "pcm",
        };
        let mut parameters = json!({"format":format, "sample_rate":self.sample_rate});
        if let Some(language) = &self.language {
            parameters["language_hints"] = json!([language]);
        }
        if self.backend == Backend::Cosyvoice {
            parameters["voice"] = json!(self.voice);
            if let Some(rate) = self.speed {
                parameters["rate"] = json!(rate);
            }
            if let Some(instruction) = &self.instructions {
                parameters["instruction"] = json!(instruction);
            }
            parameters["text_type"] = json!("PlainText");
            parameters["enable_ssml"] = json!(false);
        }
        let (task, function) = if self.backend == Backend::Paraformer {
            ("asr", "recognition")
        } else {
            ("tts", "SpeechSynthesizer")
        };
        json!({"header":{"action":"run-task","task_id":id,"streaming":"duplex"},
            "payload":{"task_group":"audio","task":task,"function":function,"model":model,"parameters":parameters,"input":{}}})
    }
    pub fn continue_task(&self, id: &str) -> Value {
        json!({"header":{"action":"continue-task","task_id":id,"streaming":"duplex"},"payload":{"input":{"text":self.text}}})
    }
}
pub fn finish_task(id: &str) -> Value {
    json!({"header":{"action":"finish-task","task_id":id,"streaming":"duplex"},"payload":{"input":{}}})
}
/// Strict RIFF/WAVE PCM16LE mono reader. Unknown chunks (including padding) are skipped.
pub fn read_wav(bytes: Bytes) -> Result<(Bytes, u32)> {
    if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(invalid("invalid WAV header"));
    }
    let u32le = |b: &[u8]| u32::from_le_bytes(b.try_into().expect("four bytes"));
    if u32le(&bytes[4..8]) as usize != bytes.len() - 8 {
        return Err(invalid("WAV length mismatch"));
    }
    let mut pos = 12usize;
    let mut sample_rate = None;
    let mut data = None;
    while pos < bytes.len() {
        if bytes.len() - pos < 8 {
            return Err(invalid("truncated WAV chunk"));
        }
        let len = u32le(&bytes[pos + 4..pos + 8]) as usize;
        let start = pos + 8;
        let end = start
            .checked_add(len)
            .filter(|n| *n <= bytes.len())
            .ok_or_else(|| invalid("WAV chunk length"))?;
        match &bytes[pos..pos + 4] {
            b"fmt " => {
                if sample_rate.is_some()
                    || !matches!(len, 16 | 18)
                    || bytes[start..start + 2] != [1, 0]
                    || bytes[start + 2..start + 4] != [1, 0]
                    || bytes[start + 12..start + 14] != [2, 0]
                    || bytes[start + 14..start + 16] != [16, 0]
                    || (len == 18 && bytes[start + 16..end] != [0, 0])
                {
                    return Err(Error::Unsupported(
                        "WAV must be mono PCM16LE without extensions".into(),
                    ));
                }
                let rate = rate(&u32le(&bytes[start + 4..start + 8]).to_string())?;
                if u32le(&bytes[start + 8..start + 12]) != rate * 2 {
                    return Err(invalid("WAV byte rate mismatch"));
                }
                sample_rate = Some(rate);
            }
            b"data" => {
                if data.is_some() {
                    return Err(invalid("multiple WAV data chunks"));
                }
                data = Some(start..end);
            }
            _ => {}
        }
        pos = end
            .checked_add(len % 2)
            .filter(|n| *n <= bytes.len())
            .ok_or_else(|| invalid("missing WAV chunk padding"))?;
    }
    Ok((
        bytes.slice(data.ok_or_else(|| invalid("missing WAV data"))?),
        sample_rate.ok_or_else(|| invalid("missing WAV fmt"))?,
    ))
}
pub fn wav_header(bytes: usize, rate: u32) -> Result<[u8; 44]> {
    if !bytes.is_multiple_of(2) || ![8000, 16000, 22050, 24000, 44100, 48000].contains(&rate) {
        return Err(invalid("WAV requires aligned PCM16 and a supported rate"));
    }
    let length = u32::try_from(bytes)
        .ok()
        .filter(|n| *n <= u32::MAX - 36)
        .ok_or(Error::UpstreamLimit("WAV length"))?;
    let mut h = [0u8; 44];
    h[..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(&(length + 36).to_le_bytes());
    h[8..16].copy_from_slice(b"WAVEfmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes());
    h[20..22].copy_from_slice(&1u16.to_le_bytes());
    h[22..24].copy_from_slice(&1u16.to_le_bytes());
    h[24..28].copy_from_slice(&rate.to_le_bytes());
    h[28..32].copy_from_slice(&(rate * 2).to_le_bytes());
    h[32..34].copy_from_slice(&2u16.to_le_bytes());
    h[34..36].copy_from_slice(&16u16.to_le_bytes());
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&length.to_le_bytes());
    Ok(h)
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    Started,
    Progress,
    Finished,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Starting,
    Active,
    Finishing,
    Done,
}
struct Sentence {
    begin_ms: u64,
    end_ms: Option<u64>,
    text: String,
    final_: bool,
}
/// Per-task state; partial ASR hypotheses replace each other rather than being appended.
pub struct Session {
    backend: Backend,
    id: String,
    phase: Phase,
    sentences: BTreeMap<(bool, u64), Sentence>,
    text_bytes: usize,
    audio: Vec<u8>,
    max_output: usize,
    frames: Option<frames::Frames>,
    meter: crate::billing::speech::Meter,
}
impl Session {
    pub fn new(backend: Backend, id: String, max_output: usize) -> Self {
        Self {
            backend,
            id,
            phase: Phase::Starting,
            sentences: BTreeMap::new(),
            text_bytes: 0,
            audio: Vec::new(),
            max_output,
            frames: None,
            meter: crate::billing::speech::Meter::new(match backend {
                Backend::Paraformer => crate::billing::speech::Unit::Seconds,
                Backend::Cosyvoice => crate::billing::speech::Unit::Characters,
            }),
        }
    }
    /// Select the supplier framing before receiving the first audio byte.
    pub fn for_request(input: &SpeechRequest, id: String, max_output: usize, seconds: u64) -> Self {
        let mut s = Self::new(input.backend, id, max_output);
        if matches!(input.output, OutputFormat::Mp3 | OutputFormat::Opus) {
            s.frames = Some(frames::Frames::new(
                input.output,
                input.sample_rate,
                seconds,
            ));
        }
        s
    }
    /// Conservative retained payload/node exposure; transport reserves before growth.
    pub fn retained_bytes(&self) -> usize {
        self.audio
            .len()
            .saturating_add(self.text_bytes)
            .saturating_add(self.sentences.len().saturating_mul(256))
    }
    pub fn require_billing_coverage(&mut self, units: u64) {
        self.meter.require_coverage(units);
    }
    pub fn billing_usage(&self) -> &crate::billing::speech::Usage {
        self.meter.usage()
    }
    pub fn input_finished(&mut self) -> Result<()> {
        if self.phase == Phase::Active {
            self.phase = Phase::Finishing;
        } else if self.phase != Phase::Finishing {
            return Err(protocol("speech input finished out of order"));
        }
        Ok(())
    }
    /// Reject ambiguous semantic fields, including escaped duplicate names, before
    /// constructing a compatibility object. Provider payloads never become HTTP 400.
    pub fn server_json(&mut self, bytes: &[u8]) -> Result<Event> {
        let paths: Vec<Vec<String>> = [
            &["header", "task_id"][..],
            &["header", "event"],
            &["payload", "output", "type"],
            &["payload", "output", "sentence", "begin_time"],
            &["payload", "output", "sentence", "end_time"],
            &["payload", "output", "sentence", "sentence_id"],
            &["payload", "output", "sentence", "text"],
            &["payload", "output", "sentence", "sentence_end"],
            &["payload", "output", "sentence", "heartbeat"],
            &["payload", "usage"],
            &["payload", "usage", "duration"],
            &["payload", "usage", "characters"],
            &["payload", "usage", "input_tokens"],
            &["payload", "usage", "output_tokens"],
            &["payload", "usage", "total_tokens"],
        ]
        .into_iter()
        .map(|p| p.iter().map(|s| (*s).into()).collect())
        .collect();
        let spans = crate::json::raw::select(bytes, &paths)
            .map_err(|_| protocol("invalid or ambiguous speech upstream JSON"))?;
        // Materialize only scalar fields needed by the state machine. Arbitrary
        // provider metadata/word arrays cannot inflate the retained DOM.
        let mut v = json!({"header":{}, "payload":{"output":{"sentence":{}},"usage":{}}});
        for (path, span) in paths.iter().zip(spans) {
            if let Some(span) = span {
                if path.as_slice() == ["payload", "usage"] {
                    crate::json::with_slice(span, |v| {
                        if v.is_null() {
                            return Ok(());
                        }
                        let object = v
                            .as_object()
                            .ok_or_else(|| protocol("speech usage must be object/null"))?;
                        if object.keys().any(|key| {
                            ![
                                "duration",
                                "characters",
                                "input_tokens",
                                "output_tokens",
                                "total_tokens",
                            ]
                            .contains(&key)
                        }) {
                            return Err(protocol("unknown speech billing unit"));
                        }
                        Ok(())
                    })
                    .map_err(|_| protocol("invalid speech usage object"))?;
                    continue;
                }
                if matches!(span.trim_ascii_start().first(), Some(b'[' | b'{')) {
                    return Err(protocol("speech upstream field must be scalar"));
                }
                let value: Value = crate::json::from_slice(span)
                    .map_err(|_| protocol("invalid speech upstream field"))?;
                if value.is_array() || value.is_object() {
                    return Err(protocol("speech upstream field must be scalar"));
                }
                let mut cursor = &mut v;
                for key in &path[..path.len() - 1] {
                    cursor = &mut cursor[key];
                }
                cursor[&path[path.len() - 1]] = value;
            }
        }
        self.server(&v)
    }
    pub fn server(&mut self, v: &Value) -> Result<Event> {
        if v.pointer("/header/task_id").and_then(Value::as_str) != Some(&self.id) {
            return Err(protocol("speech upstream task ID mismatch"));
        }
        self.meter.observe(v, self.phase == Phase::Finishing)?;
        match v.pointer("/header/event").and_then(Value::as_str) {
            Some("task-failed") => Err(protocol("speech upstream task failed")), // never leak raw provider errors/keys
            Some("task-started") if self.phase == Phase::Starting => {
                self.phase = Phase::Active;
                Ok(Event::Started)
            }
            Some("result-generated") if matches!(self.phase, Phase::Active | Phase::Finishing) => {
                if self.backend == Backend::Paraformer {
                    let s = &v["payload"]["output"]["sentence"];
                    if s.get("heartbeat").is_some_and(|v| v == true) {
                        return Ok(Event::Progress);
                    }
                    let begin = s["begin_time"]
                        .as_u64()
                        .ok_or_else(|| protocol("ASR sentence begin_time"))?;
                    let begin_ms = begin;
                    let end_ms = s["end_time"].as_u64();
                    let begin = match s.get("sentence_id") {
                        Some(id) => (
                            true,
                            id.as_u64().ok_or_else(|| protocol("ASR sentence_id"))?,
                        ),
                        None => (false, begin),
                    };
                    let text = s["text"]
                        .as_str()
                        .ok_or_else(|| protocol("ASR sentence text"))?;
                    let final_ = s["sentence_end"]
                        .as_bool()
                        .ok_or_else(|| protocol("ASR sentence_end"))?;
                    if let Some(old) = self.sentences.get(&begin) {
                        if old.final_ {
                            if final_
                                && old.text == text
                                && old.begin_ms == begin_ms
                                && old.end_ms == end_ms
                            {
                                return Ok(Event::Progress);
                            }
                            return Err(protocol("ASR final sentence changed"));
                        }
                        self.text_bytes -= old.text.len();
                    }
                    self.text_bytes = self
                        .text_bytes
                        .checked_add(text.len())
                        .filter(|n| *n <= self.max_output)
                        .ok_or(Error::UpstreamLimit("ASR output text"))?;
                    let count =
                        self.sentences.len() + usize::from(!self.sentences.contains_key(&begin));
                    if count
                        .checked_mul(256)
                        .and_then(|n| n.checked_add(self.text_bytes))
                        .is_none_or(|n| n > self.max_output)
                    {
                        return Err(Error::UpstreamLimit("ASR retained sentences"));
                    }
                    self.sentences.insert(
                        begin,
                        Sentence {
                            begin_ms,
                            end_ms,
                            text: text.into(),
                            final_,
                        },
                    );
                } else if !matches!(
                    v.pointer("/payload/output/type").and_then(Value::as_str),
                    Some("sentence-begin" | "sentence-synthesis" | "sentence-end")
                ) {
                    return Err(protocol("unsupported TTS result event"));
                }
                Ok(Event::Progress)
            }
            Some("task-finished") if self.phase == Phase::Finishing => {
                if self
                    .sentences
                    .values()
                    .any(|s| !s.final_ && !s.text.is_empty())
                {
                    return Err(protocol("ASR task ended with unfinished hypothesis"));
                }
                if let Some(frames) = &self.frames {
                    frames.finish()?;
                } else if self.backend == Backend::Cosyvoice
                    && (self.audio.is_empty() || !self.audio.len().is_multiple_of(2))
                {
                    return Err(protocol("TTS output is empty or incomplete PCM16"));
                }
                self.phase = Phase::Done;
                Ok(Event::Finished)
            }
            _ => Err(protocol("unknown or out-of-order speech upstream event")),
        }
    }
    pub fn binary(&mut self, bytes: &[u8]) -> Result<()> {
        if self.backend != Backend::Cosyvoice
            || !matches!(self.phase, Phase::Active | Phase::Finishing)
        {
            return Err(protocol("unexpected speech binary frame"));
        }
        if self
            .audio
            .len()
            .checked_add(bytes.len())
            .is_none_or(|n| n > self.max_output)
        {
            return Err(Error::UpstreamLimit("TTS output audio"));
        }
        if let Some(frames) = &mut self.frames {
            frames.push(bytes)?;
        }
        self.audio.extend_from_slice(bytes);
        Ok(())
    }
    pub fn response(
        self,
        output: OutputFormat,
        sample_rate: u32,
    ) -> Result<(&'static str, Vec<u8>)> {
        if self.phase != Phase::Done {
            return Err(protocol("speech task has no trusted terminal event"));
        }
        if self.frames.as_ref().map(|f| f.format)
            != matches!(output, OutputFormat::Mp3 | OutputFormat::Opus).then_some(output)
        {
            return Err(protocol("compressed TTS format mismatch"));
        }
        let (ct, bytes) = match output {
            OutputFormat::Mp3 => ("audio/mpeg", self.audio),
            OutputFormat::Opus => ("audio/ogg; codecs=opus", self.audio),
            OutputFormat::Srt | OutputFormat::Vtt => {
                let vtt = output == OutputFormat::Vtt;
                let mime = if vtt {
                    "text/vtt; charset=utf-8"
                } else {
                    "application/x-subrip; charset=utf-8"
                };
                (mime, subtitles(self.sentences, vtt, self.max_output)?)
            }
            OutputFormat::VerboseJson => {
                let mut sentences = self
                    .sentences
                    .into_values()
                    .filter(|s| s.final_)
                    .collect::<Vec<_>>();
                sentences.sort_by_key(|s| s.begin_ms);
                let mut text = String::new();
                let mut segments = Vec::new();
                for sentence in sentences {
                    text.push_str(&sentence.text);
                    let start = sentence.begin_ms;
                    if let Some(end) = sentence.end_ms.filter(|t| *t >= start) {
                        segments.push(json!({"id":segments.len(), "text":sentence.text,
                            "start":start as f64 / 1000.0, "end":end as f64 / 1000.0}));
                    }
                }
                let response = json!({"task":"transcribe","text":text,"segments":segments});
                ("application/json", crate::json::to_vec(&response)?)
            }
            OutputFormat::Json | OutputFormat::Text => {
                let text: String = self
                    .sentences
                    .into_values()
                    .filter(|s| s.final_)
                    .map(|s| s.text)
                    .collect();
                if output == OutputFormat::Json {
                    (
                        "application/json",
                        crate::json::to_vec(&json!({"text":text}))?,
                    )
                } else {
                    ("text/plain; charset=utf-8", text.into_bytes())
                }
            }
            OutputFormat::Pcm => ("application/octet-stream", self.audio),
            OutputFormat::GeminiConverted { format, wav } => (
                "application/json",
                gemini_converted(&self.audio, sample_rate, format, wav, self.max_output)?,
            ),
            OutputFormat::Gemini | OutputFormat::GeminiWav => {
                use base64::Engine;
                let wav = output == OutputFormat::GeminiWav;
                let mime = if wav {
                    "audio/wav".into()
                } else {
                    format!("audio/pcm;rate={sample_rate}")
                };
                let mut value = json!({"candidates":[{
                    "content":{"role":"model","parts":[{"inlineData":{
                        "mimeType":mime,"data":""
                    }}]},
                    "finishReason":"STOP"
                }]});
                // Bound the entire JSON envelope and base64 expansion before
                // allocating either copy of the encoded audio.
                let envelope_len = crate::json::to_vec(&value)?.len();
                let encoded_len = self
                    .audio
                    .len()
                    .saturating_add(if wav { 44 } else { 0 })
                    .div_ceil(3)
                    .checked_mul(4)
                    .and_then(|n| n.checked_add(envelope_len))
                    .ok_or(Error::UpstreamLimit("speech HTTP response"))?;
                if encoded_len > self.max_output {
                    return Err(Error::UpstreamLimit("speech HTTP response"));
                }
                let mut audio = self.audio;
                if wav {
                    let header = wav_header(audio.len(), sample_rate)?;
                    audio.splice(..0, header);
                }
                value["candidates"][0]["content"]["parts"][0]["inlineData"]["data"] =
                    json!(base64::engine::general_purpose::STANDARD.encode(&audio));
                ("application/json", crate::json::to_vec(&value)?)
            }
            OutputFormat::Wav => {
                let header = wav_header(self.audio.len(), sample_rate)?;
                let mut bytes = Vec::with_capacity(self.audio.len() + 44);
                bytes.extend_from_slice(&header);
                bytes.extend_from_slice(&self.audio);
                ("audio/wav", bytes)
            }
        };
        let limit = self
            .max_output
            .saturating_add(if output == OutputFormat::Wav { 44 } else { 0 });
        if bytes.len() > limit {
            return Err(Error::UpstreamLimit("speech HTTP response"));
        }
        Ok((ct, bytes))
    }
}

/// Gemini HTTP and CosyVoice routes both obtain mono PCM16 before local conversion.
pub fn gemini_encoding(audio: &Value, default_wav: bool) -> Result<OutputFormat> {
    if !audio.is_null() {
        super::convert::fields(audio, &["mimeType", "sampleRate", "delivery"])?;
        if audio
            .get("delivery")
            .is_some_and(|d| d != "INLINE" && d != "DELIVERY_UNSPECIFIED")
        {
            return Err(Error::Unsupported(
                "speech conversion requires inline audio".into(),
            ));
        }
    }
    let (format, wav) = match audio["mimeType"].as_str() {
        Some("AUDIO_MULAW") => (AudioFormat::MuLaw, false),
        Some("AUDIO_ALAW") => (AudioFormat::ALaw, false),
        Some("AUDIO_WAV" | "AUDIO_L16") | None
            if audio["mimeType"].is_null() || audio["mimeType"].is_string() =>
        {
            let n = audio.get("sampleRate").map_or(Some(24000), Value::as_u64);
            let rate = n
                .filter(|n| matches!(n, 8000 | 16000 | 24000 | 48000))
                .ok_or_else(|| invalid("unsupported Gemini PCM sample rate"))?
                as u32;
            let wav = audio["mimeType"]
                .as_str()
                .map_or(default_wav, |s| s == "AUDIO_WAV");
            if rate == 24000 {
                return Ok(if wav {
                    OutputFormat::GeminiWav
                } else {
                    OutputFormat::Gemini
                });
            }
            (AudioFormat::Pcm16(rate), wav)
        }
        _ => {
            return Err(Error::Unsupported(
                "unsupported Gemini speech format".into(),
            ));
        }
    };
    if audio.get("sampleRate").is_some_and(|n| n != format.rate()) {
        return Err(Error::Unsupported("G.711 speech requires 8 kHz".into()));
    }
    Ok(OutputFormat::GeminiConverted { format, wav })
}

/// Convert aligned mono PCM16 with a bounded output, including the resampler tail.
pub fn convert_pcm(pcm: &[u8], rate: u32, format: AudioFormat, max: usize) -> Result<Vec<u8>> {
    if pcm.is_empty() || !pcm.len().is_multiple_of(2) {
        return Err(protocol("unaligned PCM16 speech"));
    }
    let mut converter = AudioConverter::new(AudioFormat::Pcm16(rate), format)?;
    let mut audio = Vec::new();
    for chunk in pcm.chunks(8192) {
        audio.extend(converter.push(chunk)?);
        if audio.len() > max {
            return Err(Error::UpstreamLimit("speech HTTP response"));
        }
    }
    audio.extend(converter.finish()?);
    if audio.len() > max {
        return Err(Error::UpstreamLimit("speech HTTP response"));
    }
    Ok(audio)
}

pub fn gemini_converted(
    pcm: &[u8],
    rate: u32,
    format: AudioFormat,
    wav: bool,
    max: usize,
) -> Result<Vec<u8>> {
    use base64::Engine;
    let mut audio = convert_pcm(pcm, rate, format, max)?;
    let mime = match format {
        AudioFormat::MuLaw => "audio/mulaw;rate=8000".into(),
        AudioFormat::ALaw => "audio/alaw;rate=8000".into(),
        AudioFormat::Pcm16(rate) if wav => {
            audio.splice(..0, wav_header(audio.len(), rate)?);
            "audio/wav".into()
        }
        AudioFormat::Pcm16(rate) => format!("audio/pcm;rate={rate}"),
    };
    if audio.len().div_ceil(3).saturating_mul(4) > max {
        return Err(Error::UpstreamLimit("speech HTTP response"));
    }
    let data = base64::engine::general_purpose::STANDARD.encode(audio);
    let bytes = crate::json::to_vec(&json!({"candidates":[{"content":{"role":"model","parts":[
        {"inlineData":{"mimeType":mime,"data":data}}]},"finishReason":"STOP"}]}))?;
    if bytes.len() > max {
        return Err(Error::UpstreamLimit("speech HTTP response"));
    }
    Ok(bytes)
}

fn subtitles(sentences: BTreeMap<(bool, u64), Sentence>, vtt: bool, max: usize) -> Result<Vec<u8>> {
    use std::fmt::Write;
    let time = |ms: u64| {
        format!(
            "{:02}:{:02}:{:02}{}{:03}",
            ms / 3600000,
            ms / 60000 % 60,
            ms / 1000 % 60,
            if vtt { '.' } else { ',' },
            ms % 1000
        )
    };
    let mut output = if vtt {
        String::from("WEBVTT\n\n")
    } else {
        String::new()
    };
    let mut cues: Vec<_> = sentences
        .into_values()
        .filter(|s| s.final_ && !s.text.trim().is_empty())
        .collect();
    cues.sort_by_key(|s| s.begin_ms);
    for (i, s) in cues.into_iter().enumerate() {
        let end = s
            .end_ms
            .filter(|t| *t > s.begin_ms)
            .ok_or_else(|| protocol("ASR subtitles need complete sentence timestamps"))?;
        if !vtt {
            writeln!(output, "{}", i + 1).unwrap();
        }
        writeln!(output, "{} --> {}", time(s.begin_ms), time(end)).unwrap();
        // Do not let transcript text introduce a second cue or markup.
        for line in s
            .text
            .split(['\r', '\n'])
            .filter(|line| !line.trim().is_empty())
        {
            for c in line.chars() {
                match c {
                    '&' => output.push_str("&amp;"),
                    '<' => output.push_str("&lt;"),
                    '>' => output.push_str("&gt;"),
                    _ => output.push(c),
                }
                if output.len() > max {
                    return Err(Error::UpstreamLimit("speech HTTP response"));
                }
            }
            output.push('\n');
        }
        output.push('\n');
    }
    Ok(output.into_bytes())
}
