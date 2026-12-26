//! Options with a narrower intersection than temperature/top_p.
//! Check decoded and externally constructed canonical requests at the wire boundary.
use super::{GenerateRequest, request_support::*};
use crate::{Error, Result, json::Ref};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GenerationOptions {
    pub seed: Option<i64>,
    /// Some(0) requests the selected token only, without alternatives.
    pub top_logprobs: Option<u8>,
    pub top_k: Option<u32>,
    pub frequency_penalty: Option<f64>,
    pub presence_penalty: Option<f64>,
    pub safety_settings: Vec<SafetySetting>,
    pub labels: BTreeMap<String, String>,
    pub google_tier: Option<String>,
    pub disable_cache_writes: bool,
    pub disable_storage: bool,
    pub stream_function_call_arguments: bool,
}

/// Category and threshold use the Interactions spelling. BLOCK_NONE has no
/// Interactions equivalent and must never be rewritten to OFF.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SafetySetting {
    pub category: String,
    pub threshold: String,
    #[serde(default)]
    pub method: Option<String>,
}

impl GenerationOptions {
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }

    fn check(&self, target: &str) -> Result<()> {
        let google = matches!(target, "gemini" | "gemini-interactions");
        if let Some(n) = self.top_logprobs {
            if n > 20 {
                return Err(Error::Invalid("top_logprobs must be 0 to 20".into()));
            }
            if !matches!(target, "openai" | "openai-responses") {
                return Err(unsupported(
                    "token probabilities require a compatible OpenAI target",
                ));
            }
        }
        if let Some(seed) = self.seed {
            if !google && target != "openai" {
                return Err(unsupported("seed has no target equivalent"));
            }
            if google && i32::try_from(seed).is_err() {
                return Err(Error::Invalid("Google seed must fit int32".into()));
            }
        }
        if let Some(k) = self.top_k {
            if !matches!(target, "gemini" | "anthropic") {
                return Err(unsupported("top_k has no target equivalent"));
            }
            if k == 0 || k > i32::MAX as u32 {
                return Err(Error::Invalid("top_k must be a positive int32".into()));
            }
        }
        for penalty in [self.presence_penalty, self.frequency_penalty]
            .into_iter()
            .flatten()
        {
            if !(-2.0..=2.0).contains(&penalty) {
                return Err(Error::Invalid("penalty must be between -2 and 2".into()));
            }
            if penalty != 0.0 && !matches!(target, "gemini" | "openai") {
                return Err(unsupported("sampling penalties have no target equivalent"));
            }
        }
        if !google
            && (!self.safety_settings.is_empty()
                || self
                    .google_tier
                    .as_deref()
                    .is_some_and(|tier| tier != "standard")
                || !self.labels.is_empty()
                || self.disable_cache_writes)
        {
            return Err(unsupported(
                "Google safety settings, labels, cache or tier require a Google target",
            ));
        }
        if self.stream_function_call_arguments
            && !matches!(
                target,
                "gemini-interactions" | "openai" | "openai-responses" | "anthropic"
            )
        {
            return Err(unsupported(
                "stream_function_call_arguments requires Interactions",
            ));
        }
        if self
            .google_tier
            .as_deref()
            .is_some_and(|t| !matches!(t, "standard" | "priority" | "flex"))
        {
            return Err(Error::Invalid("invalid Google service tier".into()));
        }
        let label = |s: &str| {
            s.chars().count() <= 63
                && s.chars().all(|c| {
                    c.is_lowercase()
                        || (c.is_alphabetic() && !c.is_uppercase())
                        || c.is_numeric()
                        || matches!(c, '_' | '-')
                })
        };
        if self.labels.len() > 64
            || self
                .labels
                .iter()
                .any(|(k, v)| !k.starts_with(char::is_alphabetic) || !label(k) || !label(v))
        {
            return Err(Error::Invalid("invalid Google labels".into()));
        }
        for (pos, setting) in self.safety_settings.iter().enumerate() {
            if !matches!(
                setting.category.as_str(),
                "hate_speech"
                    | "dangerous_content"
                    | "harassment"
                    | "sexually_explicit"
                    | "jailbreak"
            ) || !matches!(
                setting.threshold.as_str(),
                "block_low_and_above"
                    | "block_medium_and_above"
                    | "block_only_high"
                    | "off"
                    | "block_none"
            ) || !matches!(
                setting.method.as_deref(),
                None | Some("probability" | "severity")
            ) {
                return Err(unsupported("unmapped Google safety setting"));
            }
            if self.safety_settings[..pos]
                .iter()
                .any(|s| s.category == setting.category)
            {
                return Err(Error::Invalid("duplicate safety category".into()));
            }
            if (target == "gemini" && setting.method.as_deref() == Some("severity"))
                || (target == "gemini-interactions" && setting.threshold == "block_none")
            {
                return Err(unsupported(
                    "target cannot preserve safety blocking semantics",
                ));
            }
        }
        Ok(())
    }
}

