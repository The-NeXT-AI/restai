use super::{Format, Operation, Spec, dashscope_retrieval};
use crate::{
    Error, Result,
    protocol::{Media, MediaKind, MediaSource},
};
use serde_json::{Value, json};
fn unsupported(s: &str) -> Error {
    Error::Unsupported(s.into())
}
fn fields(v: &Value, keys: &[&str]) -> Result<()> {
    let object = v
        .as_object()
        .ok_or_else(|| Error::Invalid("operation JSON must be object".into()))?;
    for k in object.keys() {
        if !keys.contains(&k.as_str()) {
            return Err(unsupported(&format!(
                "operation parameter {k} has no cross-provider mapping"
            )));
        }
    }
    Ok(())
}
fn text(v: &Value, key: &str) -> Result<String> {
    v[key]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| Error::Invalid(format!("missing/string {key}")))
}
fn prompt(v: &Value, format: Format) -> Result<String> {
    match format {
        Format::Openai => text(v, "prompt"),
        Format::Imagen => text(
            v.get("instances")
                .and_then(|v| v.get(0))
                .ok_or_else(|| Error::Invalid("Imagen instances".into()))?,
            "prompt",
        ),
        Format::Gemini => {
            let items = v["contents"]
                .as_array()
                .ok_or_else(|| Error::Invalid("Gemini contents".into()))?;
            let mut out = String::new();
            if items.len() != 1 {
                return Err(unsupported(
                    "cross-provider media requires one prompt message",
                ));
            }
            for item in items {
                fields(item, &["role", "parts"])?;
                if item.get("role").is_some_and(|r| r != "user") {
                    return Err(unsupported("media prompt role must be user"));
                }
                for part in item["parts"]
                    .as_array()
                    .ok_or_else(|| Error::Invalid("Gemini parts".into()))?
                {
                    fields(part, &["text"])?;
                    out.push_str(&text(part, "text")?);
                }
            }
            Ok(out)
        }
        _ => Err(unsupported("operation prompt format")),
    }
}
pub fn convert_json_request(source: Spec, target: Spec, v: &Value, model: &str) -> Result<Value> {
    if !v.is_object() {
        return Err(Error::Invalid(
            "operation JSON request must be object".into(),
        ));
    }
    if !source.can_convert(target) {
        return Err(unsupported(
            "endpoint operations are not semantically interchangeable",
        ));
    }
    if source.format == target.format {
        let mut v = v.clone();
        if target.model_in_body() {
            v["model"] = json!(model);
        }
        return Ok(v);
    }
    match source.operation {
        Operation::Embeddings if target.format == Format::Dashscope => {
            dashscope_retrieval::embed_request(v, model)
        }
        Operation::Rerank if target.format == Format::Dashscope => {
            dashscope_retrieval::rerank_request(v, model)
        }
        Operation::ImageGenerate => {
            if source.format == Format::Openai {
                fields(v, &["model", "prompt", "n", "size", "response_format"])?;
                if !matches!(v["response_format"].as_str(), Some("url" | "b64_json")) {
                    return Err(unsupported(
                        "cross-provider images require explicit response_format",
                    ));
                }
                if v.get("n").is_some_and(|n| n.as_u64().is_none()) {
                    return Err(Error::Invalid("image n must be integer".into()));
                }
                if v.get("size").is_some_and(|v| v != "auto") {
                    return Err(unsupported("image size has no exact cross-model mapping"));
                }
            } else if source.format == Format::Imagen {
                fields(v, &["instances", "parameters"])?;
                if let Some(p) = v.get("parameters") {
                    fields(p, &["sampleCount"])?;
                    if p.get("sampleCount").is_some_and(|n| n.as_u64().is_none()) {
                        return Err(Error::Invalid("sampleCount must be integer".into()));
                    }
                }
                let instances = v["instances"]
                    .as_array()
                    .ok_or_else(|| Error::Invalid("Imagen instances must be array".into()))?;
                if instances.len() != 1 {
                    return Err(unsupported(
                        "cross-provider Imagen requires exactly one instance",
                    ));
                }
                fields(&instances[0], &["prompt"])?;
            } else {
                fields(v, &["contents", "generationConfig"])?;
                if v.get("generationConfig").is_some() {
                    fields(&v["generationConfig"], &["responseModalities"])?;
                }
                let modalities = v["generationConfig"]["responseModalities"]
                    .as_array()
                    .ok_or_else(|| {
                        unsupported("Gemini image conversion requires explicit responseModalities")
                    })?;
                if !modalities.iter().any(|m| m == "IMAGE")
                    || modalities.iter().any(|m| m != "IMAGE" && m != "TEXT")
                {
                    return Err(unsupported(
                        "Gemini image response modalities have no exact image mapping",
                    ));
                }
            }
            let prompt = prompt(v, source.format)?;
            let n = if source.format == Format::Imagen {
                v["parameters"]["sampleCount"].as_u64().unwrap_or(1)
            } else {
                v["n"].as_u64().unwrap_or(1)
            };
            if !(1..=8).contains(&n) {
                return Err(Error::Invalid("image count must be 1..=8".into()));
            }
            Ok(match target.format {
                Format::Openai => {
                    json!({"model":model,"prompt":prompt,"n":n,"response_format":"b64_json"})
                }
                Format::Imagen => {
                    json!({"instances":[{"prompt":prompt}],"parameters":{"sampleCount":n}})
                }
                Format::Gemini => {
                    if n != 1 {
                        return Err(unsupported(
                            "Gemini image generation does not have an equivalent n",
                        ));
                    }
                    json!({"contents":[{"role":"user","parts":[{"text":prompt}]}],"generationConfig":{"responseModalities":["TEXT","IMAGE"]}})
                }
                _ => return Err(unsupported("image generation target")),
            })
        }
        Operation::Speech => {
            if v.get("stream").is_some_and(|v| v != false) {
                return Err(unsupported("speech conversion is non-streaming"));
            }
            // Construct the target request solely from mapped fields. Optional
            // controls without an equivalent are ignored, not forwarded.
            let (input, voice) = if source.format == Format::Openai {
                if v.get("speed")
                    .is_some_and(|v| v.as_f64().is_none_or(|n| !n.is_finite() || n <= 0.0))
                {
                    return Err(Error::Invalid(
                        "speech speed must be a positive number".into(),
                    ));
                }
                let format = v["response_format"].as_str().unwrap_or("mp3");
                if !matches!(format, "pcm" | "wav") {
                    return Err(unsupported(
                        "Gemini speech conversion supports pcm/wav, not implicit audio transcoding",
                    ));
                }
                (text(v, "input")?, text(v, "voice")?)
            } else {
                let config = &v["generationConfig"];
                if config["responseModalities"] != json!(["AUDIO"]) {
                    return Err(unsupported("speech conversion requires AUDIO only"));
                }
                (
                    prompt(v, Format::Gemini)?,
                    text(
                        &config["speechConfig"]["voiceConfig"]["prebuiltVoiceConfig"],
                        "voiceName",
                    )?,
                )
            };
            Ok(if target.format == Format::Gemini {
                json!({"contents":[{"role":"user","parts":[{"text":input}]}],"generationConfig":{"responseModalities":["AUDIO"],"speechConfig":{"voiceConfig":{"prebuiltVoiceConfig":{"voiceName":voice}}}}})
            } else {
                json!({"model":model,"input":input,"voice":voice,"response_format":"pcm"})
            })
        }
        Operation::Embeddings => {
            if source.format == Format::Openai {
                fields(v, &["model", "input", "encoding_format", "input_type"])?;
                if v.get("encoding_format").is_some_and(|v| v != "float") {
                    return Err(unsupported("cross-provider embedding encoding"));
                }
                let input = &v["input"];
                let texts = if input.is_string() {
                    vec![input.clone()]
                } else {
                    input
                        .as_array()
                        .ok_or_else(|| Error::Invalid("embedding input".into()))?
                        .clone()
                };
                if !texts.iter().all(Value::is_string) {
                    return Err(unsupported(
                        "tokenized embedding input needs model tokenizer mapping",
                    ));
                }
                let input_type = text(v, "input_type")?;
                if input_type.is_empty() || input_type.len() > 128 {
                    return Err(Error::Invalid(
                        "explicit embedding input_type required".into(),
                    ));
                }
                Ok(
                    json!({"model":model,"texts":texts,"input_type":input_type,"embedding_types":["float"]}),
                )
            } else {
                fields(v, &["model", "texts", "input_type", "embedding_types"])?;
                Err(unsupported(
                    "Cohere task-specific embeddings have no exact OpenAI input_type equivalent",
                ))
            }
        }
        _ => Err(unsupported("no cross-provider operation converter")),
    }
}
pub fn convert_json_response(
    source: Spec,
    target: Spec,
    v: &Value,
    request: &Value,
    model: &str,
) -> Result<Value> {
    if source.operation != target.operation {
        return Err(unsupported("operation response mismatch"));
    }
    if source.format == target.format {
        return Ok(v.clone());
    }
    match source.operation {
        Operation::Embeddings
            if source.format == Format::Dashscope && target.format == Format::Openai =>
        {
            dashscope_retrieval::embed_response(v, model)
        }
        Operation::Rerank
            if source.format == Format::Dashscope && target.format == Format::Cohere =>
        {
            dashscope_retrieval::rerank_response(v, request)
        }
        Operation::ImageGenerate => {
            let mut media = Vec::new();
            match source.format {
                Format::Openai => {
                    for image in v["data"]
                        .as_array()
                        .ok_or_else(|| Error::Protocol("image data must be array".into()))?
                    {
                        media.push(if let Some(data) = image["b64_json"].as_str() {
                            Media {
                                kind: MediaKind::Image,
                                mime_type: "image/png".into(),
                                source: MediaSource::Base64 { data: data.into() },
                                filename: None,
                                detail: None,
                            }
                        } else {
                            Media::url(
                                MediaKind::Image,
                                image["url"].as_str().ok_or_else(|| {
                                    Error::Protocol("missing generated image".into())
                                })?,
                                "",
                            )?
                        });
                    }
                }
                Format::Imagen => {
                    for image in v["predictions"]
                        .as_array()
                        .ok_or_else(|| Error::Protocol("Imagen predictions".into()))?
                    {
                        media.push(Media {
                            kind: MediaKind::Image,
                            mime_type: image["mimeType"].as_str().unwrap_or("image/png").into(),
                            source: MediaSource::Base64 {
                                data: text(image, "bytesBase64Encoded")?,
                            },
                            filename: None,
                            detail: None,
                        });
                    }
                }
                Format::Gemini => {
                    for candidate in v["candidates"]
                        .as_array()
                        .ok_or_else(|| Error::Protocol("Gemini image candidates".into()))?
                    {
                        for part in candidate["content"]["parts"]
                            .as_array()
                            .ok_or_else(|| Error::Protocol("Gemini image parts".into()))?
                        {
                            if part.get("inlineData").is_some() {
                                let crate::protocol::Content::Media(m) =
                                    crate::protocol::media::decode_gemini(
                                        crate::json::Ref::Compat(part),
                                    )?
                                else {
                                    unreachable!()
                                };
                                if m.kind != MediaKind::Image {
                                    return Err(unsupported("non-image generated asset"));
                                }
                                media.push(m);
                            } else if part.get("text").is_none() {
                                return Err(unsupported("unmapped Gemini image response part"));
                            }
                        }
                    }
                }
                _ => return Err(unsupported("image source format")),
            }
            if media.is_empty() {
                return Err(Error::Protocol("no generated image".into()));
            }
            for m in &media {
                m.validate()?;
            }
            let metadata = image_metadata(v, source.format);
            let mut output = match target.format {
                Format::Openai => {
                    if !matches!(
                        request["response_format"].as_str(),
                        Some("url" | "b64_json")
                    ) {
                        return Err(unsupported(
                            "cross-provider images require explicit response_format",
                        ));
                    }
                    let urls = request["response_format"].as_str() == Some("url");
                    let mut data = Vec::new();
                    for m in &media {
                        data.push(match &m.source{MediaSource::Base64{data} if !urls=>json!({"b64_json":data}),MediaSource::Url{url} if urls=>json!({"url":url}),_=>return Err(unsupported("asset storage/fetch is required to change URL/base64 response format"))});
                    }
                    Ok(json!({"created":crate::clock::now(),"data":data}))
                }
                Format::Gemini => {
                    let parts = media
                        .iter()
                        .map(crate::protocol::media::encode_gemini)
                        .collect::<Result<Vec<_>>>()?;
                    Ok(
                        json!({"candidates":[{"content":{"role":"model","parts":parts},"finishReason":"STOP"}]}),
                    )
                }
                Format::Imagen => {
                    let mut predictions = Vec::new();
                    for m in media {
                        let MediaSource::Base64 { data } = m.source else {
                            return Err(unsupported("Imagen result requires inline asset"));
                        };
                        predictions.push(json!({"mimeType":m.mime_type,"bytesBase64Encoded":data}));
                    }
                    Ok(json!({"predictions":predictions}))
                }
                _ => Err(unsupported("image target format")),
            }?;
            output["restai"] = json!({"source_protocol":source.name,"provider_metadata":metadata});
            Ok(output)
        }
        Operation::Embeddings => {
            if source.format == Format::Cohere {
                let vectors = v["embeddings"]["float"]
                    .as_array()
                    .or_else(|| v["embeddings"].as_array())
                    .ok_or_else(|| Error::Protocol("Cohere embeddings".into()))?;
                let mut usage = crate::billing::BillingRecord::default();
                usage.observe_ref(source.name, crate::json::Ref::Compat(v))?;
                let tokens = usage.input_tokens.ok_or_else(|| {
                    Error::Protocol("Cohere billed text embedding token usage missing".into())
                })?;
                Ok(
                    json!({"object":"list","model":model,"data":vectors.iter().enumerate().map(|(i,e)|json!({"object":"embedding","index":i,"embedding":e})).collect::<Vec<_>>(),"usage":{"prompt_tokens":tokens,"total_tokens":tokens}}),
                )
            } else {
                let data = v["data"]
                    .as_array()
                    .ok_or_else(|| Error::Protocol("OpenAI embedding data".into()))?;
                let mut items = data.iter().collect::<Vec<_>>();
                items.sort_by_key(|v| v["index"].as_u64());
                let vectors = items
                    .iter()
                    .map(|v| v["embedding"].clone())
                    .collect::<Vec<_>>();
                Ok(
                    json!({"embeddings":{"float":vectors},"meta":{"billed_units":{"input_tokens":v["usage"]["prompt_tokens"]}}}),
                )
            }
        }
        _ => Err(unsupported(
            "operation response requires binary/native handling",
        )),
    }
}
pub fn speech_bytes(v: &Value, max: usize, wav: bool) -> Result<Vec<u8>> {
    if v["candidates"].as_array().is_none_or(|c| c.len() != 1) {
        return Err(unsupported(
            "speech conversion requires exactly one candidate",
        ));
    }
    let parts = v["candidates"][0]["content"]["parts"]
        .as_array()
        .ok_or_else(|| Error::Protocol("Gemini speech parts".into()))?;
    let mut pcm = Vec::new();
    let mut rate = None;
    for part in parts {
        let a = &part["inlineData"];
        if a.is_null() {
            return Err(unsupported("non-audio speech part"));
        }
        let mime = text(a, "mimeType")?;
        let essence = mime.split(';').next().unwrap_or("");
        if !(essence.eq_ignore_ascii_case("audio/l16") || essence.eq_ignore_ascii_case("audio/pcm"))
        {
            return Err(unsupported("speech source is not declared PCM16"));
        }
        for parameter in mime.split(';').skip(1).map(str::trim) {
            if let Some(channels) = parameter.strip_prefix("channels=")
                && channels != "1"
            {
                return Err(unsupported("speech conversion requires mono PCM"));
            }
            if let Some(codec) = parameter.strip_prefix("codec=")
                && codec != "pcm"
            {
                return Err(unsupported("speech codec is not PCM"));
            }
        }
        let sample_rate = mime
            .split(';')
            .find_map(|p| p.trim().strip_prefix("rate="))
            .and_then(|n| n.parse::<u32>().ok())
            .ok_or_else(|| Error::Protocol("PCM sample rate missing".into()))?;
        if !(8000..=192000).contains(&sample_rate) || rate.is_some_and(|r| r != sample_rate) {
            return Err(unsupported("inconsistent speech sample rate"));
        }
        rate = Some(sample_rate);
        let m = Media {
            kind: MediaKind::Audio,
            mime_type: mime,
            source: MediaSource::Base64 {
                data: text(a, "data")?,
            },
            filename: None,
            detail: None,
        };
        let bytes = m.bytes(max.saturating_sub(pcm.len()))?;
        pcm.extend_from_slice(&bytes);
    }
    if pcm.is_empty() || pcm.len() % 2 != 0 {
        return Err(Error::Protocol("unaligned PCM16 bytes".into()));
    }
    if !wav {
        return Ok(pcm);
    }
    let n = u32::try_from(pcm.len()).map_err(|_| Error::Limit("WAV data"))?;
    let len = n.checked_add(36).ok_or(Error::Limit("WAV data"))?;
    if pcm.len().saturating_add(44) > max {
        return Err(Error::Limit("WAV body"));
    }
    let rate = rate.ok_or_else(|| Error::Protocol("empty PCM response".into()))?;
    let mut out = Vec::with_capacity(pcm.len() + 44);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&n.to_le_bytes());
    out.extend_from_slice(&pcm);
    Ok(out)
}

