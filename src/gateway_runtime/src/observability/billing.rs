//! Local shadow prices, independent of grants, reservations and settlement.
use super::{ObservabilityConfig, Observation};
use crate::{
    Error, Result,
    billing::rating::{CompiledTariff, Profile, Statement, Tariff, UsageFacts},
};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, sync::Arc};

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BillingBinding {
    pub protocol: String,
    pub origin: String,
    pub model: String,
    pub cost: Option<Tariff>,
    pub sale: Option<Tariff>,
    /// Pin the preview to this authorized billing model (defaults to the upstream model).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sale_model: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Estimate {
    Estimated(Statement),
    Unknown { profile: Profile, version: u64 },
}
#[derive(Debug, Clone, Serialize)]
pub struct BillingPreview {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<Estimate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sale: Option<Estimate>,
}

pub(crate) struct PreparedBilling {
    cost: Option<CompiledTariff>,
    sale: Option<CompiledTariff>,
    sale_model: String,
}

fn supports(protocol: &str, profile: Profile) -> bool {
    use Profile::*;
    match protocol {
        "openai" => matches!(
            profile,
            Text | TextTotals | TextCached | Deepseek | ModalityTokens
        ),
        "openai-responses" => matches!(profile, Text | TextTotals | TextCached | ResponsesTtl),
        "anthropic" => matches!(profile, Text | TextTotals | AnthropicTtl),
        "gemini" => matches!(profile, TextTotals | TextCached | ModalityTokens),
        "gemini-interactions" => matches!(profile, TextTotals | TextCached),
        "typesafe-systemone" => profile == Jev,
        "cloudflare-clairic" => profile == Clairic,
        "openai-embeddings" | "cohere-embeddings" | "dashscope-embeddings" => profile == Embedding,
        "cohere-rerank" => matches!(profile, RerankTokens | SearchUnits),
        "dashscope-rerank" => profile == RerankTokens,
        "dashscope-asr-ws" => matches!(profile, SpeechTokens | AsrDuration),
        "dashscope-tts-ws" => matches!(profile, SpeechTokens | TtsCharacters),
        "openai-speech" | "gemini-speech" => profile == TtsCharacters,
        "openai-transcriptions" | "openai-translations" => profile == AsrDuration,
        "openai-images" | "openai-image-edits" | "gemini-images" => {
            matches!(profile, ImageCount | ImagePixels | ModalityTokens)
        }
        "imagen-images" => matches!(profile, ImageCount | ImagePixels),
        "openai-realtime"
        | "openai-responses-ws"
        | "gemini-live"
        | "gemini-live-interactions"
        | "openai-live" => profile == ModalityTokens,
        "openai-videos" | "veo-videos" | "openai-video-get" | "veo-video-get" => {
            profile == VideoDuration
        }
        _ => false,
    }
}

