use super::{Format, Operation, Spec, dashscope_retrieval, image_options};
use crate::{
    Error, Result,
    protocol::{Media, MediaKind, MediaSource},
};
use serde_json::{Value, json};
pub(super) fn unsupported(s: &str) -> Error {
    Error::Unsupported(s.into())
}
pub(super) fn fields(v: &Value, keys: &[&str]) -> Result<()> {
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
pub(super) fn text(v: &Value, key: &str) -> Result<String> {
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
fn edit_request(v: &Value, source: Format, model: &str) -> Result<Value> {
    const LIMIT: usize = 16;
    if source == Format::Openai {
        fields(
            v,
            &[
                "model",
                "prompt",
                "images",
                "n",
                "size",
                "response_format",
                "stream",
                "background",
                "output_format",
                "partial_images",
                "store",
                "quality",
                "moderation",
            ],
        )?;
        image_options::check_defaults(v, true)?;
        if v.get("response_format")
            .is_some_and(|f| !f.is_null() && f != "b64_json")
        {
            return Err(unsupported("image edits require inline results"));
        }
        let config = image_options::to_google(v, model, true)?;
        let images = v["images"]
            .as_array()
            .filter(|a| (1..=LIMIT).contains(&a.len()))
            .ok_or_else(|| Error::Invalid("expected 1..=16 edit images".into()))?;
        let mut parts = Vec::with_capacity(images.len() + 1);
        for image in images {
            fields(image, &["image_url"])?;
            let uri = text(image, "image_url")?;
            let media = Media::url(MediaKind::Image, &uri, "")?;
            if !matches!(media.source, MediaSource::Base64 { .. }) {
                return Err(unsupported(
                    "image edit conversion accepts inline data only",
                ));
            }
            parts.push(crate::protocol::media::encode_gemini(&media)?);
        }
        parts.push(json!({"text":text(v,"prompt")?}));
        return Ok(json!({"contents":[{"role":"user","parts":parts}],"generationConfig":config}));
    }
    fields(v, &["contents", "generationConfig", "model"])?;
    let mut body = image_options::from_google(v, model, Format::Openai, true)?;
    let items = v["contents"]
        .as_array()
        .filter(|a| a.len() == 1)
        .ok_or_else(|| unsupported("expected one image edit turn"))?;
    let item = &items[0];
    fields(item, &["role", "parts"])?;
    if item.get("role").is_some_and(|r| r != "user") {
        return Err(unsupported("expected a user image edit turn"));
    }
    let parts = item["parts"]
        .as_array()
        .filter(|a| (2..=LIMIT + 1).contains(&a.len()))
        .ok_or_else(|| unsupported("expected images and one edit prompt"))?;
    let mut prompt = None;
    let mut images = Vec::with_capacity(parts.len() - 1);
    for part in parts {
        if part.get("text").is_some() {
            fields(part, &["text"])?;
            if prompt.replace(text(part, "text")?).is_some() {
                return Err(unsupported("cannot merge interleaved edit prompts"));
            }
            continue;
        }
        fields(part, &["inlineData"])?;
        let crate::protocol::Content::Media(media) =
            crate::protocol::media::decode_gemini(crate::json::Ref::Compat(part))?
        else {
            return Err(unsupported("expected inline edit image"));
        };
        if media.kind != MediaKind::Image
            || !matches!(
                media.mime_type.as_str(),
                "image/png" | "image/jpeg" | "image/webp"
            )
        {
            return Err(unsupported("OpenAI edit image format"));
        }
        images.push(json!({"image_url":media.data_url()?}));
    }
    body["model"] = json!(model);
    body["images"] = Value::Array(images);
    body["prompt"] = Value::String(prompt.ok_or_else(|| unsupported("edit prompt required"))?);
    Ok(body)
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
    if target.operation == Operation::ImageTask {
        return super::image_task::encode(target.name, v);
    }
    if matches!(target.operation, Operation::WebSearch | Operation::WebFetch) {
        return super::web_tools::encode(target.operation, v);
    }
    if source.format == target.format {
        let mut v = v.clone();
        if target.model_in_body() {
            v["model"] = json!(model);
        }
        return Ok(v);
    }
    let normalized = if source.format == Format::Gemini {
        super::super::google_fields::normalized(crate::json::Ref::Compat(v))?
    } else {
        None
    };
    let v = normalized.as_ref().unwrap_or(v);
    if source.operation == Operation::ImageEdit || target.operation == Operation::ImageEdit {
        return edit_request(v, source.format, model);
    }
    match source.operation {
        Operation::Embeddings if target.format == Format::Dashscope => {
            dashscope_retrieval::embed_request(v, model)
        }
        Operation::Rerank if target.format == Format::Dashscope => {
            dashscope_retrieval::rerank_request(v, model)
        }
        Operation::ImageGenerate => {
            let mut google_options = None;
            if source.format == Format::Openai {
                fields(
                    v,
                    &[
                        "model",
                        "prompt",
                        "n",
                        "size",
                        "response_format",
                        "output_format",
                        "quality",
                        "moderation",
                        "partial_images",
                        "stream",
                        "background",
                        "store",
                    ],
                )?;
                image_options::check_defaults(v, false)?;
                if v.get("response_format")
                    .is_some_and(|f| !f.is_null() && f != "url" && f != "b64_json")
                {
                    return Err(unsupported("invalid image response_format"));
                }
                if v.get("n")
                    .is_some_and(|n| !n.is_null() && n.as_u64().is_none())
                {
                    return Err(Error::Invalid("image n must be integer".into()));
                }
                if target.format != Format::Gemini
                    && (v.get("size").is_some_and(|v| !v.is_null() && v != "auto")
                        || !v["output_format"].is_null()
                        || v.get("background")
                            .is_some_and(|b| !b.is_null() && b != "auto"))
                {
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
                fields(v, &["contents", "generationConfig", "model"])?;
                google_options = Some(image_options::from_google(v, model, target.format, false)?);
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
                    let mut body = google_options.unwrap_or_else(|| json!({}));
                    body["model"] = json!(model);
                    body["prompt"] = json!(prompt);
                    body["n"] = json!(n);
                    if !model.starts_with("gpt-image-") {
                        body["response_format"] = json!("b64_json");
                    }
                    body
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
                    let config = image_options::to_google(v, model, false)?;
                    json!({"contents":[{"role":"user","parts":[{"text":prompt}]}],"generationConfig":config})
                }
                _ => return Err(unsupported("image generation target")),
            })
        }
        Operation::Speech => {
            if v.get("stream").is_some_and(|v| v != false) {
                return Err(unsupported("speech conversion is non-streaming"));
            }
            if source.format == Format::Openai {
                super::speech_options::to_google(v, model)
            } else {
                super::speech_options::from_google(v, model)
            }
        }
        Operation::Embeddings => {
            if source.format == Format::Openai {
                fields(
                    v,
                    &[
                        "model",
                        "input",
                        "encoding_format",
                        "input_type",
                        "dimensions",
                    ],
                )?;
                super::embeddings::encoding(v)?;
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
                if !matches!(
                    input_type.as_str(),
                    "search_document" | "search_query" | "classification" | "clustering"
                ) {
                    return Err(Error::Invalid(
                        "explicit Cohere text input_type required".into(),
                    ));
                }
                if texts.is_empty() || texts.len() > 96 || texts.iter().any(|s| s == "") {
                    return Err(Error::Invalid(
                        "Cohere expects 1 to 96 nonempty texts".into(),
                    ));
                }
                let mut request = json!({"model":model,"texts":texts,"input_type":input_type,"embedding_types":["float"]});
                if let Some(dimensions) = v.get("dimensions").filter(|v| !v.is_null()) {
                    super::embeddings::cohere_dimensions(model, dimensions)?;
                    request["output_dimension"] = dimensions.clone();
                }
                Ok(request)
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
    if source.operation != target.operation && !target.can_convert(source) {
        return Err(unsupported("operation response mismatch"));
    }
    if source.format == target.format {
        return Ok(v.clone());
    }
    match source.operation {
        Operation::Embeddings
            if source.format == Format::Dashscope && target.format == Format::Openai =>
        {
            dashscope_retrieval::embed_response(v, model, request)
        }
        Operation::Rerank
            if source.format == Format::Dashscope && target.format == Format::Cohere =>
        {
            dashscope_retrieval::rerank_response(v, request)
        }
        Operation::ImageGenerate | Operation::ImageEdit => {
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
                                mime_type: match v["output_format"].as_str() {
                                    Some("jpeg") => "image/jpeg",
                                    Some("webp") => "image/webp",
                                    None | Some("png") => "image/png",
                                    _ => return Err(unsupported("non-raster image output")),
                                }
                                .into(),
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
                    if request
                        .get("response_format")
                        .is_some_and(|f| !f.is_null() && f != "url" && f != "b64_json")
                    {
                        return Err(unsupported("invalid image response_format"));
                    }
                    let urls = request["response_format"].as_str() == Some("url");
                    let mut data = Vec::new();
                    for m in &media {
                        if let Some(format) = request["output_format"].as_str()
                            && m.mime_type.strip_prefix("image/") != Some(format)
                        {
                            return Err(Error::Protocol(
                                "image MIME type differs from output_format".into(),
                            ));
                        }
                        data.push(match &m.source{MediaSource::Base64{data} if !urls=>json!({"b64_json":data}),MediaSource::Url{url} if urls=>json!({"url":url}),_=>return Err(unsupported("asset storage/fetch is required to change URL/base64 response format"))});
                    }
                    let mut response = json!({"created":crate::clock::now(),"data":data});
                    if let Some(format) = media[0].mime_type.strip_prefix("image/")
                        && media.iter().all(|m| m.mime_type == media[0].mime_type)
                    {
                        response["output_format"] = json!(format);
                    }
                    Ok(response)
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
                let mut batch = super::embeddings::Batch::new(request, vectors.len())?;
                for (index, vector) in vectors.iter().enumerate() {
                    batch.insert(index, vector)?;
                }
                let mut output = json!({"object":"list","model":model,"usage":{"prompt_tokens":tokens,"total_tokens":tokens}});
                output["data"] = batch.finish()?;
                Ok(output)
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
        if essence.eq_ignore_ascii_case("audio/wav") {
            if parts.len() != 1 {
                return Err(unsupported("expected one complete WAV file"));
            }
            let media = Media {
                kind: MediaKind::Audio,
                mime_type: mime,
                source: MediaSource::Base64 {
                    data: text(a, "data")?,
                },
                filename: None,
                detail: None,
            };
            let file = bytes::Bytes::from(media.bytes(max)?);
            let (samples, rate) = super::speech_ws::read_wav(file.clone())?;
            if rate != 24000 || samples.is_empty() || samples.len() % 2 != 0 {
                return Err(Error::Protocol("expected 24 kHz PCM16 WAV".into()));
            }
            return Ok(if wav { file } else { samples }.to_vec());
        }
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
        if rate != Some(24000) {
            return Err(unsupported("raw OpenAI PCM requires 24 kHz"));
        }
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