// Keep accompanying text, safety, usage and provider fields without duplicating
// base64 payloads in the compatibility extension.
fn image_metadata(v: &Value, format: Format) -> Value {
    let object_without = |v: &Value, skip: &[&str]| -> Value {
        Value::Object(
            v.as_object()
                .into_iter()
                .flat_map(|o| o.iter())
                .filter(|(k, _)| !skip.contains(&k.as_str()))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        )
    };
    match format {
        Format::Gemini => {
            let mut out = object_without(v, &["candidates"]);
            if let Some(candidates) = v["candidates"].as_array() {
                out["candidates"] = Value::Array(
                    candidates
                        .iter()
                        .map(|c| {
                            let mut c_out = object_without(c, &["content"]);
                            let mut content = object_without(&c["content"], &["parts"]);
                            content["parts"] = Value::Array(
                                c["content"]["parts"]
                                    .as_array()
                                    .into_iter()
                                    .flatten()
                                    .map(|p| object_without(p, &["inlineData", "fileData"]))
                                    .collect(),
                            );
                            c_out["content"] = content;
                            c_out
                        })
                        .collect(),
                );
            }
            out
        }
        Format::Openai | Format::Imagen => {
            let key = if format == Format::Openai {
                "data"
            } else {
                "predictions"
            };
            let mut out = object_without(v, &[key]);
            out[key] = Value::Array(
                v[key]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|p| object_without(p, &["b64_json", "url", "bytesBase64Encoded"]))
                    .collect(),
            );
            out
        }
        _ => Value::Null,
    }
}