type Prices<'a> = HashMap<(&'a str, &'a str, String), Arc<PreparedBilling>>;
impl ObservabilityConfig {
    pub(crate) fn prepare_billing(&self, registry: &crate::plugin::Registry) -> Result<Prices<'_>> {
        let invalid = || {
            Error::Config(
                "invalid or duplicate observability.billing binding, protocol or profile".into(),
            )
        };
        if self.billing.len() > 4096 || (!self.billing.is_empty() && !self.usage) {
            return Err(invalid());
        }
        let mut prices = HashMap::new();
        for b in &self.billing {
            let adapter = registry.adapter(&b.protocol)?;
            let url = reqwest::Url::parse(&b.origin).map_err(|_| invalid())?;
            if !matches!(url.scheme(), "http" | "https" | "ws" | "wss")
                || url.host_str().is_none()
                || !url.username().is_empty()
                || url.password().is_some()
                || url.path() != "/"
                || url.query().is_some()
                || url.fragment().is_some()
                || b.model.is_empty()
                || b.model.len() > 256
                || b.model.trim() != b.model
                || b.sale_model.as_ref().is_some_and(|s| {
                    b.sale.is_none() || s.is_empty() || s.len() > 256 || s.trim() != s
                })
                || (b.cost.is_none() && b.sale.is_none())
                || b.cost
                    .iter()
                    .chain(&b.sale)
                    .any(|t| !supports(adapter.name(), t.profile))
            {
                return Err(invalid());
            }
            let key = (
                b.protocol.as_str(),
                b.model.as_str(),
                url.origin().ascii_serialization(),
            );
            if adapter.name() != b.protocol {
                return Err(invalid());
            }
            let prepared = PreparedBilling {
                cost: b.cost.as_ref().map(Tariff::compile).transpose()?,
                sale: b.sale.as_ref().map(Tariff::compile).transpose()?,
                sale_model: b.sale_model.as_ref().unwrap_or(&b.model).clone(),
            };
            if prices.insert(key, Arc::new(prepared)).is_some() {
                return Err(invalid());
            }
        }
        Ok(prices)
    }
}
impl PreparedBilling {
    pub(crate) fn for_model(self: &Arc<Self>, model: &str) -> Option<Arc<Self>> {
        if self.sale.is_none() || model == self.sale_model {
            return Some(self.clone());
        }
        self.cost.clone().map(|cost| {
            Arc::new(Self {
                cost: Some(cost),
                sale: None,
                sale_model: String::new(),
            })
        })
    }
    fn preview(
        &self,
        byok: bool,
        mut facts: impl FnMut(&CompiledTariff) -> Option<Statement>,
    ) -> BillingPreview {
        let mut estimate = |price: &CompiledTariff| match facts(price) {
            Some(statement) => Estimate::Estimated(statement),
            None => Estimate::Unknown {
                profile: price.profile(),
                version: price.version(),
            },
        };
        BillingPreview {
            cost: self.cost.as_ref().map(&mut estimate),
            sale: self.sale.as_ref().filter(|_| !byok).map(estimate),
        }
    }
}
impl Observation {
    pub(crate) fn bind_billing(&mut self, prices: Option<&Arc<PreparedBilling>>) {
        self.billing = prices
            .filter(|p| self.usage_enabled && (!self.report.byok || p.cost.is_some()))
            .cloned();
        self.reset_preview();
    }
    pub(crate) fn reset_preview(&mut self) {
        self.report.billing_preview = self
            .billing
            .as_ref()
            .map(|p| Box::new(p.preview(self.report.byok, |_| None)));
    }
    pub(crate) fn preview(&mut self, facts: UsageFacts<'_>) {
        if let Some(price) = &self.billing {
            self.report.billing_preview = Some(Box::new(
                price.preview(self.report.byok, |t| t.rate(facts).ok()),
            ));
        }
    }
    pub(crate) fn preview_speech(&mut self, protocol: &str, usage: &crate::billing::speech::Usage) {
        use crate::billing::speech::Unit;
        let unit = if protocol == "dashscope-asr-ws" {
            Unit::Seconds
        } else {
            Unit::Characters
        };
        self.preview(UsageFacts::Speech(unit, usage));
    }
}

impl Observation {
    pub(crate) fn preview_operation(
        &mut self,
        protocol: &str,
        characters: Option<u64>,
        bytes: &[u8],
        ct: &str,
    ) {
        let Some(prices) = self.billing.as_ref() else {
            return;
        };
        let extract = |profile| {
            use Profile::*;
            let (name, meter) = match profile {
                ImageCount => ("image-count-v1", "image.output.count"),
                ImagePixels => ("image-pixels-v1", "image.output.pixels"),
                ModalityTokens => ("modality-tokens-v1", ""),
                AsrDuration => ("asr-duration-v1", "audio.input.duration"),
                TtsCharacters => ("tts-characters-v1", "text.input.characters"),
                #[cfg(feature = "protocol-openai")]
                SearchUnits | RerankTokens
                    if ct
                        .split(';')
                        .next()?
                        .trim()
                        .eq_ignore_ascii_case("application/json") =>
                {
                    return crate::protocol::operations::retrieval_usage::rerank(protocol, bytes)
                        .ok()
                        .map(|m| vec![m]);
                }
                _ => return None,
            };
            crate::portal::operation_evidence(Some(name), meter, protocol, characters, bytes, ct)
                .ok()
                .flatten()
        };
        let mut evidence = HashMap::new();
        self.report.billing_preview = Some(Box::new(prices.preview(self.report.byok, |t| {
            let facts = evidence
                .entry(t.profile())
                .or_insert_with(|| extract(t.profile()))
                .as_deref()?;
            t.rate(UsageFacts::Measurements(facts)).ok()
        })));
    }
}
