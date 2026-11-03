//! Closed provider profiles. Missing evidence never becomes a zero usage record.
use super::*;
use crate::kernel::billing::metering::{Measurement, quantity};
use serde_json::{Map, Value};

pub(super) fn validate_profile(m: &Model) -> Result<()> {
    let p = m.metered_plan.as_ref().ok_or_else(unavailable)?;
    let (kinds, meters): (&[&str], &[&str]) = match m.metering_profile.as_deref() {
        Some("text-tokens-v1") => (
            &["text", "other"],
            &[
                "text.input.uncached_tokens",
                "text.input.cache_read_tokens",
                "text.input.cache_write_tokens",
                "text.output.tokens",
            ],
        ),
        Some("image-pixels-v1") => (&["image"], &["image.output.pixels"]),
        Some("modality-tokens-v1" | "realtime-tokens-v1") => (
            &["text", "audio", "image", "other"],
            &[
                "text.input.uncached_tokens",
                "text.input.cache_read_tokens",
                "text.output.tokens",
                "audio.input.uncached_tokens",
                "audio.input.cache_read_tokens",
                "audio.output.tokens",
                "image.input.uncached_tokens",
                "image.input.cache_read_tokens",
                "image.output.tokens",
                "video.input.uncached_tokens",
                "video.input.cache_read_tokens",
                "video.output.tokens",
            ],
        ),
        Some("veo-duration-v1") => (&["video"], &["video.output.duration"]),
        Some("image-count-v1") => (&["image"], &["image.output.count"]),
        Some("tts-characters-v1" | "tts-characters-ws-v1") => {
            (&["tts"], &["text.input.characters"])
        }
        Some("asr-duration-v1" | "asr-duration-ws-v1") => (&["asr"], &["audio.input.duration"]),
        Some("video-duration-v1") => (&["video"], &["video.output.duration"]),
        _ => return Err(unavailable()),
    };
    if !kinds.contains(&m.kind.as_str())
        || p.components.len() != meters.len()
        || p.components.iter().any(|c| {
            !meters.contains(&c.meter.as_str())
                || quantity(&c.maximum).is_err()
                || quantity(&c.maximum).unwrap_or(u128::MAX) > u64::MAX as u128
        })
        || p.token_bound()? > 100_000_000
    {
        return Err(unavailable());
    }
    let profile = m.metering_profile.as_deref().ok_or_else(unavailable)?;
    for c in &p.components {
        if matches!(profile, "modality-tokens-v1" | "realtime-tokens-v1" | "tts-characters-ws-v1" | "asr-duration-ws-v1")
            && (c.scope != "request" || c.max_assets != 1)
        {
            return Err(unavailable());
        }
        if matches!(profile, "video-duration-v1" | "veo-duration-v1") && c.max_assets != 1 {
            return Err(unavailable());
        }
        if profile == "asr-duration-ws-v1" && quantity(&c.maximum)? % 1000 != 0 {
            return Err(unavailable());
        }
        for rate in &c.rates {
            let allowed: &[&str] = match profile {
                "text-tokens-v1" => &[
                    "width",
                    "height",
                    "resolution",
                    "quality",
                    "mode",
                    "audio",
                    "ttlSeconds",
                ],
                "image-pixels-v1" => &["width", "height", "resolution"],
                "video-duration-v1" => &["resolution"],
                "veo-duration-v1" => &["width", "height", "resolution", "audio"],
                _ => &[],
            };
            if rate.when.keys().any(|k| !allowed.contains(&k.as_str())) {
                return Err(unavailable());
            }
        }
    }
    if profile == "realtime-tokens-v1" && m.kind == "image" {
        return Err(unavailable());
    }
    Ok(())
}
pub(super) fn operation_compatible(m: &Model, protocol: &str) -> Result<()> {
    let ok = match m.metering_profile.as_deref() {
        Some("text-tokens-v1") => matches!(protocol, "openai-embeddings" | "cohere-embeddings"),
        Some("image-pixels-v1" | "image-count-v1") => matches!(
            protocol,
            "openai-images" | "openai-image-edits" | "imagen-images" | "gemini-images"
        ),
        Some("tts-characters-ws-v1") => protocol == "dashscope-tts-ws",
        Some("asr-duration-ws-v1") => protocol == "dashscope-asr-ws",
        Some("tts-characters-v1") => matches!(protocol, "openai-speech" | "gemini-speech"),
        Some("asr-duration-v1") => {
            matches!(protocol, "openai-transcriptions" | "openai-translations")
        }
        Some("modality-tokens-v1") => matches!(
            protocol,
            "openai-images" | "openai-image-edits" | "gemini-images" | "gemini-speech"
        ),
        Some("veo-duration-v1") => protocol == "veo-videos",
        Some("video-duration-v1") => protocol == "openai-videos",
        _ => false,
    };
    if ok { Ok(()) } else { Err(denied()) }
}
fn measurement(
    meter: &str,
    q: u64,
    asset: &str,
    d: Map<String, Value>,
    source: &str,
) -> Measurement {
    Measurement {
        meter: meter.into(),
        unit: crate::kernel::billing::metering::unit(meter)
            .unwrap_or("")
            .into(),
        quantity: Some(q.to_string()),
        asset: asset.into(),
        dimensions: d,
        source: source.into(),
        evidence: "provider:final-usage".into(),
    }
}
pub(super) fn text_measurements(r: &BillingRecord) -> Result<Option<Vec<Measurement>>> {
    let (Some(input), Some(output)) = (r.input_tokens, r.output_tokens) else {
        return Ok(None);
    };
    let read = r.cached_input_tokens.unwrap_or(0);
    let write = r.cache_creation_input_tokens.unwrap_or(0);
    let ttls = r.cache_write_ttls.as_deref().unwrap_or_default();
    let ttl_sum = ttls
        .iter()
        .try_fold(0u64, |s, w| s.checked_add(w.tokens).ok_or_else(unavailable))?;
    let uncached = input
        .checked_sub(read)
        .and_then(|n| n.checked_sub(write))
        .and_then(|n| n.checked_sub(ttl_sum))
        .ok_or_else(unavailable)?;
    let mut values = vec![
        measurement(
            "text.input.uncached_tokens",
            uncached,
            "request",
            Map::new(),
            "provider",
        ),
        measurement(
            "text.input.cache_read_tokens",
            read,
            "request",
            Map::new(),
            "provider",
        ),
        measurement(
            "text.output.tokens",
            output,
            "request",
            Map::new(),
            "provider",
        ),
    ];
    if write > 0 || ttls.is_empty() {
        values.push(measurement(
            "text.input.cache_write_tokens",
            write,
            "default",
            Map::new(),
            "provider",
        ));
    }
    for w in ttls {
        values.push(measurement(
            "text.input.cache_write_tokens",
            w.tokens,
            &format!("ttl-{}", w.ttl_seconds),
            [("ttlSeconds".into(), Value::from(w.ttl_seconds))]
                .into_iter()
                .collect(),
            "provider",
        ));
    }
    Ok(Some(values))
}
fn milliseconds(v: &Value) -> Option<u64> {
    let s = if let Some(s) = v.as_str() {
        s.to_owned()
    } else {
        v.as_number()?.to_string()
    };
    let (whole, fraction) = s.split_once('.').unwrap_or((&s, ""));
    if whole.is_empty()
        || !whole.bytes().all(|c| c.is_ascii_digit())
        || !fraction.bytes().all(|c| c.is_ascii_digit())
        || fraction.len() > 9
    {
        return None;
    }
    let mut ms = whole.parse::<u64>().ok()?.checked_mul(1000)?;
    if !fraction.is_empty() {
        let denom = 10u64.checked_pow(fraction.len() as u32)?;
        ms = ms.checked_add(
            fraction
                .parse::<u64>()
                .ok()?
                .checked_mul(1000)?
                .div_ceil(denom),
        )?;
    }
    Some(ms)
}
pub(super) fn validate_input(m: &Model, protocol: &str, bytes: &[u8], ct: &str) -> Result<()> {
    let p = m.metered_plan.as_ref().ok_or_else(unavailable)?;
    let cap = p
        .components
        .first()
        .ok_or_else(unavailable)?
        .maximum
        .parse::<u64>()
        .map_err(|_| unavailable())?;
    if matches!(
        m.metering_profile.as_deref(),
        Some("text-tokens-v1" | "modality-tokens-v1")
    ) {
        return Ok(());
    }
    if matches!(protocol, "openai-transcriptions" | "openai-translations") {
        use crate::protocol::operations::{multipart as form, speech_ws::read_wav};
        let parts = form::parse(bytes, form::boundary(ct)?)?;
        let files: Vec<_> = parts.iter().filter(|p| p.name == "file").collect();
        if files.len() != 1 {
            return Err(denied());
        }
        let (pcm, rate) = read_wav(bytes::Bytes::copy_from_slice(&bytes[files[0].data.clone()]))?;
        let duration = (pcm.len() as u64 / 2)
            .checked_mul(1000)
            .ok_or_else(unavailable)?
            .div_ceil(u64::from(rate));
        if duration > cap {
            return Err(denied());
        }
        return Ok(());
    }
    let multipart = ct.split(';').next().unwrap_or("").trim() == "multipart/form-data";
    let count = if multipart && protocol == "openai-image-edits" {
        use crate::protocol::operations::multipart as form;
        let parts = form::parse(bytes, form::boundary(ct)?)?;
        let counts: Vec<_> = parts.iter().filter(|p| p.name == "n").collect();
        if counts.len() > 1 {
            return Err(denied());
        }
        counts
            .first()
            .map(|p| {
                std::str::from_utf8(&bytes[p.data.clone()])
                    .ok()
                    .and_then(|s| s.parse::<u64>().ok())
                    .ok_or_else(denied)
            })
            .transpose()?
            .unwrap_or(1)
    } else {
        let v: Value = crate::json::from_slice(bytes)?;
        if protocol == "veo-videos" {
            let duration = v
                .pointer("/parameters/durationSeconds")
                .and_then(Value::as_u64)
                .and_then(|n| n.checked_mul(1000))
                .ok_or_else(denied)?;
            if duration == 0
                || duration > cap
                || v.pointer("/parameters/sampleCount").and_then(Value::as_u64) != Some(1)
                || v.pointer("/parameters/resolution")
                    .and_then(Value::as_str)
                    .is_none()
            {
                return Err(denied());
            }
            return Ok(());
        }
        if protocol == "openai-videos" {
            let duration = milliseconds(&v["seconds"]).ok_or_else(denied)?;
            if duration == 0 || duration > cap || v["size"].as_str().is_none() {
                return Err(denied());
            }
            return Ok(());
        }
        if m.kind == "tts" {
            return Ok(());
        }
        let n = match protocol {
            "imagen-images" => v.pointer("/parameters/sampleCount"),
            "gemini-images" => v.pointer("/generationConfig/candidateCount"),
            _ => v.get("n"),
        };
        n.map(|n| n.as_u64().ok_or_else(denied))
            .transpose()?
            .unwrap_or(1)
    };
    let c = &p.components[0];
    let maximum = if c.scope == "asset" {
        cap.checked_mul(c.max_assets as u64)
            .ok_or_else(unavailable)?
    } else {
        cap
    };
    if count == 0
        || (m.metering_profile.as_deref() != Some("image-pixels-v1") && count > maximum)
        || count > c.max_assets as u64
    {
        return Err(denied());
    }
    Ok(())
}
pub(super) fn operation_measurements(
    m: &Model,
    protocol: &str,
    characters: Option<u64>,
    bytes: &[u8],
    ct: &str,
) -> Result<Option<Vec<Measurement>>> {
    let json = ct
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .eq_ignore_ascii_case("application/json");
    let v = if json {
        Some(crate::json::from_slice::<Value>(bytes)?)
    } else {
        None
    };
    if m.metering_profile.as_deref() == Some("modality-tokens-v1") {
        let Some(v) = v.as_ref() else { return Ok(None) };
        let usage = if matches!(protocol, "openai-images" | "openai-image-edits") {
            crate::protocol::realtime::openai_image_usage(&v["usage"])
        } else {
            crate::protocol::realtime::gemini_http_usage(&v["usageMetadata"])
        };
        return Ok(usage
            .and_then(|u| crate::kernel::billing::metering::modality_measurements(&u))
            .ok());
    }
    if m.metering_profile.as_deref() == Some("image-pixels-v1") {
        let Some(v) = v.as_ref() else { return Ok(None) };
        let proof = (|| -> Result<Option<Vec<Measurement>>> {
            let images: Vec<&str> = match protocol {
                "openai-images" | "openai-image-edits" => v["data"]
                    .as_array()
                    .ok_or_else(unavailable)?
                    .iter()
                    .map(|r| r["b64_json"].as_str().ok_or_else(unavailable))
                    .collect::<Result<_>>()?,
                "imagen-images" => v["predictions"]
                    .as_array()
                    .ok_or_else(unavailable)?
                    .iter()
                    .map(|r| r["bytesBase64Encoded"].as_str().ok_or_else(unavailable))
                    .collect::<Result<_>>()?,
                "gemini-images" => v["candidates"]
                    .as_array()
                    .ok_or_else(unavailable)?
                    .iter()
                    .filter_map(|r| r["content"]["parts"].as_array())
                    .flatten()
                    .filter(|r| {
                        r["inlineData"]["mimeType"]
                            .as_str()
                            .is_some_and(|s| s.starts_with("image/"))
                    })
                    .map(|r| r["inlineData"]["data"].as_str().ok_or_else(unavailable))
                    .collect::<Result<_>>()?,
                _ => return Err(denied()),
            };
            if images.is_empty() {
                return Ok(None);
            }
            return images
                .iter()
                .enumerate()
                .map(|(i, s)| super::image_evidence::pixels(s, i))
                .collect::<Result<Vec<_>>>()
                .map(Some);
        })();
        // A valid supplier success may contain only a URL. Return it, retain UNKNOWN,
        // and do not trigger another generation just because financial evidence is missing.
        return proof.or(Ok(None));
    }
    if m.metering_profile.as_deref() == Some("text-tokens-v1") {
        let Some(v) = v else { return Ok(None) };
        let input = v
            .pointer("/usage/prompt_tokens")
            .or_else(|| v.pointer("/usage/tokens/input_tokens"))
            .and_then(Value::as_u64);
        return text_measurements(&BillingRecord {
            input_tokens: input,
            output_tokens: Some(0),
            ..Default::default()
        });
    }
    let meter = m
        .metered_plan
        .as_ref()
        .and_then(|p| p.components.first())
        .ok_or_else(unavailable)?
        .meter
        .as_str();
    let values = match protocol {
        "openai-images" | "openai-image-edits" => {
            let Some(rows) = v.as_ref().and_then(|v| v["data"].as_array()) else {
                return Ok(None);
            };
            if rows.is_empty()
                || rows.iter().any(|r| {
                    !r["url"].as_str().is_some_and(|s| !s.is_empty())
                        && !r["b64_json"].as_str().is_some_and(|s| !s.is_empty())
                })
            {
                return Ok(None);
            }
            (0..rows.len())
                .map(|i| measurement(meter, 1, &format!("image-{i}"), Map::new(), "provider"))
                .collect()
        }
        "imagen-images" => {
            let Some(rows) = v.as_ref().and_then(|v| v["predictions"].as_array()) else {
                return Ok(None);
            };
            if rows.is_empty()
                || rows.iter().any(|r| {
                    !r["bytesBase64Encoded"]
                        .as_str()
                        .is_some_and(|s| !s.is_empty())
                })
            {
                return Ok(None);
            }
            (0..rows.len())
                .map(|i| measurement(meter, 1, &format!("image-{i}"), Map::new(), "provider"))
                .collect()
        }
        "gemini-images" => {
            let Some(rows) = v.as_ref().and_then(|v| v["candidates"].as_array()) else {
                return Ok(None);
            };
            let n = rows
                .iter()
                .filter_map(|r| r["content"]["parts"].as_array())
                .flatten()
                .filter(|p| {
                    p["inlineData"]["mimeType"]
                        .as_str()
                        .is_some_and(|s| s.starts_with("image/"))
                        && p["inlineData"]["data"]
                            .as_str()
                            .is_some_and(|s| !s.is_empty())
                })
                .count();
            if n == 0 {
                return Ok(None);
            }
            (0..n)
                .map(|i| measurement(meter, 1, &format!("image-{i}"), Map::new(), "provider"))
                .collect()
        }
        "openai-speech" | "gemini-speech" => {
            let valid = if let Some(v) = &v {
                crate::protocol::operations::speech_bytes(v, bytes.len().saturating_mul(2), true)
                    .is_ok_and(|b| !b.is_empty())
            } else {
                !bytes.is_empty()
                    && (ct.starts_with("audio/") || ct.starts_with("application/octet-stream"))
            };
            let Some(chars) = characters.filter(|_| valid) else {
                return Ok(None);
            };
            vec![measurement(meter, chars, "request", Map::new(), "gateway")]
        }
        "openai-transcriptions" | "openai-translations" => {
            let Some(duration) = v.as_ref().and_then(|v| milliseconds(&v["duration"])) else {
                return Ok(None);
            };
            vec![measurement(
                meter,
                duration,
                "request",
                Map::new(),
                "provider",
            )]
        }
        // Video is settled only by the durable task worker, including immediate completion.
        "openai-videos" => return Ok(None),
        _ => return Ok(None),
    };
    Ok(Some(values))
}

