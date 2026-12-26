//! Explicit local sale contracts. Never derive payment authority from telemetry.
use crate::{
    Error, Result,
    billing::{
        ProviderDetails,
        rating::{Contract, Profile, Statement, Tariff},
        realtime,
    },
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FundedTariff {
    /// The authorized public model; aliases may pin a different provider identifier.
    pub model: String,
    pub protocol: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_model: Option<String>,
    pub max_input_tokens: u64,
    pub max_output_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<super::DecisionLimits>,
    pub price: Tariff,
}

impl FundedTariff {
    pub(crate) fn upstream(&self) -> &str {
        self.upstream_model.as_deref().unwrap_or(&self.model)
    }
    pub(super) fn compile(&self) -> Result<Contract> {
        use Profile::*;
        let invalid = || Error::Config("invalid funded tariff, protocol or exposure".into());
        let p = self.price.profile;
        match (&self.decision, p) {
            (Some(bounds), Jev | Clairic) => bounds.validate(p)?,
            (Some(_), _) | (None, Jev | Clairic) => return Err(invalid()),
            _ => {}
        }
        let supported = match self.protocol.as_str() {
            "typesafe-systemone" => p == Jev,
            "cloudflare-clairic" => p == Clairic,
            "openai" => matches!(
                p,
                TextTotals | TextCached | Text | Deepseek | ModalityTokens
            ),
            "openai-responses" => matches!(p, TextTotals | TextCached | Text | ResponsesTtl),
            "anthropic" => matches!(p, TextTotals | Text | AnthropicTtl),
            "gemini" => matches!(p, TextTotals | TextCached | ModalityTokens),
            "openai-embeddings" | "cohere-embeddings" | "dashscope-embeddings" => p == Embedding,
            _ => false,
        };
        if !supported
            || [&*self.model, self.upstream()]
                .iter()
                .any(|s| s.trim() != *s || s.is_empty() || s.len() > 256)
            || self.max_input_tokens == 0
            || (p == Embedding) != (self.max_output_tokens == 0)
            || self
                .max_input_tokens
                .checked_add(self.max_output_tokens)
                .is_none()
        {
            return Err(invalid());
        }
        let compiled = self.price.compile()?;
        for c in &self.price.components {
            let cap = if c.meter.contains(".input.") {
                self.max_input_tokens
            } else {
                self.max_output_tokens
            };
            let ttl = matches!(p, AnthropicTtl | ResponsesTtl)
                && c.meter == "text.input.cache_write_tokens";
            // A request may spend its entire input or output allowance on one lane.
            if c.maximum.parse::<u64>().map_err(|_| invalid())? < cap || (!ttl && c.max_assets != 1)
            {
                return Err(invalid());
            }
        }
        Ok(Contract::Local(Box::new(compiled)))
    }
}

/// Replay with the original boot's book, never with the current model price.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RatingEvidence {
    pub output_cap: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Box<ProviderDetails>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modalities: Option<realtime::Usage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub statement: Option<Box<Statement>>,
}

/// The whole-request model cap is only valid for a single text. Native and
/// converted requests are inspected after the final model rewrite.
pub(super) fn embedding(
    protocol: &str,
    v: crate::json::Ref<'_>,
    stream: bool,
    model: &str,
) -> Result<crate::protocol::MeteredRequest> {
    let invalid = || Error::Unsupported("funded embedding requires a single text input".into());
    let fields = v.as_object().ok_or_else(invalid)?;
    let mut seen = std::collections::HashSet::new();
    let allowed: &[&str] = match protocol {
        "openai-embeddings" => &["model", "input", "dimensions", "encoding_format", "user"],
        "cohere-embeddings" => &[
            "model",
            "texts",
            "input_type",
            "embedding_types",
            "output_dimension",
            "truncate",
            "max_tokens",
        ],
        "dashscope-embeddings" => &["model", "input", "parameters"],
        _ => return Err(invalid()),
    };
    for (k, _) in fields.iter() {
        if !allowed.contains(&k) || !seen.insert(k) {
            return Err(invalid());
        }
    }
    let input = v.at("input");
    let single_text = |value: crate::json::Ref<'_>| {
        value
            .as_array()
            .is_some_and(|a| a.len() == 1 && a.iter().all(|v| v.is_string()))
    };
    let text = match protocol {
        "openai-embeddings" => input.is_string() || single_text(input),
        "cohere-embeddings" => single_text(v.at("texts")),
        "dashscope-embeddings" => {
            input.as_object().is_some_and(|o| o.iter().count() == 1)
                && (single_text(input.at("texts"))
                    || input.at("contents").as_array().is_some_and(|a| {
                        a.len() == 1
                            && a.iter().all(|x| {
                                x.as_object().is_some_and(|o| o.iter().count() == 1)
                                    && x.at("text").is_string()
                            })
                    }))
        }
        _ => false,
    };
    if stream || !text || v.at("model").as_str() != Some(model) {
        return Err(invalid());
    }
    Ok(crate::protocol::MeteredRequest {
        model_matches: true,
        output_cap: None,
    })
}
