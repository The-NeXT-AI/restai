//! Optional operation controls. Keep the strict codecs responsible for payloads,
//! media encodings, resource references, limits and output framing.
use super::{Format, Operation, Spec, image_options, speech_options};
use serde_json::Value;

pub fn adapt_options(source: Spec, target: Spec, body: &mut Value, model: &str) {
    if source.format == target.format || !source.can_convert(target) {
        return;
    }
    if source.format == Format::Gemini {
        match source.operation {
            Operation::ImageGenerate => image_hints(body, target.format, model),
            Operation::Speech => speech_hints(body, model),
            _ => {}
        }
    }
    let Some(input) = body.as_object_mut() else {
        return;
    };
    for key in ["user", "metadata", "request_id", "trace_id"] {
        input.remove(key);
    }
    match (source.format, source.operation) {
        (Format::Openai, Operation::ImageGenerate | Operation::ImageEdit) => {
            for key in [
                "complexity",
                "reasoning",
                "safety_identifier",
                "store",
                "quality",
                "style",
                "output_compression",
                "input_fidelity",
                "seed",
            ] {
                input.remove(key);
            }
            if !input.get("stream").is_some_and(|s| s == true) {
                input.remove("partial_images");
            }
            if target.format != Format::Gemini
                || model.rsplit('/').next() != Some("gemini-nano-banana-3")
                || (input.get("background").is_some_and(|b| b == "opaque")
                    && input.get("output_format").is_some_and(|f| f == "png"))
            {
                input.remove("background");
            }
            // Inline OpenAI results identify the actual format. Only retain
            // an encoding preference the destination can explicitly request.
            if input.get("output_format").is_some_and(|format| {
                format == "webp"
                    || (target.format == Format::Imagen && (format == "png" || format == "jpeg"))
            }) {
                input.remove("output_format");
            }
            // Both image converters request inline bytes. There is no asset store.
            if input.get("response_format").is_some_and(|f| f == "url") {
                input.insert("response_format".into(), "b64_json".into());
            }
            image_count(input, "n", target.format);
            if input
                .get("size")
                .and_then(Value::as_str)
                .is_some_and(|size| {
                    size != "auto"
                        && size.split_once('x').is_some_and(|(w, h)| {
                            [w, h].iter().all(|s| s.parse::<u32>().is_ok_and(|n| n > 0))
                        })
                        && (target.format != Format::Gemini
                            || !image_options::supports_size(model, size))
                })
            {
                input.remove("size");
            }
        }
        (Format::Imagen, Operation::ImageGenerate) => {
            if let Some(p) = input.get_mut("parameters").and_then(Value::as_object_mut) {
                for key in [
                    "seed",
                    "enhancePrompt",
                    "language",
                    "aspectRatio",
                    "sampleImageSize",
                    "includeRaiReason",
                    "includeSafetyAttributes",
                ] {
                    p.remove(key);
                }
                image_count(p, "sampleCount", target.format);
            }
        }
        (Format::Openai, Operation::Speech) => {
            input
                .entry("response_format")
                .or_insert_with(|| "wav".into());
            if input
                .get("speed")
                .and_then(Value::as_f64)
                .is_some_and(|n| n > 0.0)
            {
                input.remove("speed");
            }
            if !speech_options::supports_style(model)
                && input.get("instructions").is_some_and(Value::is_string)
            {
                input.remove("instructions");
            }
        }
        (Format::Gemini, Operation::Speech | Operation::ImageGenerate) => {
            input.remove("labels");
            input.remove("serviceTier");
            if input.get("store").is_some_and(Value::is_boolean) {
                input.remove("store");
            }
            if input.get("stream") == Some(&Value::Bool(false)) {
                input.remove("stream");
            }
            if let Some(parts) = input.get_mut("contents").and_then(Value::as_array_mut) {
                for part in parts
                    .iter_mut()
                    .filter_map(|c| c.get_mut("parts")?.as_array_mut())
                    .flatten()
                    .filter_map(Value::as_object_mut)
                {
                    for key in [
                        "partMetadata",
                        "mediaResolution",
                        "thoughtSignature",
                        "displayName",
                    ] {
                        part.remove(key);
                    }
                    if let Some(data) = part.get_mut("inlineData").and_then(Value::as_object_mut) {
                        data.remove("displayName");
                    }
                }
            }
            if let Some(g) = input
                .get_mut("generationConfig")
                .and_then(Value::as_object_mut)
            {
                for key in [
                    "temperature",
                    "topP",
                    "topK",
                    "seed",
                    "thinkingConfig",
                    "mediaResolution",
                    "responseLogprobs",
                    "logprobs",
                ] {
                    g.remove(key);
                }
                if g.get("candidateCount")
                    .and_then(Value::as_u64)
                    .is_some_and(|n| n > 0)
                {
                    g.remove("candidateCount");
                }
            }
        }
        (Format::Cohere, Operation::Rerank) => {
            if let Some(documents) = ranked_texts(input) {
                input.insert("documents".into(), Value::Array(documents));
                input.remove("rank_fields");
            }
            input.remove("priority");
            input.remove("relevant_spans");
        }
        (Format::Openai, Operation::Embeddings) if target.format == Format::Cohere => {
            // The gateway has already applied any configured route default.
            input
                .entry("input_type")
                .or_insert_with(|| "search_document".into());
        }
        (Format::Openai, Operation::Embeddings) if target.format == Format::Dashscope => {
            input.remove("input_type");
        }
        _ => {}
    }
}

