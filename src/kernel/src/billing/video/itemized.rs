//! Optional itemized sale pinned to one asynchronous task. Only the supported
//! native envelopes are decoded. Additional counters must come from the trusted
//! provider's terminal usage, never from request metadata or a media URL.
use super::*;
use crate::billing::rating::{Charge, Profile::*, Tariff, UsageFacts, VideoFacts, VideoFormula};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VideoTariff {
    pub price: Tariff,
    /// Verified supplier cap for the whole input video. Zero disables references.
    #[serde(default)]
    pub max_input_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VideoSale {
    pub tariff: VideoTariff,
    pub has_reference: bool,
    pub input_images: u64,
}

impl VideoTariff {
    pub(super) fn validate(&self, p: &VideoPricing) -> Result<()> {
        let t = &self.price;
        t.compile()?;
        if t.version != p.price_version
            || t.currency != p.currency
            || (t.profile != VideoDuration && p.max_videos != 1)
            || !matches!(
                t.profile,
                VideoDuration | VideoTotal | VideoReference | VideoMixed | VideoTokens
            )
            || (self.max_input_ms > 0
                && !matches!(t.profile, VideoTotal | VideoReference | VideoMixed))
        {
            return Err(invalid());
        }
        let output = p.max_seconds * 1000;
        for c in &t.components {
            let maximum = c.maximum.parse::<u64>().map_err(|_| invalid())?;
            let min_cap = match c.meter.as_str() {
                "video.input.duration" => self.max_input_ms,
                "video.output.duration" => {
                    output
                        * if c.scope == "asset" {
                            1
                        } else {
                            u64::from(p.max_videos)
                        }
                }
                "video.billable.duration" => self.formula().milliseconds(
                    self.max_input_ms,
                    output,
                    self.max_input_ms != 0,
                )?,
                "image.input.count" => 1,
                "video.output.tokens" if c.minimum == "0" && c.quantum == "1" => 1,
                _ => return Err(invalid()),
            };
            if maximum < min_cap || c.max_assets < p.max_videos as usize || c.max_assets > 8 {
                return Err(invalid());
            }
            // Every permitted resolution/audio pair must select one rate at admission.
            for rate in &p.rates {
                let covered = |mode: &str| {
                    c.rates.iter().any(|r| {
                        r.when.iter().all(|(key, v)| match key.as_str() {
                            "resolution" => v.as_str() == Some(&rate.resolution),
                            "audio" => v.as_bool() == rate.audio,
                            "mode" => v.as_str() == Some(mode),
                            _ => false,
                        })
                    })
                };
                if !covered("standard")
                    || (self.max_input_ms > 0
                        && p.provider == VideoProvider::Veo
                        && !covered("reference"))
                {
                    return Err(invalid());
                }
            }
        }
        Ok(())
    }

    fn formula(&self) -> VideoFormula {
        if self.price.profile == VideoReference {
            VideoFormula::Reference
        } else {
            VideoFormula::Total
        }
    }

    fn maximum(&self, meter: &str) -> Result<u64> {
        self.price
            .components
            .iter()
            .find(|c| c.meter == meter)
            .and_then(|c| c.maximum.parse().ok())
            .ok_or_else(invalid)
    }
}

impl VideoPricing {
    /// Check the grant against the highest applicable rate, including references
    /// and every permitted input image. Individual holds only use bound inputs.
    pub fn maximum_reservation(&self, rate: &VideoRate) -> Result<u128> {
        let mut q = self.quote_dimensions(
            self.max_seconds,
            self.max_videos,
            &rate.resolution,
            rate.audio,
        )?;
        let standard = q.reserved_peta()?;
        if let Some(sale) = &mut q.sale {
            sale.has_reference =
                self.provider == VideoProvider::Veo && sale.tariff.max_input_ms != 0;
            if sale.tariff.price.profile == VideoMixed {
                sale.input_images = if self.provider == VideoProvider::Openai {
                    1
                } else {
                    sale.tariff.maximum("image.input.count")?
                };
            }
        }
        // The rate without a reference may be higher despite the shorter duration.
        Ok(standard.max(q.reserved_peta()?))
    }

    /// Rebuild a historical quote from its boot price book and bound inputs.
    pub fn verify_quote(&self, quote: &VideoQuote) -> Result<()> {
        let mut expected = self.quote_dimensions(
            quote.seconds,
            quote.count,
            &quote.rate.resolution,
            quote.rate.audio,
        )?;
        if let (Some(sale), Some(bound)) = (&mut expected.sale, &quote.sale) {
            if bound.has_reference
                && (sale.tariff.max_input_ms == 0 || self.provider != VideoProvider::Veo)
                || self.provider == VideoProvider::Openai && bound.input_images > 1
                || matches!(sale.tariff.price.profile, VideoDuration | VideoTokens)
                    && bound.input_images != 0
            {
                return Err(invalid());
            }
            sale.has_reference = bound.has_reference;
            sale.input_images = bound.input_images;
        }
        if &expected != quote {
            return Err(invalid());
        }
        Ok(())
    }
}

impl VideoSale {
    pub(super) fn bind(&mut self, provider: VideoProvider, v: &Value) -> Result<()> {
        if !matches!(
            self.tariff.price.profile,
            VideoTotal | VideoReference | VideoMixed
        ) {
            return Ok(());
        }
        match provider {
            VideoProvider::Openai => {
                self.input_images = u64::from(v.get("input_reference").is_some());
            }
            VideoProvider::Veo => {
                let source = &v["instances"][0];
                self.has_reference = source.get("video").is_some();
                let references = match source.get("referenceImages") {
                    None => 0,
                    Some(items) => items.as_array().ok_or_else(invalid)?.len() as u64,
                };
                self.input_images = references
                    + u64::from(source.get("image").is_some())
                    + u64::from(source.get("lastFrame").is_some());
            }
        }
        if self.has_reference && self.tariff.max_input_ms == 0
            || self.tariff.price.profile == VideoMixed
                && self.input_images > self.tariff.maximum("image.input.count")?
        {
            return Err(invalid());
        }
        Ok(())
    }

    pub(super) fn reserve(&self, q: &VideoQuote) -> Result<u128> {
        let t = &self.tariff;
        if t.price.version != q.price_version
            || t.price.currency != q.currency
            || !q.rate.per_second.is_empty()
        {
            return Err(invalid());
        }
        let input = if self.has_reference {
            t.max_input_ms
        } else {
            0
        };
        let output = q.seconds.checked_mul(1000).ok_or_else(invalid)?;
        let mut facts = VideoFacts {
            output_ms: Some(output),
            output_count: Some(q.count),
            resolution: Some(q.rate.resolution.clone()),
            audio: q.rate.audio,
            served_model: t.price.served_model.clone(),
            ..Default::default()
        };
        match t.price.profile {
            VideoDuration => {}
            VideoTokens => facts.billed_tokens = Some(q.token_bound()?),
            VideoTotal | VideoReference | VideoMixed => {
                facts.input_ms = Some(input);
                facts.has_reference = Some(self.has_reference);
                facts.input_images = Some(self.input_images);
                if t.price.profile != VideoMixed {
                    facts.billed_ms = Some(t.formula().milliseconds(
                        input,
                        output,
                        self.has_reference,
                    )?);
                }
            }
            _ => return Err(invalid()),
        }
        Ok(t.price.compile()?.settle(UsageFacts::Video(&facts))?.peta)
    }

    pub(super) fn settle(&self, q: &VideoQuote, r: &VideoResult) -> Result<Option<Charge>> {
        let t = &self.tariff.price;
        let mut facts = VideoFacts::completed(q, r)?;
        let extra = r.usage.as_deref();
        facts.served_model = extra.and_then(|v| v.served_model.clone());
        if t.served_model.is_some() && t.served_model != facts.served_model {
            return Ok(None);
        }
        match t.profile {
            VideoDuration => {}
            VideoTokens => {
                let Some(n) = extra.and_then(|v| v.billed_tokens) else {
                    return Ok(None);
                };
                facts.billed_tokens = Some(n);
            }
            VideoTotal | VideoReference | VideoMixed => {
                let Some(proof) = extra else { return Ok(None) };
                let (Some(input), Some(output)) = (proof.input_ms, proof.output_ms) else {
                    return Ok(None);
                };
                if input > self.tariff.max_input_ms
                    || (input != 0) != self.has_reference
                    || output == 0
                    || output > facts.output_ms.ok_or_else(protocol)?
                    || r.seconds.is_some() && Some(output) != facts.output_ms
                    || proof.has_reference.is_some_and(|b| b != self.has_reference)
                {
                    return Err(protocol());
                }
                if t.profile == VideoMixed {
                    let Some(images) = proof.input_images else {
                        return Ok(None);
                    };
                    if images != self.input_images {
                        return Err(protocol());
                    }
                    facts.input_images = Some(images);
                } else {
                    if proof.billed_ms.is_none()
                        || t.profile == VideoReference && proof.has_reference.is_none()
                    {
                        return Ok(None);
                    }
                    facts.billed_ms = proof.billed_ms;
                }
                facts.input_ms = Some(input);
                facts.output_ms = Some(output);
                facts.has_reference = Some(self.has_reference);
            }
            _ => return Err(invalid()),
        }
        let mut charge = t.compile()?.settle(UsageFacts::Video(&facts))?;
        let reserved = q.reserved_peta()?;
        if charge.peta > reserved {
            return Err(protocol());
        }
        if let Some(statement) = charge.statement.as_mut() {
            statement.upper_bound = crate::billing::metering::amount(reserved)?;
            if t.profile == VideoTokens {
                // Supplier-reported billable quantity may already include a minimum.
                for line in &mut statement.lines {
                    line.actual_quantity = None;
                }
            }
        }
        Ok(Some(charge))
    }
}

impl VideoQuote {
    pub fn token_bound(&self) -> Result<u64> {
        match &self.sale {
            Some(s) if s.tariff.price.profile == VideoTokens => {
                s.tariff.maximum("video.output.tokens")
            }
            _ => Ok(0),
        }
    }

    pub fn decode_result(&self, v: &Value) -> Result<VideoResult> {
        let mut result = VideoResult::decode(self.provider, &self.model, v)?;
        let Some(sale) = &self.sale else {
            return Ok(result);
        };
        if result.state != VideoState::Completed {
            return Ok(result);
        }
        let body = if self.provider == VideoProvider::Veo {
            &v["response"]
        } else {
            v
        };
        let usage = &body["usage"];
        let mut proof = VideoFacts::default();
        if let Some(model) = body.get("served_model").or_else(|| body.get("model")) {
            proof.served_model = Some(
                model
                    .as_str()
                    .filter(|s| !s.is_empty() && s.len() <= 256)
                    .ok_or_else(protocol)?
                    .into(),
            );
        }
        if let Some(n) = usage.get("video_count")
            && n.as_u64() != Some(result.count.into())
        {
            return Err(protocol());
        }
        if usage
            .get("SR")
            .is_some_and(|s| s.as_str() != Some(&self.rate.resolution))
            || self.rate.audio.is_some()
                && usage
                    .get("audio")
                    .is_some_and(|a| a.as_bool() != self.rate.audio)
        {
            return Err(protocol());
        }
        let counter = |key: &str| {
            usage
                .get(key)
                .map(|v| v.as_u64().ok_or_else(protocol))
                .transpose()
        };
        match sale.tariff.price.profile {
            VideoTokens => {
                proof.billed_tokens = counter("completion_tokens")?;
                if counter("total_tokens")?.is_some_and(|total| Some(total) != proof.billed_tokens)
                {
                    return Err(protocol());
                }
            }
            VideoTotal | VideoReference | VideoMixed => {
                proof.input_ms = usage
                    .get("input_video_duration")
                    .map(milliseconds)
                    .transpose()?;
                proof.output_ms = usage
                    .get("output_video_duration")
                    .map(milliseconds)
                    .transpose()?;
                proof.billed_ms = usage.get("duration").map(milliseconds).transpose()?;
                proof.has_reference = usage
                    .get("has_reference")
                    .map(|v| v.as_bool().ok_or_else(protocol))
                    .transpose()?;
                proof.input_images = counter("input_image_count")?;
            }
            _ => {}
        }
        result.usage = Some(Box::new(proof));
        Ok(result)
    }
}

fn milliseconds(v: &Value) -> Result<u64> {
    if let Some(n) = v.as_u64() {
        return n.checked_mul(1000).ok_or_else(protocol);
    }
    let raw = v.as_str().ok_or_else(protocol)?;
    let (seconds, fraction) = raw.split_once('.').unwrap_or((raw, ""));
    if seconds.is_empty()
        || !seconds.bytes().all(|b| b.is_ascii_digit())
        || raw.ends_with('.')
        || fraction.len() > 3
        || !fraction.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(protocol());
    }
    let tail = fraction
        .bytes()
        .fold(0u64, |n, b| n * 10 + u64::from(b - b'0'))
        * 10u64.pow(3 - fraction.len() as u32);
    seconds
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(1000))
        .and_then(|n| n.checked_add(tail))
        .ok_or_else(protocol)
}
