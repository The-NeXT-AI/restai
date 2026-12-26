//! Exact, configurable video pricing and native-provider accounting proofs.
//! No transport, account ledger, model catalogue or provider price assumptions.
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
mod itemized;
pub use itemized::{VideoSale, VideoTariff};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoProvider {
    Openai,
    Veo,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VideoRate {
    /// OpenAI size (e.g. 720x1280), or Veo resolution (e.g. 720p).
    pub resolution: String,
    /// None means the model fixes audio; Some requires an explicit matching flag.
    pub audio: Option<bool>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub per_second: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VideoPricing {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tariff: Option<Box<VideoTariff>>,
    pub model: String,
    pub provider: VideoProvider,
    pub currency: String,
    pub price_version: u64,
    pub max_seconds: u64,
    pub max_videos: u32,
    pub rates: Vec<VideoRate>,
    /// Enable only when the supplier contract guarantees failed jobs are free.
    #[serde(default)]
    pub refund_failed: bool,
    /// Enable only when a definitive HTTP rejection is contractually free.
    #[serde(default)]
    pub refund_rejected: bool,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VideoQuote {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sale: Option<Box<VideoSale>>,
    pub model: String,
    pub provider: VideoProvider,
    pub currency: String,
    pub price_version: u64,
    pub seconds: u64,
    pub count: u32,
    pub rate: VideoRate,
    pub refund_failed: bool,
    pub refund_rejected: bool,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoState {
    Pending,
    Completed,
    Failed,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VideoResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Box<super::rating::VideoFacts>>,
    /// Full native operation name for Veo, safe single-segment ID for OpenAI.
    pub resource: String,
    pub state: VideoState,
    pub seconds: Option<u64>,
    pub count: u32,
    pub resolution: Option<String>,
}
fn invalid() -> Error {
    Error::Invalid("unsupported or unbounded paid video request".into())
}
fn protocol() -> Error {
    Error::Protocol("untrusted video task result".into())
}
fn fields(v: &Value, allowed: &[&str]) -> Result<()> {
    let map = v.as_object().ok_or_else(invalid)?;
    if map.keys().any(|k| !allowed.contains(&k.as_str())) {
        return Err(invalid());
    }
    Ok(())
}
fn integer(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| {
        v.as_str()
            .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|s| s.parse().ok())
    })
}
use super::rating::unit_cost as cost;
impl VideoPricing {
    pub fn validate(&self) -> Result<()> {
        if self.model.is_empty()
            || self.model.len() > 256
            || self.price_version == 0
            || self.currency.is_empty()
            || self.currency.len() > 16
            || !self.currency.bytes().all(|b| b.is_ascii_alphanumeric())
            || !(1..=600).contains(&self.max_seconds)
            || !(1..=8).contains(&self.max_videos)
            || self.rates.is_empty()
            || self.rates.len() > 64
            || (self.provider == VideoProvider::Openai && self.max_videos != 1)
        {
            return Err(Error::Config("invalid video pricing bounds".into()));
        }
        if let Some(t) = &self.tariff {
            t.validate(self)?;
        }
        for (i, r) in self.rates.iter().enumerate() {
            if r.resolution.is_empty()
                || r.resolution.len() > 64
                || self.rates[..i]
                    .iter()
                    .any(|old| old.resolution == r.resolution && old.audio == r.audio)
                || (self.provider == VideoProvider::Openai && r.audio.is_some())
            {
                return Err(Error::Config(
                    "invalid/duplicate video price dimension".into(),
                ));
            }
            if self.tariff.is_some() {
                if !r.per_second.is_empty() {
                    return Err(invalid());
                }
            } else {
                cost(&r.per_second, self.max_seconds * u64::from(self.max_videos))?;
            }
        }
        Ok(())
    }
    pub fn quote_dimensions(
        &self,
        seconds: u64,
        count: u32,
        resolution: &str,
        audio: Option<bool>,
    ) -> Result<VideoQuote> {
        self.validate()?;
        if seconds == 0 || seconds > self.max_seconds || count == 0 || count > self.max_videos {
            return Err(invalid());
        }
        let rate = self
            .rates
            .iter()
            .find(|r| r.resolution == resolution && r.audio == audio)
            .ok_or_else(invalid)?
            .clone();
        Ok(VideoQuote {
            sale: self.tariff.as_deref().map(|t| {
                Box::new(VideoSale {
                    tariff: t.clone(),
                    has_reference: false,
                    input_images: 0,
                })
            }),
            model: self.model.clone(),
            provider: self.provider,
            currency: self.currency.clone(),
            price_version: self.price_version,
            seconds,
            count,
            rate,
            refund_failed: self.refund_failed,
            refund_rejected: self.refund_rejected,
        })
    }
    pub fn quote_request(&self, v: &Value) -> Result<VideoQuote> {
        let mut quote = match self.provider {
            VideoProvider::Openai => {
                fields(
                    v,
                    &["model", "prompt", "seconds", "size", "input_reference"],
                )?;
                if !v["prompt"].is_string() {
                    return Err(invalid());
                }
                self.quote_dimensions(
                    integer(&v["seconds"]).ok_or_else(invalid)?,
                    1,
                    v["size"].as_str().ok_or_else(invalid)?,
                    None,
                )
            }
            VideoProvider::Veo => {
                fields(v, &["instances", "parameters"])?;
                let instances = v["instances"]
                    .as_array()
                    .filter(|a| a.len() == 1)
                    .ok_or_else(invalid)?;
                fields(
                    &instances[0],
                    &["prompt", "image", "lastFrame", "referenceImages", "video"],
                )?;
                let p = &v["parameters"];
                fields(
                    p,
                    &[
                        "durationSeconds",
                        "sampleCount",
                        "resolution",
                        "generateAudio",
                        "aspectRatio",
                        "negativePrompt",
                        "personGeneration",
                        "seed",
                        "enhancePrompt",
                    ],
                )?;
                let audio = match p.get("generateAudio") {
                    None => None,
                    Some(v) => Some(v.as_bool().ok_or_else(invalid)?),
                };
                let count = u32::try_from(integer(&p["sampleCount"]).ok_or_else(invalid)?)
                    .map_err(|_| invalid())?;
                self.quote_dimensions(
                    integer(&p["durationSeconds"]).ok_or_else(invalid)?,
                    count,
                    p["resolution"].as_str().ok_or_else(invalid)?,
                    audio,
                )
            }
        }?;
        if let Some(sale) = &mut quote.sale {
            sale.bind(self.provider, v)?;
        }
        Ok(quote)
    }
}
impl VideoQuote {
    pub fn reserved_peta(&self) -> Result<u128> {
        if let Some(sale) = &self.sale {
            return sale.reserve(self);
        }
        cost(
            &self.rate.per_second,
            self.seconds
                .checked_mul(u64::from(self.count))
                .ok_or(Error::Limit("video units overflow"))?,
        )
    }
    pub(super) fn completed_seconds(&self, r: &VideoResult) -> Result<u64> {
        let seconds = r.seconds.unwrap_or(self.seconds);
        if r.state != VideoState::Completed
            || seconds == 0
            || seconds > self.seconds
            || r.count == 0
            || r.count > self.count
            || r.resolution
                .as_ref()
                .is_some_and(|s| *s != self.rate.resolution)
            || (self.provider == VideoProvider::Openai
                && (r.seconds.is_none() || r.resolution.is_none()))
        {
            return Err(protocol());
        }
        Ok(seconds)
    }

    pub fn charge(&self, r: &VideoResult) -> Result<Option<u128>> {
        Ok(self.settle(r)?.map(|c| c.peta))
    }

    pub fn settle(&self, r: &VideoResult) -> Result<Option<super::rating::Charge>> {
        if let Some(sale) = &self.sale
            && r.state == VideoState::Completed
        {
            return sale.settle(self, r);
        }
        Ok(self.legacy_charge(r)?.map(|peta| super::rating::Charge {
            peta,
            statement: None,
        }))
    }

    fn legacy_charge(&self, r: &VideoResult) -> Result<Option<u128>> {
        match r.state {
            VideoState::Pending => Ok(None),
            VideoState::Failed => Ok(self.refund_failed.then_some(0)),
            VideoState::Completed => {
                let seconds = self.completed_seconds(r)?;
                Ok(Some(cost(
                    &self.rate.per_second,
                    seconds
                        .checked_mul(u64::from(r.count))
                        .ok_or_else(protocol)?,
                )?))
            }
        }
    }
}
impl VideoResult {
    pub fn decode(provider: VideoProvider, model: &str, v: &Value) -> Result<Self> {
        let out = match provider {
            VideoProvider::Openai => {
                if v.get("model").is_some_and(|m| m.as_str() != Some(model)) {
                    return Err(protocol());
                }
                let state = match v["status"].as_str() {
                    Some("queued" | "in_progress") => VideoState::Pending,
                    Some("completed") => VideoState::Completed,
                    Some("failed") => VideoState::Failed,
                    _ => return Err(protocol()),
                };
                Self {
                    usage: None,
                    resource: v["id"].as_str().ok_or_else(protocol)?.into(),
                    state,
                    seconds: integer(&v["seconds"]),
                    count: 1,
                    resolution: v["size"].as_str().map(str::to_owned),
                }
            }
            VideoProvider::Veo => {
                let resource = v["name"].as_str().ok_or_else(protocol)?.to_owned();
                if v.get("done").is_some_and(|d| !d.is_boolean()) {
                    return Err(protocol());
                }
                if v["done"] == true {
                    if let Some(error) = v.get("error").filter(|e| !e.is_null()) {
                        if error["code"].as_u64().is_none_or(|n| n == 0)
                            || !error["message"].is_string()
                        {
                            return Err(protocol());
                        }
                        Self {
                            usage: None,
                            resource,
                            state: VideoState::Failed,
                            seconds: None,
                            count: 0,
                            resolution: None,
                        }
                    } else {
                        let response = &v["response"];
                        let samples = response
                            .pointer("/generateVideoResponse/generatedSamples")
                            .or_else(|| response.get("generatedVideos"))
                            .and_then(Value::as_array)
                            .ok_or_else(protocol)?;
                        if samples.len() > 8
                            || samples.iter().any(|s| {
                                s["video"]["uri"]
                                    .as_str()
                                    .is_none_or(|uri| uri.is_empty() || uri.len() > 8192)
                            })
                        {
                            return Err(protocol());
                        }
                        if samples.is_empty()
                            && response
                                .pointer("/generateVideoResponse/raiMediaFilteredCount")
                                .and_then(Value::as_u64)
                                .is_none_or(|n| n == 0)
                        {
                            return Err(protocol());
                        }
                        Self {
                            usage: None,
                            resource,
                            state: if samples.is_empty() {
                                VideoState::Failed
                            } else {
                                VideoState::Completed
                            },
                            seconds: None,
                            count: samples.len() as u32,
                            resolution: None,
                        }
                    }
                } else {
                    Self {
                        usage: None,
                        resource,
                        state: VideoState::Pending,
                        seconds: None,
                        count: 0,
                        resolution: None,
                    }
                }
            }
        };
        let id = out.resource.rsplit('/').next().unwrap_or("");
        if id.is_empty()
            || id.len() > 256
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            || (provider == VideoProvider::Openai && out.resource != id)
            || out.resource.len() > 1024
        {
            return Err(protocol());
        }
        Ok(out)
    }
    pub fn id(&self) -> &str {
        self.resource
            .rsplit('/')
            .next()
            .expect("validated resource")
    }
}
