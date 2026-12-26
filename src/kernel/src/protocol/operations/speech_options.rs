//! Unary TTS conversion. Modern Gemini supports structured style instructions
//! and defaults to WAV. Keep the legacy prebuilt voice + PCM contract intact.
use super::convert::{fields, text, unsupported};
use crate::{Error, Result};
use serde_json::{Value, json};

pub(super) fn supports_style(model: &str) -> bool {
    matches!(
        model.rsplit('/').next(),
        Some("gemini-3.8-flash-tts" | "gemini-3.8-flash-lite-tts")
    )
}

pub(super) fn to_google(v: &Value, model: &str) -> Result<Value> {
    fields(
        v,
        &[
            "model",
            "input",
            "voice",
            "response_format",
            "instructions",
            "speed",
            "sample_rate",
            "stream_format",
            "stream",
        ],
    )?;
    let modern = supports_style(model);
    if v.get("speed")
        .is_some_and(|n| !n.is_null() && n.as_f64() != Some(1.0))
        || v.get("stream_format")
            .is_some_and(|x| !x.is_null() && x != "audio")
        || v.get("sample_rate")
            .is_some_and(|x| !x.is_null() && x != 24000)
    {
        return Err(unsupported(
            "unmapped speech speed, stream format or sample rate",
        ));
    }
    if !matches!(v["response_format"].as_str(), Some("pcm" | "wav")) {
        return Err(unsupported("Gemini TTS conversion requires PCM or WAV"));
    }
    let voice = text(v, "voice")?;
    if super::speech_ws::openai_voice(&voice) {
        return Err(unsupported(
            "configure a target voice mapping for OpenAI voices",
        ));
    }
    let mut part = json!({"text":text(v,"input")?});
    if !v["instructions"].is_null() && v["instructions"] != "" {
        if !modern {
            return Err(unsupported("style instructions require Gemini 3.8 TTS"));
        }
        part["speechMetadata"] = json!({"style":text(v,"instructions")?});
    }
    let mut config = json!({"responseModalities":["AUDIO"]});
    if modern {
        config["speechConfig"] = json!({"voiceConfig":{"voice":voice}});
        // Request one explicit format for either client output. Wrapping
        // complete PCM locally also handles providers splitting audio parts.
        config["responseFormat"] = json!({"audio":{"mimeType":"AUDIO_L16","sampleRate":24000}});
    } else {
        config["speechConfig"] = json!({"voiceConfig":{"prebuiltVoiceConfig":{"voiceName":voice}}});
    }
    Ok(json!({"contents":[{"role":"user","parts":[part]}],"generationConfig":config}))
}

pub(super) fn from_google(v: &Value, model: &str) -> Result<Value> {
    fields(v, &["contents", "generationConfig", "stream", "model"])?;
    let g = &v["generationConfig"];
    fields(g, &["responseModalities", "responseFormat", "speechConfig"])?;
    fields(&g["speechConfig"], &["voiceConfig"])?;
    let config = &g["speechConfig"]["voiceConfig"];
    let modern = config.get("voice").is_some();
    let voice = if modern {
        fields(config, &["voice"])?;
        text(config, "voice")?
    } else {
        fields(config, &["prebuiltVoiceConfig"])?;
        fields(&config["prebuiltVoiceConfig"], &["voiceName"])?;
        text(&config["prebuiltVoiceConfig"], "voiceName")?
    };
    if g["responseModalities"] != json!(["AUDIO"])
        && !(g["responseModalities"].is_null() && g.get("responseFormat").is_some())
    {
        return Err(unsupported("speech conversion requires AUDIO only"));
    }
    if let Some(format) = g.get("responseFormat") {
        fields(format, &["audio"])?;
    }
    let encoding = super::speech_ws::gemini_encoding(&g["responseFormat"]["audio"], modern)?;
    let wav = encoding == super::speech_ws::OutputFormat::GeminiWav;
    let turn = &v["contents"][0];
    fields(turn, &["role", "parts"])?;
    if v["contents"].as_array().is_none_or(|a| a.len() != 1)
        || turn.get("role").is_some_and(|r| r != "user")
    {
        return Err(unsupported("expected one speech turn"));
    }
    let parts = turn["parts"]
        .as_array()
        .filter(|a| !a.is_empty())
        .ok_or_else(|| Error::Invalid("missing speech parts".into()))?;
    let mut output =
        json!({"model":model,"voice":voice,"response_format":if wav{"wav"}else{"pcm"}});
    let mut input = String::new();
    for part in parts {
        fields(part, &["text", "speechMetadata", "speech_metadata"])?;
        input.push_str(&text(part, "text")?);
        if let Some(metadata) = part
            .get("speechMetadata")
            .or_else(|| part.get("speech_metadata"))
        {
            if parts.len() != 1
                || (part.get("speechMetadata").is_some() && part.get("speech_metadata").is_some())
                || matches!(model, "tts-1" | "tts-1-hd")
            {
                return Err(unsupported("cannot preserve per-part speech instructions"));
            }
            fields(metadata, &["style"])?;
            let style = text(metadata, "style")?;
            if style.chars().count() > 4096 {
                return Err(Error::Invalid("speech instructions too long".into()));
            }
            output["instructions"] = json!(style);
        }
    }
    output["input"] = json!(input);
    Ok(output)
}