pub(super) fn decode(v: Ref<'_>, source: &str) -> Result<GenerationOptions> {
    let gemini = source == "gemini";
    let interactions = source == "gemini-interactions";
    let g = match source {
        "gemini" => v.at("generationConfig"),
        "gemini-interactions" => v.at("generation_config"),
        _ => v,
    };
    let (m, key, text) = match source {
        "gemini" => (g, "responseModalities", "TEXT"),
        "gemini-interactions" => (v, "response_modalities", "text"),
        _ => (v, "modalities", "text"),
    };
    if m.get(key)
        .is_some_and(|a| !a.is_null() && a.to_owned() != json!([text]))
    {
        return Err(unsupported(
            "non-text output requires a native or media route",
        ));
    }
    let names = |camel, snake| if gemini { camel } else { snake };
    let mut options = GenerationOptions {
        seed: g
            .get("seed")
            .filter(|n| !n.is_null())
            .map(|n| {
                n.to_owned()
                    .as_i64()
                    .ok_or_else(|| Error::Invalid("seed must be an integer".into()))
            })
            .transpose()?,
        top_k: opt_u64(g, names("topK", "top_k"))?
            .map(|n| u32::try_from(n).map_err(|_| Error::Invalid("invalid top_k".into())))
            .transpose()?,
        frequency_penalty: opt_f64(g, names("frequencyPenalty", "frequency_penalty"))?,
        presence_penalty: opt_f64(g, names("presencePenalty", "presence_penalty"))?,
        ..Default::default()
    };
    if gemini || interactions {
        if gemini
            && (opt_bool(v, "store")? == Some(true)
                || opt_bool(g, "responseLogprobs")? == Some(true)
                || opt_u64(g, "logprobs")?.unwrap_or(0) != 0)
        {
            return Err(unsupported(
                "Google logging and log probabilities require native GenerateContent",
            ));
        }
        options.disable_storage = opt_bool(v, "store")? == Some(false);
        if interactions {
            options.stream_function_call_arguments =
                opt_bool(g, "stream_function_call_arguments")?.unwrap_or(false);
        }
        if let Some(labels) = v.get("labels").filter(|x| !x.is_null()) {
            options.labels = serde_json::from_value(labels.to_owned())
                .map_err(|_| Error::Invalid("labels must be a string map".into()))?;
        }
        let tier = names("serviceTier", "service_tier");
        if !v.at(tier).is_null() && !(gemini && v.at(tier) == "unspecified") {
            options.google_tier = Some(string(v, tier)?);
        }
        if let Some(cache) = v
            .get(names("cacheControl", "cache_control"))
            .filter(|x| !x.is_null())
        {
            if !(interactions && cache == "off") {
                allowed(cache, &["mode"])?;
                if cache.at("mode") != names("OFF", "off") {
                    return Err(unsupported("unknown Google cache control"));
                }
            }
            options.disable_cache_writes = true;
        }
        if let Some(settings) = v
            .get(names("safetySettings", "safety_settings"))
            .filter(|x| !x.is_null())
        {
            for item in settings
                .as_array()
                .ok_or_else(|| Error::Invalid("safety settings must be an array".into()))?
                .iter()
            {
                let setting = if gemini {
                    allowed(item, &["category", "threshold"])?;
                    let category = string(item, "category")?;
                    let threshold = string(item, "threshold")?;
                    if category != category.to_ascii_uppercase()
                        || threshold != threshold.to_ascii_uppercase()
                    {
                        return Err(Error::Invalid("invalid GenerateContent safety enum".into()));
                    }
                    SafetySetting {
                        category: category
                            .strip_prefix("HARM_CATEGORY_")
                            .ok_or_else(|| unsupported("unknown harm category"))?
                            .to_ascii_lowercase(),
                        threshold: threshold.to_ascii_lowercase(),
                        method: None,
                    }
                } else {
                    allowed(item, &["type", "threshold", "method"])?;
                    SafetySetting {
                        category: string(item, "type")?,
                        threshold: string(item, "threshold")?,
                        method: item
                            .get("method")
                            .map(|_| string(item, "method"))
                            .transpose()?,
                    }
                };
                options.safety_settings.push(setting);
            }
        }
    }
    if matches!(source, "openai" | "openai-responses") {
        let top = opt_u64(v, "top_logprobs")?;
        let requested = if source == "openai" {
            let enabled = opt_bool(v, "logprobs")?.unwrap_or(false);
            if !enabled && top.is_some() {
                return Err(Error::Invalid("top_logprobs requires logprobs=true".into()));
            }
            enabled
        } else {
            let include = v
                .get("include")
                .filter(|a| !a.is_null())
                .map(|a| {
                    a.as_array()
                        .ok_or_else(|| Error::Invalid("include must be an array".into()))
                })
                .transpose()?;
            if include.is_some_and(|a| a.iter().any(|item| item != "message.output_text.logprobs"))
            {
                return Err(unsupported("additional output requires native Responses"));
            }
            include.is_some_and(|a| !a.is_empty()) || top.unwrap_or(0) > 0
        };
        if requested {
            options.top_logprobs = Some(
                u8::try_from(top.unwrap_or(0))
                    .map_err(|_| Error::Invalid("invalid top_logprobs".into()))?,
            );
        }
    }
    options.check(source)?;
    Ok(options)
}

