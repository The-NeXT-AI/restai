//! Portal operation/duplex funding uses the existing exact-price grant and WAL.
//! No task seconds are converted to tokens, and missing supplier proof stays UNKNOWN.
use super::*;
use crate::kernel::billing::realtime::{Modality, Pricing as RealtimePricing};
use crate::protocol::realtime::Protocol;
impl Model {
    pub(super) fn reservation_bound(
        &self,
        media: bool,
        requested: Option<u64>,
    ) -> Result<(u128, u64, u64)> {
        if self.byok || self.media != media {
            return Err(policy(
                http::StatusCode::BAD_REQUEST,
                "incompatible_price_unit",
            ));
        }
        if let Some(plan) = &self.metered_plan {
            let maximum = self.max_output_tokens.unwrap_or(0);
            let output = requested.unwrap_or(maximum);
            if output > maximum {
                return Err(denied());
            }
            return Ok((
                self.compiled
                    .as_ref()
                    .ok_or_else(unavailable)?
                    .upper_bound(0, output)?,
                plan.token_bound()?,
                output,
            ));
        }
        let (input, output) = if media {
            (0, 0)
        } else {
            let input = self.max_input_tokens.ok_or_else(unavailable)?;
            let maximum = self.max_output_tokens.ok_or_else(unavailable)?;
            let output = requested.unwrap_or(maximum);
            if output == 0 || output > maximum {
                return Err(policy(
                    http::StatusCode::BAD_REQUEST,
                    "unsupported_funded_request",
                ));
            }
            (input, output)
        };
        let money = self
            .compiled
            .as_ref()
            .ok_or_else(unavailable)?
            .upper_bound(input, output)?;
        Ok((
            money,
            // Portal's existing reserved_tokens wire slot is a generic
            // per-request bound: media records carry max_units here while
            // their actual token fields remain null and spend zero tokens.
            if media {
                self.media_budget_units
            } else {
                input.checked_add(output).ok_or_else(unavailable)?
            },
            output,
        ))
    }
}

fn validate_cohere_text_input(value: crate::json::Ref<'_>) -> Result<()> {
    let invalid =
        || Error::Unsupported("funded Cohere embeddings require a text-only texts array".into());
    let object = value.as_object().ok_or_else(invalid)?;
    let mut texts = None;
    for (key, val) in object.iter() {
        if ![
            "model",
            "texts",
            "input_type",
            "embedding_types",
            "output_dimension",
            "truncate",
            "max_tokens",
        ]
        .contains(&key)
        {
            return Err(invalid());
        }
        if key == "texts" && texts.replace(val).is_some() {
            return Err(invalid());
        }
    }
    if texts
        .and_then(crate::json::Ref::as_array)
        .is_none_or(|a| a.is_empty() || a.iter().any(|v| !v.is_string()))
    {
        return Err(invalid());
    }
    Ok(())
}