fn image_count(input: &mut serde_json::Map<String, Value>, field: &str, target: Format) {
    let max = if target == Format::Gemini { 1u64 } else { 8 };
    if input
        .get(field)
        .and_then(Value::as_u64)
        .is_some_and(|n| n > max)
    {
        input.insert(field.to_owned(), max.into());
    }
}

fn image_hints(body: &mut Value, target: Format, model: &str) {
    let gpt = target == Format::Openai && model.starts_with("gpt-image-");
    if let Some(config) = body
        .get_mut("generationConfig")
        .and_then(Value::as_object_mut)
    {
        if config
            .get("responseFormat")
            .is_some_and(|f| f["image"].is_object())
        {
            config.remove("responseModalities");
            config.remove("imageConfig");
        } else if config.get("imageConfig").is_some_and(Value::is_object) {
            config
                .entry("responseModalities")
                .or_insert_with(|| serde_json::json!(["IMAGE"]));
        }
    }
    for (path, modern) in [
        ("/generationConfig/imageConfig", false),
        ("/generationConfig/responseFormat/image", true),
    ] {
        let Some(config) = body.pointer(path) else {
            continue;
        };
        let exact = gpt && image_options::dimensions(body, config, modern, model).is_ok();
        if let Some(obj) = body.pointer_mut(path).and_then(Value::as_object_mut) {
            if !exact {
                obj.remove("aspectRatio");
                obj.remove("imageSize");
            }
            if !gpt
                || (!model.starts_with("gpt-image-2.6-")
                    && obj.get("background").is_some_and(|v| v == "TRANSPARENT"))
            {
                obj.remove("background");
            }
        }
    }
}

fn speech_hints(body: &mut Value, model: &str) {
    if let Some(parts) = body
        .pointer_mut("/contents/0/parts")
        .and_then(Value::as_array_mut)
    {
        let can_style = parts.len() == 1 && !matches!(model, "tts-1" | "tts-1-hd");
        for part in parts.iter_mut().filter_map(Value::as_object_mut) {
            for key in ["speechMetadata", "speech_metadata"] {
                if let Some(style) = part.get(key).and_then(|m| m["style"].as_str())
                    && (!can_style || style.is_empty() || style.chars().count() > 4096)
                {
                    part.remove(key);
                }
            }
        }
    }
}

// Only explicitly selected strings become upstream text. No fallback to
// unrelated object fields, and no duplication of a field in the prompt.
fn ranked_texts(input: &serde_json::Map<String, Value>) -> Option<Vec<Value>> {
    let fields = input.get("rank_fields")?.as_array()?;
    if fields.is_empty() || fields.len() > 64 {
        return None;
    }
    let mut names = Vec::with_capacity(fields.len());
    for field in fields {
        let name = field.as_str().filter(|s| !s.is_empty())?;
        if !names.contains(&name) {
            names.push(name);
        }
    }
    input
        .get("documents")?
        .as_array()?
        .iter()
        .map(|document| {
            if document.is_string() {
                return Some(document.clone());
            }
            let mut selected = Vec::new();
            for name in &names {
                if let Some(field) = document.get(*name).filter(|v| !v.is_null()) {
                    selected.push(field.as_str()?);
                }
            }
            (!selected.is_empty()).then(|| Value::String(selected.join("\n")))
        })
        .collect()
}
