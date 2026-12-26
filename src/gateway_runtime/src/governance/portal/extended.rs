//! Explicit v3 capabilities. No optional estimate is ever promoted to a debit.
use super::*;
use crate::billing::{
    rating::{Profile, Tariff},
    video::{VideoPricing, VideoProvider, VideoRate, VideoTariff},
};
use serde_json::{Value, json};

pub(super) const PROFILES: &[&str] = &[
    "moderation-request-v1",
    "rerank-tokens-v1",
    "rerank-search-v1",
    "jev-input-v1",
    "clairic-input-v1",
    "speech-tokens-ws-v1",
    "video-total-v1",
    "video-reference-v1",
    "video-mixed-v1",
    "video-tokens-v1",
];

pub(super) fn video(name: &str) -> Option<Profile> {
    Some(match name {
        "video-total-v1" => Profile::VideoTotal,
        "video-reference-v1" => Profile::VideoReference,
        "video-mixed-v1" => Profile::VideoMixed,
        "video-tokens-v1" => Profile::VideoTokens,
        _ => return None,
    })
}
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct Limits {
    decision: Option<crate::access::DecisionLimits>,
    served_model: Option<String>,
    max_units: Option<u64>,
    max_output_ms: Option<u64>,
    max_input_ms: Option<u64>,
    max_images: Option<u64>,
}

fn limits(p: &MeteredPlan) -> Result<Limits> {
    serde_json::from_value(p.limits.clone().ok_or_else(unavailable)?).map_err(|_| unavailable())
}
fn decision(name: &str) -> Option<Profile> {
    match name {
        "jev-input-v1" => Some(Profile::Jev),
        "clairic-input-v1" => Some(Profile::Clairic),
        _ => None,
    }
}
fn tariff(p: &MeteredPlan, profile: Profile, l: &Limits, version: u64) -> Tariff {
    Tariff {
        version,
        profile,
        currency: p.currency.clone(),
        components: p.components.clone(),
        served_model: l.served_model.clone(),
    }
}
pub(super) fn validate(name: &str, p: &MeteredPlan, version: &str) -> Result<()> {
    if !PROFILES.contains(&name)
        || matches!(
            name,
            "moderation-request-v1" | "rerank-tokens-v1" | "rerank-search-v1"
        )
    {
        return if p.limits.is_some() {
            Err(unavailable())
        } else {
            Ok(())
        };
    }
    let l = limits(p)?;
    if p.components
        .iter()
        .any(|c| c.scope != "request" || c.max_assets != 1)
        || l.served_model
            .as_ref()
            .is_some_and(|s| s.is_empty() || s.len() > 256)
    {
        return Err(unavailable());
    }
    if let Some(profile) = video(name) {
        if l.max_units.is_some()
            || l.decision.is_some()
            || l.max_output_ms
                .is_none_or(|v| v == 0 || v > 600000 || v % 1000 != 0)
            || l.max_input_ms.unwrap_or(0) > 600000
            || l.max_images.unwrap_or(0) > 4096
            || profile != Profile::VideoMixed && l.max_images.unwrap_or(0) != 0
            || profile == Profile::VideoTokens && l.max_input_ms.unwrap_or(0) != 0
        {
            return Err(unavailable());
        }
        tariff(p, profile, &l, version.parse().map_err(|_| unavailable())?).compile()?;
        return Ok(());
    }
    if l.max_input_ms.is_some() || l.max_output_ms.is_some() || l.max_images.is_some() {
        return Err(unavailable());
    }
    if let Some(profile) = decision(name) {
        let bounds = l.decision.ok_or_else(unavailable)?;
        bounds.validate(profile)?;
        if bounds.max_request_bytes > 33554432
            || bounds.max_items > 65536
            || l.max_units.is_some()
            || p.components.iter().any(|c| {
                c.meter == "usage.output.tokens"
                    && (c.minimum != "0"
                        || c.quantum != "1"
                        || c.rates
                            .iter()
                            .any(|r| crate::billing::metering::peta(&r.amount).ok() != Some(0)))
            })
        {
            return Err(unavailable());
        }
    } else if l.decision.is_some()
        || l.served_model.is_some()
        || l.max_units.is_none_or(|n| n == 0 || n > 1_000_000_000)
    {
        return Err(unavailable());
    }
    Ok(())
}
pub(super) fn video_request(m: &Model, protocol: &str, bytes: &[u8]) -> Result<Value> {
    let p = m.metered_plan.as_ref().ok_or_else(denied)?;
    let l = limits(p)?;
    let profile = video(m.metering_profile.as_deref().unwrap_or("")).ok_or_else(denied)?;
    let mut v = crate::json::with_slice(bytes, |v| {
        crate::json::validate_unique(v)?;
        Ok(v.to_owned())
    })?;
    // Veo uses the path to select the model. Mirror the catalog rewrite,
    // retaining the original client bytes for task idempotency.
    if protocol == "veo-videos" {
        v.as_object_mut().ok_or_else(denied)?.remove("model");
    }
    let (provider, resolution, audio) = match protocol {
        "openai-videos" => (VideoProvider::Openai, v["size"].as_str(), None),
        "veo-videos" => (
            VideoProvider::Veo,
            v["parameters"]["resolution"].as_str(),
            v["parameters"]["generateAudio"].as_bool(),
        ),
        _ => return Err(denied()),
    };
    // Reuse the native request validator. The actual hold is the whole v3 grant.
    let version = m.price_version.parse().map_err(|_| denied())?;
    let price = VideoPricing {
        model: m.model.clone(),
        provider,
        currency: p.currency.clone(),
        price_version: version,
        max_seconds: l.max_output_ms.ok_or_else(denied)? / 1000,
        max_videos: 1,
        refund_failed: false,
        refund_rejected: false,
        rates: vec![VideoRate {
            resolution: resolution.ok_or_else(denied)?.into(),
            audio,
            per_second: String::new(),
        }],
        tariff: Some(Box::new(VideoTariff {
            price: tariff(p, profile, &l, version),
            max_input_ms: l.max_input_ms.unwrap_or(0),
        })),
    };
    let q = price.quote_request(&v)?;
    q.reserved_peta()?;
    let sale = q.sale.ok_or_else(denied)?;
    if profile == Profile::VideoMixed && sale.input_images > l.max_images.unwrap_or(0) {
        return Err(denied());
    }
    let mut request = json!({"output_ms":q.seconds*1000,"input_images":sale.input_images,
        "has_reference":sale.has_reference,"resolution":q.rate.resolution});
    if let Some(audio) = audio {
        request["audio"] = audio.into();
    }
    Ok(request)
}