impl Ticket {
    pub(crate) async fn prepare_task(
        &mut self,
        endpoint: &str,
        keys: &[http::HeaderValue],
        input: &[u8],
    ) -> Result<Option<Value>> {
        let Some(r) = &self.reservation else {
            return Ok(None);
        };
        if !matches!(
            r.model.metering_profile.as_deref(),
            Some("video-duration-v1" | "veo-duration-v1")
        ) {
            return Ok(None);
        }
        let key = keys.first().and_then(|k| k.to_str().ok()).filter(|s| {
            !s.is_empty()
                && s.len() <= 128
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
        });
        let key = if keys.len() == 1 {
            key.ok_or_else(denied)?
        } else {
            return Err(policy(
                http::StatusCode::BAD_REQUEST,
                "video_idempotency_key_required",
            ));
        };
        let input_hash = ring::digest::digest(&ring::digest::SHA256, input)
            .as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        let delivery = self.delivery(r, true)?.0;
        let upstream = self
            .runtime_channel
            .as_ref()
            .map(|c| c.model.as_str())
            .unwrap_or(&r.model.model);
        self.task_delivery = Some(delivery.clone());
        let result=request(&self.portal.client,&self.portal.shared,"tasks/prepare",Some(&serde_json::json!({
            "batch":delivery.body,"upstream_model":upstream,"client_request_id":key,"input_hash":input_hash
        }))).await;
        let result = match result {
            Ok(v) => v,
            Err(e) => {
                if matches!(&e,Error::Policy{status,..} if status.is_client_error()) {
                    self.task_delivery = None;
                }
                return Err(e);
            }
        };
        if result.get("replay").is_some() {
            self.task_delivery = None;
            return Ok(Some(result["replay"].clone()));
        }
        let id = result["task_id"].as_str().ok_or_else(unavailable)?;
        if id.len() != 36 || result["endpoint"].as_str() != Some(endpoint) {
            return Err(denied());
        }
        self.task_id = Some(id.into());
        Ok(None)
    }
    pub(crate) async fn bind_task_response(&mut self, bytes: &[u8]) -> Result<()> {
        let Some(id) = &self.task_id else {
            return Ok(());
        };
        let value: Value = crate::json::from_slice(bytes)?;
        let veo = self
            .reservation
            .as_ref()
            .is_some_and(|r| r.model.metering_profile.as_deref() == Some("veo-duration-v1"));
        let resource = value[if veo { "name" } else { "id" }]
            .as_str()
            .filter(|s| safe_task_resource(s, veo))
            .ok_or_else(unavailable)?;
        let s = &self.portal.shared;
        s.pending
            .fetch_update(AcqRel, Acquire, |n| {
                (n & ADMISSION_CLOSED == 0 && n & PENDING_MASK < s.config.max_pending)
                    .then_some(n + 1)
            })
            .map_err(|_| unavailable())?;
        let (tx, rx) = tokio::sync::oneshot::channel();
        let completion = Completion {
            delivery: Delivery {
                id: format!("task-bind:{id}"),
                path: "tasks/bind".into(),
                body: serde_json::json!({"task_id":id,"node_id":s.config.node_id,"boot":s.boot,"resource":resource}),
            },
            refund: None,
            intent: false,
            persisted: Some(tx),
        };
        if s.queue.push(completion).is_err() {
            s.pending.fetch_sub(1, Release);
            s.healthy.store(false, Release);
            return Err(unavailable());
        }
        self.portal.worker.unpark();
        self.wait_persisted(rx).await
    }
    pub(crate) async fn authorize_task_resource(
        &self,
        model: &str,
        resource: &str,
        endpoint: &reqwest::Url,
    ) -> Result<()> {
        if !self.allows_model(model) {
            return Err(denied());
        }
        let mut body =
            serde_json::json!({"key":self.authorization,"model":model,"resource":resource});
        if let Some(ip) = &self.client_ip {
            body["client_ip"] = serde_json::json!(ip);
        }
        let result = request(
            &self.portal.client,
            &self.portal.shared,
            "tasks/lookup",
            Some(&body),
        )
        .await?;
        let mut expected = reqwest::Url::parse(result["endpoint"].as_str().ok_or_else(denied)?)
            .map_err(|_| denied())?;
        if resource.contains('/') {
            if !safe_task_resource(resource, true) {
                return Err(denied());
            }
            let version = expected
                .path()
                .split('/')
                .nth(1)
                .ok_or_else(denied)?
                .to_owned();
            expected.set_path(&format!("/{version}/{resource}"));
        } else {
            expected.set_path(&format!(
                "{}/{}",
                expected.path().trim_end_matches('/'),
                resource
            ));
        }
        // Content requests append /content; every other path, origin and query stays pinned.
        let mut actual = endpoint.clone();
        if actual.path().ends_with("/content") {
            let path = actual
                .path()
                .strip_suffix("/content")
                .ok_or_else(denied)?
                .to_owned();
            actual.set_path(&path);
        }
        if actual != expected {
            return Err(denied());
        }
        Ok(())
    }
}

fn safe_task_resource(s: &str, veo: bool) -> bool {
    let segment = |v: &str| {
        !v.is_empty()
            && v.len() <= 256
            && v.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
            && v != "."
            && v != ".."
    };
    if !veo {
        return !s.is_empty()
            && s.len() <= 256
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b));
    }
    let parts: Vec<_> = s.split('/').collect();
    match parts.as_slice() {
        ["models", model, "operations", id] => segment(model) && !id.contains('.') && segment(id),
        ["operations", id] => !id.contains('.') && segment(id),
        _ => false,
    }
}

pub(super) fn inspect_request(
    model: Option<&Model>,
    adapter: &dyn crate::protocol::ProtocolAdapter,
    v: crate::json::Ref<'_>,
    stream: bool,
    effective: &str,
) -> Result<crate::protocol::MeteredRequest> {
    if model.is_some_and(|m| m.metering_profile.as_deref() == Some("modality-tokens-v1")) {
        crate::protocol::inspect_modalities(adapter.name(), v, stream, effective)
    } else {
        adapter.inspect_metered_request(v, stream, effective)
    }
}
