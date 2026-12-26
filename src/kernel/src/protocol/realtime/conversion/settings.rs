use super::*;
fn format(value: &Value, strict: bool) -> Result<AudioFormat> {
    if value.is_null() {
        return Ok(AudioFormat::Pcm16(24000));
    }
    match value.as_str().or_else(|| value["type"].as_str()) {
        Some("pcm16" | "audio/pcm") => {
            if value.is_object() {
                fields(value, &["type", "rate"])?;
            }
            let rate = value
                .get("rate")
                .map(|n| {
                    n.as_u64()
                        .and_then(|v| u32::try_from(v).ok())
                        .ok_or_else(|| Error::Invalid("invalid PCM rate".into()))
                })
                .transpose()?
                .unwrap_or(24000);
            if rate != 24000 && (strict || !matches!(rate, 8000 | 16000 | 48000)) {
                return reject("OpenAI realtime PCM format requires 24kHz");
            }
            Ok(AudioFormat::Pcm16(rate))
        }
        Some("g711_ulaw" | "audio/pcmu") => {
            if value.is_object() {
                fields(value, &["type"])?;
            }
            Ok(AudioFormat::MuLaw)
        }
        Some("g711_alaw" | "audio/pcma") => {
            if value.is_object() {
                fields(value, &["type"])?;
            }
            Ok(AudioFormat::ALaw)
        }
        _ => reject("unsupported realtime audio encoding"),
    }
}
// Walk schema nodes only: property names/defaults/enums are application data.
fn schema(mut value: Value, depth: usize) -> Result<Value> {
    if depth > 32 {
        return Err(Error::Limit("tool schema depth"));
    }
    let m = value
        .as_object_mut()
        .ok_or_else(|| Error::Unsupported("tool parameters must be a schema object".into()))?;
    if let Some(t) = m.get_mut("type")
        && let Some(name) = t.as_str()
    {
        *t = json!(name.to_lowercase());
    }
    if let Some(properties) = m.get_mut("properties") {
        for v in properties
            .as_object_mut()
            .ok_or_else(|| Error::Invalid("schema properties must be an object".into()))?
            .values_mut()
        {
            *v = schema(std::mem::take(v), depth + 1)?;
        }
    }
    for key in ["items", "additionalProperties"] {
        if let Some(v) = m.get_mut(key)
            && v.is_object()
        {
            *v = schema(std::mem::take(v), depth + 1)?;
        }
    }
    for key in ["anyOf", "allOf", "oneOf"] {
        if let Some(Value::Array(a)) = m.get_mut(key) {
            for v in a {
                *v = schema(std::mem::take(v), depth + 1)?;
            }
        }
    }
    Ok(value)
}
impl RealtimeBridge {
    pub(super) fn openai_setup(&mut self, mut session: Value) -> Result<Value> {
        if !self.strict_conversion
            && let Some(obj) = session.as_object_mut()
        {
            for key in ["temperature", "top_p", "metadata", "include", "tracing"] {
                obj.remove(key);
            }
            if let Some(modes) = obj.get_mut("output_modalities")
                && (*modes == json!(["audio", "text"]) || *modes == json!(["text", "audio"]))
            {
                *modes = json!(["audio"]);
            }
            if let Some(input) = session
                .pointer_mut("/audio/input")
                .and_then(Value::as_object_mut)
            {
                input.remove("noise_reduction");
                input.remove("transcription");
            }
            if let Some(output) = session
                .pointer_mut("/audio/output")
                .and_then(Value::as_object_mut)
            {
                if output
                    .get("speed")
                    .and_then(Value::as_f64)
                    .is_some_and(|v| v > 0.0)
                {
                    output.remove("speed");
                }
                if output
                    .get("voice")
                    .is_some_and(|v| v.is_string() || v.is_null())
                {
                    output.remove("voice");
                }
            }
        }
        fields(
            &session,
            &[
                "type",
                "model",
                "instructions",
                "output_modalities",
                "audio",
                "tools",
                "tool_choice",
                "max_output_tokens",
            ],
        )?;
        if session
            .get("model")
            .is_some_and(|v| v.as_str() != Some(&self.model))
            || session.get("type").is_some_and(|v| v != "realtime")
        {
            return reject("realtime model/type is fixed");
        }
        if session["max_output_tokens"] == "inf" {
            if self.setup
                && self.output_limit.is_none()
                && self.source_session.get("max_output_tokens").is_some()
            {
                return reject("Gemini Live configuration is immutable after setup");
            }
            session
                .as_object_mut()
                .expect("validated session")
                .remove("max_output_tokens");
        }
        if let Some(limit) = self.output_limit {
            let requested = session
                .get("max_output_tokens")
                .map(|v| {
                    v.as_u64()
                        .filter(|v| *v > 0)
                        .ok_or_else(|| Error::Invalid("invalid max_output_tokens".into()))
                })
                .transpose()?
                .unwrap_or(limit);
            session["max_output_tokens"] = json!(requested.min(limit));
        }
        if self.setup {
            for (k, v) in session.as_object().expect("object") {
                if self.source_session.get(k) != Some(v) && k != "type" {
                    return reject("Gemini Live configuration is immutable after setup");
                }
            }
            return Ok(Value::Null);
        }
        let audio = &session["audio"];
        if !audio.is_null() {
            fields(audio, &["input", "output"])?;
        }
        if let Some(input) = audio.get("input") {
            fields(
                input,
                &[
                    "format",
                    "turn_detection",
                    "noise_reduction",
                    "transcription",
                ],
            )?;
            if !input["noise_reduction"].is_null() || !input["transcription"].is_null() {
                return reject("input noise reduction and transcription require native Realtime");
            }
        }
        if let Some(output) = audio.get("output") {
            fields(output, &["format", "speed"])?;
            if output.get("speed").is_some_and(|s| s.as_f64() != Some(1.0)) {
                return reject("custom audio output speed requires native Realtime");
            }
        }
        self.audio_in = format(&audio["input"]["format"], self.strict_conversion)?;
        self.audio_out = format(&audio["output"]["format"], self.strict_conversion)?;
        let vad = &audio["input"]["turn_detection"];
        self.manual = vad.is_null();
        if !self.manual {
            return reject(
                "cross-protocol conversion requires manual turns; VAD has no lossless mapping",
            );
        }
        let modalities = match session.get("output_modalities") {
            None => json!(["AUDIO"]),
            Some(v) if *v == json!(["audio"]) => json!(["AUDIO"]),
            Some(v) if *v == json!(["text"]) => json!(["TEXT"]),
            _ => return reject("converted realtime requires one text or audio output modality"),
        };
        let mut setup = json!({"model":format!("models/{}",self.model),"generationConfig":{"responseModalities":modalities},"realtimeInputConfig":{"automaticActivityDetection":{"disabled":self.manual}}});
        if let Some(text) = session.get("instructions") {
            if !text.is_string() {
                return reject("instructions must be text");
            }
            setup["systemInstruction"] = json!({"parts":[{"text":text}]});
        }
        if let Some(cap) = session.get("max_output_tokens") {
            if cap.as_u64().is_none_or(|v| v == 0) {
                return reject("converted output cap must be a positive integer");
            }
            setup["generationConfig"]["maxOutputTokens"] = cap.clone();
        }
        let choice = match session.get("tool_choice") {
            None => "auto",
            Some(Value::String(v)) => v.as_str(),
            _ => return reject("tool_choice must be auto or none"),
        };
        if !["auto", "none"].contains(&choice) {
            return reject("forced realtime tool choice has no equivalent");
        }
        if choice != "none"
            && let Some(tools) = session.get("tools")
        {
            let mut declarations = Vec::new();
            for t in tools
                .as_array()
                .ok_or_else(|| Error::Invalid("tools must be an array".into()))?
            {
                if !self.strict_conversion && t["type"] == "mcp" {
                    continue;
                }
                fields(t, &["type", "name", "description", "parameters", "strict"])?;
                if t["type"] != "function" || t.get("strict").is_some_and(|v| v != false) {
                    return reject("only non-strict function tools translate");
                }
                let name = string(t, "name")?;
                let mut d = json!({"name":name});
                if let Some(v) = t.get("description") {
                    d["description"] = v.clone();
                }
                if let Some(v) = t.get("parameters") {
                    d["parametersJsonSchema"] = v.clone();
                }
                declarations.push(d);
            }
            if self.strict && !declarations.is_empty() {
                return reject("funded Gemini Live excludes tool calls");
            }
            if declarations.len() > 64 {
                return Err(Error::Limit("realtime tool declarations"));
            }
            if !declarations.is_empty() {
                setup["tools"] = json!([{"functionDeclarations":declarations}]);
            }
        }
        self.retain(crate::json::to_vec(&session)?.len())?;
        self.source_session = session;
        self.setup = true;
        Ok(json!({"setup":setup}))
    }
    pub(super) fn gemini_setup(&mut self, mut setup: Value) -> Result<Value> {
        if self.setup {
            return reject("Gemini setup is allowed once");
        }
        if !self.strict_conversion
            && let Some(obj) = setup.as_object_mut()
        {
            for key in [
                "inputAudioTranscription",
                "outputAudioTranscription",
                "proactivity",
            ] {
                obj.remove(key);
            }
        }
        fields(
            &setup,
            &[
                "model",
                "generationConfig",
                "systemInstruction",
                "tools",
                "realtimeInputConfig",
            ],
        )?;
        if setup.get("model").is_some_and(|v| {
            v.as_str().map(|s| s.trim_start_matches("models/")) != Some(self.model.as_str())
        }) {
            return reject("realtime model is fixed by route");
        }
        let mut config = setup
            .get("generationConfig")
            .cloned()
            .unwrap_or_else(|| json!({}));
        if !self.strict_conversion
            && let Some(obj) = config.as_object_mut()
        {
            for key in [
                "temperature",
                "topK",
                "topP",
                "seed",
                "presencePenalty",
                "frequencyPenalty",
                "thinkingConfig",
                "speechConfig",
                "enableAffectiveDialog",
            ] {
                obj.remove(key);
            }
            if let Some(modes) = obj.get_mut("responseModalities")
                && (*modes == json!(["AUDIO", "TEXT"]) || *modes == json!(["TEXT", "AUDIO"]))
            {
                *modes = json!(["AUDIO"]);
            }
            if obj
                .get("candidateCount")
                .and_then(Value::as_u64)
                .is_some_and(|n| n > 1)
            {
                obj.remove("candidateCount");
            }
        }
        fields(
            &config,
            &["responseModalities", "maxOutputTokens", "candidateCount"],
        )?;
        if config.get("candidateCount").is_some_and(|v| *v != json!(1)) {
            return reject("multiple candidates cannot translate");
        }
        let modalities = match config.get("responseModalities") {
            None => json!(["audio"]),
            Some(v) if *v == json!(["AUDIO"]) => json!(["audio"]),
            Some(v) if *v == json!(["TEXT"]) => json!(["text"]),
            _ => return reject("converted realtime requires one text or audio output modality"),
        };
        if let Some(input) = setup.get("realtimeInputConfig") {
            fields(input, &["automaticActivityDetection"])?;
            if let Some(a) = input.get("automaticActivityDetection") {
                fields(a, &["disabled"])?;
                if a.get("disabled").is_some_and(|v| !v.is_boolean()) {
                    return reject("invalid activity detection setting");
                }
            }
        }
        self.manual = setup.pointer("/realtimeInputConfig/automaticActivityDetection/disabled")
            == Some(&json!(true));
        if !self.manual {
            return reject(
                "cross-protocol Gemini clients must explicitly disable automatic activity detection",
            );
        }
        let mut session = json!({"type":"realtime","model":self.model,"output_modalities":modalities,"audio":{"input":{"format":{"type":"audio/pcm","rate":24000},"turn_detection":if self.manual{Value::Null}else{json!({"type":"server_vad"})}},"output":{"format":{"type":"audio/pcm","rate":24000}}}});
        if let Some(limit) = self.output_limit {
            session["max_output_tokens"] = json!(limit);
        }
        if let Some(cap) = config.get("maxOutputTokens") {
            if cap.as_u64().is_none_or(|v| v == 0) {
                return reject("maxOutputTokens must be positive");
            }
            session["max_output_tokens"] = json!(
                cap.as_u64()
                    .expect("validated")
                    .min(self.output_limit.unwrap_or(u64::MAX))
            );
        }
        if let Some(instruction) = setup.get("systemInstruction") {
            fields(instruction, &["parts", "role"])?;
            let mut text = Vec::new();
            for part in instruction["parts"]
                .as_array()
                .ok_or_else(|| Error::Invalid("systemInstruction.parts required".into()))?
            {
                fields(part, &["text"])?;
                text.push(string(part, "text")?);
            }
            session["instructions"] = json!(text.join("\n"));
        }
        if let Some(tools) = setup.get("tools") {
            let mut out = Vec::new();
            for group in tools
                .as_array()
                .ok_or_else(|| Error::Invalid("tools must be an array".into()))?
            {
                if !self.strict_conversion
                    && group.get("functionDeclarations").is_none()
                    && ["googleSearch", "codeExecution", "urlContext"]
                        .iter()
                        .any(|k| group.get(*k).is_some())
                {
                    continue;
                }
                fields(group, &["functionDeclarations"])?;
                for f in group["functionDeclarations"]
                    .as_array()
                    .ok_or_else(|| Error::Invalid("functionDeclarations required".into()))?
                {
                    fields(
                        f,
                        &["name", "description", "parameters", "parametersJsonSchema"],
                    )?;
                    if f.get("parameters").is_some() && f.get("parametersJsonSchema").is_some() {
                        return reject("ambiguous tool schema");
                    }
                    let mut tool = json!({"type":"function","name":string(f,"name")?});
                    if let Some(d) = f.get("description") {
                        tool["description"] = d.clone();
                    }
                    if let Some(p) = f.get("parametersJsonSchema") {
                        tool["parameters"] = p.clone();
                    } else if let Some(p) = f.get("parameters") {
                        tool["parameters"] = schema(p.clone(), 0)?;
                    }
                    out.push(tool);
                }
            }
            if out.len() > 64 {
                return Err(Error::Limit("realtime tool declarations"));
            }
            session["tools"] = json!(out);
        }
        self.retain(crate::json::to_vec(&setup)?.len())?;
        self.source_session = setup;
        self.setup = true;
        Ok(json!({"type":"session.update","session":session}))
    }
}
pub(super) fn pcm_mime(value: &str) -> Result<AudioFormat> {
    let rate = value
        .strip_prefix("audio/pcm;rate=")
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|n| [8000, 16000, 24000, 48000].contains(n))
        .ok_or_else(|| {
            Error::Unsupported("audio MIME must specify supported mono PCM16 rate".into())
        })?;
    Ok(AudioFormat::Pcm16(rate))
}