impl Ticket {
    pub(crate) fn speech_unit_bound(&self, name: &str) -> Option<u64> {
        let m = self
            .binding
            .models
            .iter()
            .find(|m| m.model == name && !m.byok)?;
        if m.metering_profile.as_deref() == Some("speech-tokens-ws-v1") {
            return m
                .metered_plan
                .as_ref()?
                .limits
                .as_ref()?
                .get("max_units")?
                .as_u64();
        }
        if m.metering_profile.as_deref() == Some("asr-duration-ws-v1") {
            return Some(m.media_budget_units / 1000);
        }
        if matches!(
            m.metering_profile.as_deref(),
            Some("tts-characters-v1" | "tts-characters-ws-v1")
        ) {
            return Some(m.media_budget_units);
        }
        m.media_budget_units.checked_mul(match m.unit.as_str() {
            "per_minute" => 60,
            "per_hour" => 3600,
            "per_character" => 1,
            _ => return None,
        })
    }
    pub(crate) fn byok_session(&self) -> bool {
        self.reservation.is_none() && self.binding.models.iter().all(|m| m.byok)
    }
    pub(crate) fn admit_transport_runtime(
        &mut self,
        protocol: &str,
        name: &str,
        stream: bool,
    ) -> Result<()> {
        if self.runtime_permit.is_some() {
            return Err(unavailable());
        }
        let quote = self
            .binding
            .models
            .iter()
            .find(|m| m.model == name)
            .ok_or_else(denied)?;
        let mut scopes = self.runtime_scopes.clone();
        if let Some(c) = &self.runtime_channel {
            if !c.available() {
                return Err(policy(
                    http::StatusCode::SERVICE_UNAVAILABLE,
                    "channel_unavailable",
                ));
            }
            for (id, limits) in [
                (
                    format!("provider:{}", c.provider),
                    c.provider_limits.clone(),
                ),
                (format!("channel:{}", c.model), c.limits.clone()),
            ] {
                scopes.push(control::Scope {
                    id,
                    policy: control::VersionedLimits {
                        revision: c.revision,
                        limits,
                    },
                });
            }
            let modalities: &[&str] = match protocol {
                "openai-responses-ws" => &["text"],
                "openai-live" => &["text", "audio"],
                "openai-realtime" => &["text", "audio", "image"],
                "gemini-live" | "gemini-live-interactions" => &["text", "audio", "image", "video"],
                "openai-images" | "openai-image-edits" | "gemini-images" | "imagen-images" => {
                    &["image"]
                }
                "openai-videos" | "veo-videos" | "mj-video" => &["video"],
                name if name.starts_with("mj-") => &["image"],
                "typesafe-systemone"
                | "cloudflare-clairic"
                | "openai-embeddings"
                | "openai-completions"
                | "openai-moderations"
                | "openai-response-compact"
                | "deepseek-search"
                | "deepseek-fetch"
                | "bedrock-converse"
                | "vertex-generate"
                | "cohere-embeddings"
                | "cohere-rerank"
                | "dashscope-embeddings"
                | "dashscope-rerank" => &["text"],
                _ => &["audio"],
            };
            for caps in &c.capabilities {
                if caps
                    .max_input_tokens
                    .is_some_and(|limit| quote.max_input_tokens.is_none_or(|n| n > limit))
                    || caps
                        .max_output_tokens
                        .is_some_and(|limit| quote.max_output_tokens.is_none_or(|n| n > limit))
                {
                    return Err(policy(
                        http::StatusCode::BAD_REQUEST,
                        "runtime_token_bounds_exceeded",
                    ));
                }
                if (stream && caps.streaming == Some(false))
                    || caps.modalities.as_ref().is_some_and(|allowed| {
                        modalities.iter().any(|m| !allowed.iter().any(|v| v == m))
                    })
                    || (Protocol::parse(protocol).is_some() && caps.tools == Some(false))
                {
                    return Err(policy(
                        http::StatusCode::BAD_REQUEST,
                        "transport_capability_disabled",
                    ));
                }
            }
        }
        let mut tokens = 0;
        for scope in &scopes {
            let limits = &scope.policy.limits;
            if limits.tokens_per_minute.is_some()
                || limits.max_input_tokens.is_some()
                || limits.max_output_tokens.is_some()
            {
                if matches!(
                    protocol,
                    "openai-live"
                        | "gemini-live-interactions"
                        | "openai-response-compact"
                        | "deepseek-search"
                        | "deepseek-fetch"
                ) {
                    return Err(policy(
                        http::StatusCode::BAD_REQUEST,
                        "transport_has_no_token_bound",
                    ));
                }
                let (Some(input), Some(output)) = (quote.max_input_tokens, quote.max_output_tokens)
                else {
                    return Err(policy(
                        http::StatusCode::BAD_REQUEST,
                        "transport_has_no_token_bound",
                    ));
                };
                if limits.max_input_tokens.is_some_and(|n| input > n)
                    || limits.max_output_tokens.is_some_and(|n| output > n)
                {
                    return Err(policy(
                        http::StatusCode::BAD_REQUEST,
                        "runtime_token_bounds_exceeded",
                    ));
                }
                tokens = input.checked_add(output).ok_or_else(unavailable)?;
                self.runtime_bounds = Some((Some(input), output));
            }
        }
        if !scopes.is_empty() {
            self.runtime_permit = Some(self.portal.shared.governor.acquire_attempt(
                scopes,
                tokens,
                self.portal.shared.config.cache_capacity,
            )?);
        }
        Ok(())
    }
    pub(crate) async fn admit_operation(&mut self, name: &str, protocol: &str) -> Result<()> {
        let quote = self
            .binding
            .models
            .iter()
            .find(|m| m.model == name)
            .ok_or_else(denied)?;
        if quote.metered_plan.is_some() {
            metering::operation_compatible(quote, protocol)?;
            if !self.durable()
                && quote.metering_profile.as_deref().is_some_and(|s| {
                    extended::PROFILES.contains(&s)
                        || matches!(
                            s,
                            "video-duration-v1"
                                | "veo-duration-v1"
                                | "tts-characters-ws-v1"
                                | "asr-duration-ws-v1"
                        )
                })
            {
                return Err(denied());
            }
            return self.reserve_model(name, quote.media, None).await;
        }
        let compatible = match protocol {
            "openai-images" | "openai-image-edits" | "gemini-images" | "imagen-images" => {
                quote.kind == "image" && quote.unit == "per_image"
            }
            "openai-speech" | "gemini-speech" => {
                (quote.kind == "tts" && quote.unit == "per_character")
                    || (quote.kind == "audio"
                        && matches!(quote.unit.as_str(), "per_second" | "per_minute"))
            }
            "dashscope-tts-ws" => quote.kind == "tts" && quote.unit == "per_character",
            "openai-transcriptions" | "openai-translations" | "dashscope-asr-ws" => {
                quote.kind == "asr" && matches!(quote.unit.as_str(), "per_minute" | "per_hour")
            }
            "openai-embeddings" | "cohere-embeddings" => !quote.media,
            "openai-videos" | "veo-videos" => {
                quote.kind == "video" && quote.unit == "per_second" && self.durable()
            }
            _ => false,
        };
        if !compatible {
            return Err(policy(
                http::StatusCode::BAD_REQUEST,
                "unsupported_operation_price_or_async_task",
            ));
        }
        if quote.media
            && quote
                .pricing
                .as_ref()
                .and_then(|p| p.media_tiers.as_ref())
                .is_none_or(|tiers| tiers.len() != 1 || tiers[0].key != "default")
        {
            return Err(policy(
                http::StatusCode::BAD_REQUEST,
                "operation_requires_unambiguous_default_tier",
            ));
        }
        self.reserve_model(name, quote.media, None).await
    }
    pub(crate) fn validate_operation_input(
        &self,
        protocol: &str,
        bytes: &[u8],
        content_type: &str,
    ) -> Result<()> {
        let Some(r) = &self.reservation else {
            return Ok(());
        };
        if protocol == "cohere-embeddings" {
            crate::json::with_slice(bytes, validate_cohere_text_input)?;
        }
        if r.model.metered_plan.is_some() {
            if r.model
                .metering_profile
                .as_deref()
                .is_some_and(|s| extended::video(s).is_some())
            {
                if !content_type
                    .split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .eq_ignore_ascii_case("application/json")
                {
                    return Err(denied());
                }
                return Ok(()); // Checked and bound in prepare_task, prior to dispatch.
            }
            return metering::validate_input(&r.model, protocol, bytes, content_type);
        }
        if !r.model.media {
            return Ok(());
        }
        let maximum = r.model.media_budget_units;
        let multipart = content_type
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .eq_ignore_ascii_case("multipart/form-data");
        if matches!(protocol, "openai-transcriptions" | "openai-translations") {
            use crate::protocol::operations::{multipart as form, speech_ws::read_wav};
            let parts = form::parse(bytes, form::boundary(content_type)?)?;
            let files: Vec<_> = parts.iter().filter(|p| p.name == "file").collect();
            if files.len() != 1 {
                return Err(Error::Invalid(
                    "funded ASR requires one bounded PCM WAV file".into(),
                ));
            }
            let (pcm, rate) =
                read_wav(bytes::Bytes::copy_from_slice(&bytes[files[0].data.clone()]))?;
            let duration = (pcm.len() as u64 / 2).div_ceil(u64::from(rate));
            let units = duration.div_ceil(if r.model.unit == "per_hour" { 3600 } else { 60 });
            if units > maximum {
                return Err(Error::Limit("ASR audio exceeds the funded bound"));
            }
            return Ok(());
        }
        if multipart {
            return if protocol == "openai-image-edits" {
                use crate::protocol::operations::multipart as form;
                let parts = form::parse(bytes, form::boundary(content_type)?)?;
                let counts: Vec<_> = parts.iter().filter(|p| p.name == "n").collect();
                if counts.len() > 1 {
                    return Err(Error::Invalid("duplicate image count".into()));
                }
                let count = counts
                    .first()
                    .map(|p| {
                        std::str::from_utf8(&bytes[p.data.clone()])
                            .ok()
                            .and_then(|s| s.parse::<u64>().ok())
                            .ok_or_else(|| Error::Invalid("image count must be integer".into()))
                    })
                    .transpose()?
                    .unwrap_or(1);
                if count == 0 || count > maximum {
                    return Err(Error::Limit("image count exceeds the funded bound"));
                }
                Ok(())
            } else {
                Err(Error::Unsupported(
                    "funded video creation requires bounded JSON".into(),
                ))
            };
        }
        let value: serde_json::Value = crate::json::from_slice(bytes)?;
        if protocol == "openai-speech"
            && r.model.kind == "audio"
            && (!matches!(value["response_format"].as_str(), Some("pcm" | "wav"))
                || value.get("sample_rate").is_some())
        {
            return Err(Error::Unsupported(
                "duration-priced OpenAI speech requires native 24kHz PCM/WAV".into(),
            ));
        }
        if r.model.kind == "image" {
            let count = match protocol {
                "openai-images" | "openai-image-edits" => value.get("n"),
                "imagen-images" => value.pointer("/parameters/sampleCount"),
                "gemini-images" => value.pointer("/generationConfig/candidateCount"),
                _ => None,
            };
            let n = count
                .map(|v| {
                    v.as_u64()
                        .ok_or_else(|| Error::Invalid("image n must be integer".into()))
                })
                .transpose()?
                .unwrap_or(1);
            if n == 0 || n > maximum {
                return Err(Error::Limit("image count exceeds the funded bound"));
            }
        }
        if matches!(protocol, "openai-videos" | "veo-videos") {
            use crate::kernel::billing::video::{VideoPricing, VideoProvider, VideoRate};
            let provider = if protocol == "openai-videos" {
                VideoProvider::Openai
            } else {
                VideoProvider::Veo
            };
            let mut input = value;
            input
                .as_object_mut()
                .ok_or_else(|| Error::Invalid("video request must be object".into()))?
                .remove("model");
            let resolution = if protocol == "openai-videos" {
                input["size"].as_str()
            } else {
                input["parameters"]["resolution"].as_str()
            }
            .ok_or_else(|| Error::Invalid("funded video needs explicit resolution".into()))?;
            let pricing = VideoPricing {
                tariff: None,
                model: r.model.model.clone(),
                provider,
                currency: r
                    .grant
                    .wire
                    .models
                    .iter()
                    .find(|m| m.model == r.model.model)
                    .and_then(|m| m.pricing.as_ref())
                    .ok_or_else(unavailable)?
                    .currency
                    .clone(),
                price_version: r.model.price_version.parse().map_err(|_| unavailable())?,
                max_seconds: maximum.min(600),
                max_videos: if protocol == "openai-videos" { 1 } else { 8 },
                rates: vec![VideoRate {
                    resolution: resolution.into(),
                    audio: if protocol == "veo-videos" {
                        input["parameters"]
                            .get("generateAudio")
                            .and_then(|v| v.as_bool())
                    } else {
                        None
                    },
                    per_second: r
                        .model
                        .pricing
                        .as_ref()
                        .and_then(|p| p.media_tiers.as_ref())
                        .and_then(|t| t.first())
                        .ok_or_else(unavailable)?
                        .per_unit
                        .clone(),
                }],
                refund_failed: false,
                refund_rejected: false,
            };
            let quote = pricing.quote_request(&input)?;
            if quote
                .seconds
                .checked_mul(u64::from(quote.count))
                .is_none_or(|n| n > maximum)
            {
                return Err(Error::Limit("video seconds exceed the funded bound"));
            }
        }
        Ok(())
    }
    pub(crate) fn observe_operation(
        &mut self,
        protocol: &str,
        upstream: &str,
        characters: Option<u64>,
        bytes: &[u8],
        content_type: &str,
    ) -> Result<()> {
        let Some(r) = &self.reservation else {
            return Ok(());
        };
        if r.model.metered_plan.is_some() {
            if self.task_delivery.is_some() {
                return Ok(());
            }
            if matches!(
                r.model.metering_profile.as_deref(),
                Some("jev-input-v1" | "clairic-input-v1")
            ) {
                let mut record = BillingRecord::default();
                if !content_type
                    .split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .eq_ignore_ascii_case("application/json")
                    || record.observe(protocol, bytes).is_err()
                {
                    self.invalidate_usage();
                    return Ok(());
                }
                return self.token_pair(record);
            }
            let measurements = metering::operation_measurements(
                &r.model,
                protocol,
                characters,
                bytes,
                content_type,
            )?;
            return self.finalize_evidence(measurements);
        }
        let mime = content_type.split(';').next().unwrap_or("").trim();
        let json = mime.eq_ignore_ascii_case("application/json");
        let audio = mime.to_ascii_lowercase().starts_with("audio/")
            || mime.eq_ignore_ascii_case("application/octet-stream");
        let mut record = BillingRecord::default();
        if !r.model.media {
            if !json || record.observe(protocol, bytes).is_err() || record.input_tokens.is_none() {
                return Ok(()); // No valid final evidence: keep the reservation UNKNOWN.
            }
        } else {
            let value = if json {
                Some(crate::json::from_slice::<serde_json::Value>(bytes)?)
            } else {
                None
            };
            let units = match protocol {
                "openai-images" | "openai-image-edits" => value
                    .as_ref()
                    .and_then(|v| v["data"].as_array())
                    .filter(|a| {
                        a.iter().all(|v| {
                            v["b64_json"].as_str().is_some_and(|s| !s.is_empty())
                                || v["url"].as_str().is_some_and(|s| !s.is_empty())
                        })
                    })
                    .map(|v| v.len() as u64),
                "imagen-images" => value
                    .as_ref()
                    .and_then(|v| v["predictions"].as_array())
                    .filter(|a| {
                        a.iter().all(|v| {
                            v["bytesBase64Encoded"]
                                .as_str()
                                .is_some_and(|s| !s.is_empty())
                        })
                    })
                    .map(|v| v.len() as u64),
                "gemini-images" => {
                    value
                        .as_ref()
                        .and_then(|v| v["candidates"].as_array())
                        .map(|a| {
                            a.iter()
                                .filter_map(|v| v["content"]["parts"].as_array())
                                .flatten()
                                .filter(|p| {
                                    p["inlineData"]["mimeType"]
                                        .as_str()
                                        .is_some_and(|s| s.starts_with("image/"))
                                        && p["inlineData"]["data"]
                                            .as_str()
                                            .is_some_and(|s| !s.is_empty())
                                })
                                .count() as u64
                        })
                }
                "openai-speech" | "gemini-speech"
                    if r.model.kind == "audio" && !bytes.is_empty() && (json || audio) =>
                {
                    let wave = if json {
                        value.as_ref().and_then(|v| {
                            crate::protocol::operations::speech_bytes(
                                v,
                                bytes.len().saturating_mul(2),
                                true,
                            )
                            .ok()
                        })
                    } else {
                        None
                    };
                    let input = wave.as_deref().unwrap_or(bytes);
                    let seconds = if input.starts_with(b"RIFF") {
                        crate::protocol::operations::speech_ws::read_wav(
                            bytes::Bytes::copy_from_slice(input),
                        )
                        .ok()
                        .map(|(pcm, rate)| (pcm.len() as u64 / 2).div_ceil(u64::from(rate)))
                    } else if !json && input.len().is_multiple_of(2) {
                        Some((input.len() as u64 / 2).div_ceil(24000))
                    } else {
                        None
                    };
                    seconds.map(|n| {
                        if r.model.unit == "per_minute" {
                            n.div_ceil(60)
                        } else {
                            n
                        }
                    })
                }
                "openai-speech" | "gemini-speech"
                    if !bytes.is_empty()
                        && ((!json && audio)
                            || value.as_ref().is_some_and(|v| {
                                crate::protocol::operations::speech_bytes(
                                    v,
                                    bytes.len().saturating_mul(2),
                                    true,
                                )
                                .is_ok_and(|v| !v.is_empty())
                            })) =>
                {
                    characters
                }
                "openai-transcriptions" | "openai-translations" => value
                    .as_ref()
                    .and_then(|v| v["duration"].as_u64())
                    .map(|s| s.div_ceil(if r.model.unit == "per_hour" { 3600 } else { 60 })),
                "openai-videos" | "veo-videos" => value.as_ref().and_then(|v| {
                    use crate::kernel::billing::video::{VideoProvider, VideoResult, VideoState};
                    let provider = if protocol == "openai-videos" {
                        VideoProvider::Openai
                    } else {
                        VideoProvider::Veo
                    };
                    VideoResult::decode(provider, upstream, v)
                        .ok()
                        .filter(|r| r.state == VideoState::Completed)
                        .and_then(|r| r.seconds.and_then(|s| s.checked_mul(u64::from(r.count))))
                }),
                _ => None,
            };
            let Some(units) = units else {
                return Ok(());
            };
            record.units = Some(units);
            record.tier = Some("default".into());
        }
        self.observe(&record, true)
    }
    pub(crate) async fn admit_websocket(
        &mut self,
        name: &str,
        protocol: Protocol,
    ) -> Result<crate::websocket::ModelPolicy> {
        let quote = self
            .binding
            .models
            .iter()
            .find(|m| m.model == name)
            .ok_or_else(denied)?;
        if quote.metered_plan.is_some()
            && quote.metering_profile.as_deref() != Some("realtime-tokens-v1")
        {
            return Err(denied());
        }
        if quote.metered_plan.is_some() && !self.durable() {
            return Err(denied());
        }
        self.reserve_model(name, false, None).await?;
        let model = &self.reservation.as_ref().ok_or_else(unavailable)?.model;
        if let Some(plan) = &model.metered_plan {
            if model.metering_profile.as_deref() != Some("realtime-tokens-v1") {
                return Err(denied());
            }
            let empty = std::collections::BTreeMap::new();
            return Ok(crate::websocket::ModelPolicy {
                model: name.into(),
                protocol,
                price_version: model.price_version.parse().map_err(|_| unavailable())?,
                max_input_tokens: model.max_input_tokens.ok_or_else(unavailable)?,
                max_output_tokens: model.max_output_tokens.ok_or_else(unavailable)?,
                max_responses: if protocol == Protocol::GeminiLive {
                    1
                } else {
                    4096
                },
                metered_plan: Some(plan.clone()),
                pricing: RealtimePricing {
                    currency: plan.currency.clone(),
                    input_per_million: empty.clone(),
                    cached_input_per_million: empty.clone(),
                    output_per_million: empty,
                },
            });
        }
        let pricing = model.pricing.as_ref().ok_or_else(unavailable)?;
        // The Portal sale plan explicitly charges all input/output tokens at its
        // declared rates. This is not a guessed supplier modality price table.
        let rate =
            |value: Option<&String>| -> Result<std::collections::BTreeMap<Modality, String>> {
                let value = value.ok_or_else(unavailable)?;
                Ok([
                    Modality::Text,
                    Modality::Audio,
                    Modality::Image,
                    Modality::Video,
                ]
                .into_iter()
                .map(|m| (m, value.clone()))
                .collect())
            };
        Ok(crate::websocket::ModelPolicy {
            metered_plan: None,
            model: name.into(),
            protocol,
            price_version: model.price_version.parse().map_err(|_| unavailable())?,
            max_input_tokens: model.max_input_tokens.ok_or_else(unavailable)?,
            max_output_tokens: model.max_output_tokens.ok_or_else(unavailable)?,
            max_responses: if protocol == Protocol::GeminiLive {
                1
            } else {
                4096
            },
            pricing: RealtimePricing {
                currency: pricing.currency.clone(),
                input_per_million: rate(pricing.input_per_million.as_ref())?,
                output_per_million: rate(pricing.output_per_million.as_ref())?,
                cached_input_per_million: rate(
                    pricing
                        .cached_input_per_million
                        .as_ref()
                        .or(pricing.input_per_million.as_ref()),
                )?,
            },
        })
    }
    pub(crate) fn websocket_usage(
        &mut self,
        usage: &crate::kernel::billing::realtime::Usage,
        completed: usize,
        complete: bool,
    ) -> Result<()> {
        if completed == 0 {
            return Ok(());
        }
        if let Some(r) = &self.reservation
            && r.model.metering_profile.as_deref() == Some("realtime-tokens-v1")
        {
            let measurements = crate::kernel::billing::metering::modality_measurements(usage)?;
            self.observe(
                &BillingRecord {
                    input_tokens: Some(usage.input.total()?),
                    output_tokens: Some(usage.output.total()?),
                    cached_input_tokens: Some(usage.cached.total()?),
                    ..Default::default()
                },
                false,
            )?;
            if complete {
                self.finalize_evidence(Some(measurements))?;
                if self.charge_peta.is_none() {
                    return Err(denied());
                }
            } else {
                self.measurements = Some(measurements);
            }
            return Ok(());
        }
        self.observe(
            &BillingRecord {
                input_tokens: Some(usage.input.total()?),
                output_tokens: Some(usage.output.total()?),
                cached_input_tokens: Some(usage.cached.total()?),
                ..Default::default()
            },
            complete,
        )
    }
    pub(crate) fn speech_usage(&mut self, usage: &crate::billing::speech::Usage) -> Result<()> {
        let Some(r) = &self.reservation else {
            return Ok(());
        };
        if self.speech_tokens() {
            let maximum = self.speech_unit_bound(&r.model.model).ok_or_else(denied)?;
            if usage.observed_units.is_some_and(|n| n > maximum) || usage.coverage_floor > maximum {
                self.invalidate_usage();
                return Err(denied());
            }
            if let Some((i, o)) = usage.terminal_tokens {
                self.token_pair(BillingRecord {
                    input_tokens: Some(i),
                    output_tokens: Some(o),
                    ..Default::default()
                })?;
                if !self.usage_complete() {
                    return Err(denied());
                }
            }
            return Ok(());
        }
        let Some(raw) = usage.verified_units()? else {
            return Ok(());
        };
        if r.model.metered_plan.is_some() {
            let (meter, unit, quantity) = match r.model.metering_profile.as_deref() {
                Some("tts-characters-ws-v1") => ("text.input.characters", "character", raw),
                Some("asr-duration-ws-v1") => (
                    "audio.input.duration",
                    "millisecond",
                    raw.checked_mul(1000).ok_or_else(unavailable)?,
                ),
                _ => return Err(denied()),
            };
            let values = vec![Measurement {
                meter: meter.into(),
                unit: unit.into(),
                quantity: Some(quantity.to_string()),
                asset: "request".into(),
                dimensions: serde_json::Map::new(),
                source: "provider".into(),
                evidence: "provider:post-input-final-usage".into(),
            }];
            self.finalize_evidence(Some(values))?;
            if self.charge_peta.is_none() {
                return Err(denied());
            }
            return Ok(());
        }
        let units = match r.model.unit.as_str() {
            "per_character" => raw,
            "per_minute" => raw.div_ceil(60),
            "per_hour" => raw.div_ceil(3600),
            _ => return Err(unavailable()),
        };
        self.observe(
            &BillingRecord {
                units: Some(units),
                tier: Some("default".into()),
                ..Default::default()
            },
            true,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_reservation_binds_units_without_inventing_token_usage() {
        let mut model: Model = serde_json::from_value(serde_json::json!({
            "model": "image/test",
            "kind": "image",
            "unit": "per_image",
            "price_version": "1",
            "pricing": {"currency": "USD"},
            "media_tiers": [{"key": "default", "per_unit": "0.25"}],
            "minimum_units": 1,
            "max_units": 3
        }))
        .unwrap();
        model.compile().unwrap();
        assert_eq!(
            model.reservation_bound(true, None).unwrap(),
            (750_000_000_000_000, 3, 0)
        );
        assert!(model.reservation_bound(false, None).is_err());
        let usage = BillingRecord {
            units: Some(2),
            tier: Some("default".into()),
            ..Default::default()
        };
        assert_eq!(usage.total_tokens(), None);
        assert_eq!(
            model.compiled.as_ref().unwrap().cost(&usage).unwrap(),
            Some(500_000_000_000_000)
        );
    }
}

#[cfg(test)]
mod operation_input_tests {
    use super::*;

    #[test]
    fn funded_cohere_rejects_mixed_media_and_ambiguous_texts() {
        assert!(
            crate::json::with_slice(
                br#"{"model":"embed","texts":["test"],"input_type":"search_document"}"#,
                validate_cohere_text_input
            )
            .is_ok()
        );
        for data in [
            br#"{"images":["data:image/png;base64,AA=="]}"#.as_slice(),
            br#"{"texts":["test"],"inputs":[{"content":[{"type":"image_url"}]}]}"#,
            br#"{"texts":["test"],"texts":["another"]}"#,
            br#"{"texts":[{"text":"test"}]}"#,
        ] {
            assert!(crate::json::with_slice(data, validate_cohere_text_input).is_err());
        }
    }
}