impl Ticket {
    pub(crate) fn check_decision(
        &self,
        chain: &crate::buffer::BufferChain,
        model: &str,
        headers: &http::HeaderMap,
        multipart: Option<&str>,
    ) -> Result<()> {
        let Some(r) = &self.reservation else {
            return Ok(());
        };
        let profile =
            decision(r.model.metering_profile.as_deref().unwrap_or("")).ok_or_else(denied)?;
        let p = r.model.metered_plan.as_ref().ok_or_else(denied)?;
        limits(p)?
            .decision
            .ok_or_else(denied)?
            .check_request(chain, model, profile, headers, multipart)?;
        Ok(())
    }
    pub(crate) fn speech_tokens(&self) -> bool {
        self.reservation
            .as_ref()
            .is_some_and(|r| r.model.metering_profile.as_deref() == Some("speech-tokens-ws-v1"))
    }
    pub(super) fn token_pair(&mut self, record: BillingRecord) -> Result<()> {
        let r = self.reservation.as_ref().ok_or_else(denied)?;
        let p = r.model.metered_plan.as_ref().ok_or_else(denied)?;
        let served = record
            .provider_details
            .as_ref()
            .and_then(|d| d.served_model.as_deref());
        let (Some(i), Some(o), Some(total)) = (
            record.input_tokens,
            record.output_tokens,
            record.total_tokens(),
        ) else {
            return Ok(());
        };
        if record.provider_details.as_ref().is_some_and(|d| d.invalid)
            || limits(p)?
                .served_model
                .as_deref()
                .is_some_and(|s| Some(s) != served)
            || i > r.model.max_input_tokens.unwrap_or(0)
            || o > r.output_cap
        {
            self.invalidate_usage();
            return Ok(());
        }
        let mut dimensions = serde_json::Map::new();
        if let Some(s) = served {
            dimensions.insert("servedModel".into(), s.into());
        }
        let values = [("usage.input.tokens", i), ("usage.output.tokens", o)]
            .into_iter()
            .map(|(meter, n)| Measurement {
                meter: meter.into(),
                unit: "token".into(),
                quantity: Some(n.to_string()),
                asset: "request".into(),
                dimensions: dimensions.clone(),
                source: "provider".into(),
                evidence: format!("provider:total={total}"),
            })
            .collect();
        self.usage = record;
        self.finalize_evidence(Some(values))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn component(meter: &str, maximum: u64) -> Value {
        json!({
            "id":meter, "meter":meter, "unit":crate::billing::metering::unit(meter).unwrap(),
            "maximum":maximum.to_string(),"minimum":"0","quantum":"1","scope":"request","maxAssets":1,
            "rates":[{"when":{},"amount":"0.1","per":"1000"}]
        })
    }

    fn model(profile: &str, kind: &str, components: Vec<Value>, limits: Value) -> Model {
        serde_json::from_value(json!({
            "model":"test/model", "kind":kind,"unit":"multi_meter","price_version":"42",
            "metering_profile":profile, "metered_plan":{"schema":3,"currency":"USD","components":components,"limits":limits}
        })).unwrap()
    }

    #[test]
    fn decision_profiles_pin_zero_output_rate_and_reject_foreign_limits() {
        let mut m = model(
            "jev-input-v1",
            "text",
            vec![
                component("usage.input.tokens", 1000),
                component("usage.output.tokens", 50),
            ],
            json!({"decision":{"max_items":3,"max_request_bytes":4096,"max_state_question_bytes":512}}),
        );
        assert!(metering::validate_profile(&m).is_err());
        m.metered_plan.as_mut().unwrap().components[1].rates[0].amount = "0".into();
        metering::validate_profile(&m).unwrap();
        metering::operation_compatible(&m, "typesafe-systemone").unwrap();
        assert!(metering::operation_compatible(&m, "cloudflare-clairic").is_err());
        m.metering_profile = Some("clairic-input-v1".into());
        assert!(metering::validate_profile(&m).is_err());
        m.metered_plan.as_mut().unwrap().limits =
            Some(json!({"decision":{"max_items":2,"max_request_bytes":1024}}));
        metering::validate_profile(&m).unwrap();
        m.metering_profile = Some("speech-tokens-ws-v1".into());
        m.kind = "asr".into();
        assert!(metering::validate_profile(&m).is_err());
        m.metered_plan.as_mut().unwrap().limits = Some(json!({"max_units":60}));
        metering::validate_profile(&m).unwrap();
        metering::operation_compatible(&m, "dashscope-asr-ws").unwrap();
        assert!(metering::operation_compatible(&m, "dashscope-tts-ws").is_err());
    }

    #[test]
    fn video_quote_binds_reference_and_uses_the_signed_duration_bound() {
        for name in ["video-total-v1", "video-reference-v1"] {
            let mut m = model(
                name,
                "video",
                vec![component("video.billable.duration", 16000)],
                json!({"max_output_ms":8000,"max_input_ms":4000}),
            );
            metering::validate_profile(&m).unwrap();
            assert!(m.portal_video_task());
            let mut v = json!({"model":"public","instances":[{"prompt":"x","video":{"uri":"ref"}}],
                "parameters":{"durationSeconds":8,"sampleCount":1,"resolution":"720p","generateAudio":false}});
            let quote = |m: &Model, v: &Value| {
                video_request(m, "veo-videos", &serde_json::to_vec(v).unwrap())
            };
            assert_eq!(
                quote(&m, &v).unwrap(),
                json!({"has_reference":true,"output_ms":8000,"input_images":0,"resolution":"720p","audio":false})
            );
            v["parameters"]["durationSeconds"] = 9.into();
            assert!(quote(&m, &v).is_err());
            v["parameters"]["durationSeconds"] = 8.into();
            v["parameters"]["sampleCount"] = 2.into();
            assert!(quote(&m, &v).is_err());
            v["parameters"]["sampleCount"] = 1.into();
            m.metered_plan.as_mut().unwrap().limits = Some(json!({"max_output_ms":8000}));
            assert!(quote(&m, &v).is_err());
        }
    }
}