pub(super) fn write(r: &GenerateRequest, target: &str, v: &mut Value) -> Result<()> {
    if !matches!(target, "openai" | "openai-responses")
        && let Some(options) = &r.openai_options
    {
        let options = Ref::Compat(options);
        allowed(
            options,
            &["stream_options", "store", "service_tier", "metadata"],
        )?;
        if opt_bool(options, "store")? == Some(true) {
            return Err(unsupported("stored output requires native OpenAI"));
        }
        if target == "gemini" && options.at("store").as_bool() == Some(false) {
            v["store"] = json!(false);
        }
        if !options.at("service_tier").is_null() {
            match (options.at("service_tier").as_str(), target) {
                (Some("auto"), "anthropic") => v["service_tier"] = json!("auto"),
                (Some("auto"), _) => {}
                (Some("default"), "anthropic") => v["service_tier"] = json!("standard_only"),
                (Some("default"), "gemini") => v["serviceTier"] = json!("standard"),
                (Some("default"), "gemini-interactions") => v["service_tier"] = json!("standard"),
                _ => {
                    return Err(unsupported(
                        "nonstandard service tier requires an OpenAI target",
                    ));
                }
            }
        }
        if let Some(metadata) = options.get("metadata") {
            allowed(metadata, &["user_id"])?;
            if !metadata.at("user_id").is_null() {
                if target != "anthropic" {
                    return Err(unsupported("target cannot preserve user metadata"));
                }
                let user_id = string(metadata, "user_id")?;
                if user_id.chars().count() > 512 {
                    return Err(Error::Invalid("metadata.user_id too long".into()));
                }
                v["metadata"] = json!({"user_id":user_id});
            }
        }
    }
    let opts = &r.generation_options;
    if opts.is_empty() {
        return Ok(());
    }
    opts.check(target)?;
    if opts.disable_storage && target != "anthropic" {
        v["store"] = json!(false);
    }
    if let Some(n) = opts.top_logprobs {
        v["top_logprobs"] = json!(n);
        if target == "openai" {
            v["logprobs"] = json!(true);
        } else {
            v["include"] = json!(["message.output_text.logprobs"]);
        }
    }
    let gemini = target == "gemini";
    let interactions = target == "gemini-interactions";
    let names = |camel, snake| if gemini { camel } else { snake };
    if !opts.labels.is_empty() {
        v["labels"] = json!(opts.labels);
    }
    if let Some(tier) = &opts.google_tier {
        if r.openai_options
            .as_ref()
            .is_some_and(|o| !o["service_tier"].is_null())
        {
            return Err(Error::Invalid("conflicting provider service tiers".into()));
        }
        v[names("serviceTier", "service_tier")] = match target {
            "anthropic" => json!("standard_only"),
            "openai" | "openai-responses" => json!("default"),
            _ => json!(tier),
        };
    }
    if opts.disable_cache_writes {
        v[names("cacheControl", "cache_control")] = json!({"mode":names("OFF","off")});
    }
    if !opts.safety_settings.is_empty() {
        let settings = opts
            .safety_settings
            .iter()
            .map(|s| {
                if gemini {
                    let category = format!("HARM_CATEGORY_{}", s.category.to_ascii_uppercase());
                    let threshold = s.threshold.to_ascii_uppercase();
                    json!({"category":category,"threshold":threshold})
                } else {
                    let mut setting = json!({"type":s.category,"threshold":s.threshold});
                    if let Some(method) = &s.method {
                        setting["method"] = json!(method);
                    }
                    setting
                }
            })
            .collect();
        v[names("safetySettings", "safety_settings")] = Value::Array(settings);
    }
    let g = if gemini {
        &mut v["generationConfig"]
    } else if interactions && (opts.seed.is_some() || opts.stream_function_call_arguments) {
        &mut v["generation_config"]
    } else {
        v
    };
    if let Some(seed) = opts.seed {
        g["seed"] = json!(seed);
    }
    if let Some(k) = opts.top_k {
        g[names("topK", "top_k")] = json!(k);
    }
    if interactions && opts.stream_function_call_arguments {
        g["stream_function_call_arguments"] = json!(true);
    }
    if gemini || target == "openai" {
        if let Some(p) = opts.frequency_penalty {
            g[names("frequencyPenalty", "frequency_penalty")] = json!(p);
        }
        if let Some(p) = opts.presence_penalty {
            g[names("presencePenalty", "presence_penalty")] = json!(p);
        }
    }
    Ok(())
}
