use crate::{Error, Result, billing::BillingRecord};
use serde::{Deserialize, Serialize};
/// User-supplied display estimates, never provider-authoritative settlement.
/// Decimal units of currency per million tokens, at most nine decimal places.
/// The portal pricebook mirrors this shape exactly (snake_case wire); tier
/// structures were added for multi-modal plans and stay optional so older
/// token-only snapshots keep parsing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheWriteTier {
    pub ttl_seconds: u64,
    /// Currency per million tokens for writes attributed to this TTL.
    pub per_million: String,
}
/// Whole-request tiering (Gemini-style <=200k / open), never per-segment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextTier {
    /// None means the open-ended final tier.
    pub up_to_tokens: Option<u64>,
    pub input_per_million: String,
    pub output_per_million: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_per_million: Option<String>,
}
/// Media tier: resolution/quality key with a per-unit price.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaTier {
    pub key: String,
    /// Currency per image/second/minute/hour/character.
    pub per_unit: String,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Pricing {
    pub currency: String,
    /// None for media plans; token plans must always carry both rates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_per_million: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_per_million: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_per_million: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_per_million: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_writes: Option<Vec<CacheWriteTier>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tiers: Option<Vec<ContextTier>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_tiers: Option<Vec<MediaTier>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_units: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimum_units: Option<u64>,
}

// Monthly volume tiers are deliberately NOT mirrored in this struct: the
// gateway always reserves and declares the undiscounted bound, and the portal
// books the authoritative discounted charge at settle time.
pub(super) fn rate(text: &str) -> Result<u128> {
    let (whole, decimal) = text.split_once('.').unwrap_or((text, ""));
    if whole.is_empty()
        || whole.len() > 18
        || decimal.len() > 9
        || !whole.bytes().all(|b| b.is_ascii_digit())
        || !decimal.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(Error::Config(
            "prices must be nonnegative decimal strings with <=9 fractional digits".into(),
        ));
    }
    let whole: u128 = whole
        .parse()
        .map_err(|_| Error::Config("invalid price".into()))?;
    let fraction = if decimal.is_empty() {
        0
    } else {
        decimal
            .parse::<u128>()
            .map_err(|_| Error::Config("invalid price".into()))?
    };
    Ok(whole * 1_000_000_000 + fraction * 10u128.pow(9 - decimal.len() as u32))
}
/// Per-unit prices carry 10^-15 currency units per single unit (image/second/
/// minute/hour/character), matching the portal's unitRatePeta exactly.
pub(super) fn unit_rate(text: &str) -> Result<u128> {
    let (whole, decimal) = text.split_once('.').unwrap_or((text, ""));
    if whole.is_empty()
        || whole.len() > 9
        || decimal.len() > 9
        || !whole.bytes().all(|b| b.is_ascii_digit())
        || !decimal.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(Error::Config(
            "unit prices must be nonnegative decimal strings with <=9 fractional digits".into(),
        ));
    }
    let whole: u128 = whole
        .parse()
        .map_err(|_| Error::Config("invalid unit price".into()))?;
    let mut fraction = String::with_capacity(15);
    fraction.push_str(decimal);
    while fraction.len() < 15 {
        fraction.push('0');
    }
    fraction.truncate(15);
    let fraction: u128 = fraction
        .parse()
        .map_err(|_| Error::Config("invalid unit price".into()))?;
    whole
        .checked_mul(1_000_000_000_000_000)
        .and_then(|v| v.checked_add(fraction))
        .ok_or(Error::Limit("unit price overflow"))
}
impl Pricing {
    pub fn is_media(&self) -> bool {
        self.media_tiers.is_some()
    }
    pub fn validate(&self) -> Result<()> {
        if self.currency.is_empty()
            || self.currency.len() > 16
            || !self.currency.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            return Err(Error::Config("invalid pricing currency".into()));
        }
        if let Some(media) = &self.media_tiers {
            if media.is_empty() || media.len() > 64 {
                return Err(Error::Config("media plan needs 1..=64 tiers".into()));
            }
            if self.input_per_million.is_some() || self.output_per_million.is_some() {
                return Err(Error::Config("media plans carry no token rates".into()));
            }
            if self.cache_writes.is_some() || self.context_tiers.is_some() {
                return Err(Error::Config("media plans carry no token tiers".into()));
            }
            let max_units = self
                .max_units
                .ok_or_else(|| Error::Config("media plans need max_units".into()))?;
            if max_units == 0 || max_units > 1_000_000_000 {
                return Err(Error::Config("invalid max_units".into()));
            }
            if let Some(minimum) = self.minimum_units
                && minimum > max_units
            {
                return Err(Error::Config("minimum_units exceeds max_units".into()));
            }
            let mut keys = media.iter().map(|t| t.key.as_str()).collect::<Vec<_>>();
            keys.sort_unstable();
            if keys.windows(2).any(|w| w[0] == w[1]) {
                return Err(Error::Config("duplicate media tier keys".into()));
            }
            for tier in media {
                if tier.key.is_empty() || tier.key.len() > 64 {
                    return Err(Error::Config("invalid media tier key".into()));
                }
                unit_rate(&tier.per_unit)?;
            }
            return Ok(());
        }
        let input = self
            .input_per_million
            .as_deref()
            .ok_or_else(|| Error::Config("token plans need input_per_million".into()))?;
        let output = self
            .output_per_million
            .as_deref()
            .ok_or_else(|| Error::Config("token plans need output_per_million".into()))?;
        rate(input)?;
        rate(output)?;
        if let Some(r) = &self.cached_input_per_million {
            rate(r)?;
        }
        if let Some(r) = &self.cache_creation_per_million {
            rate(r)?;
        }
        if let Some(tiers) = &self.cache_writes {
            if tiers.len() > 16 {
                return Err(Error::Config("too many cache write tiers".into()));
            }
            for tier in tiers {
                if tier.ttl_seconds == 0 || tier.ttl_seconds > 31_536_000 {
                    return Err(Error::Config("invalid cache write ttl".into()));
                }
                rate(&tier.per_million)?;
            }
            for pair in tiers.windows(2) {
                if pair[0].ttl_seconds >= pair[1].ttl_seconds {
                    return Err(Error::Config("cache write ttls must ascend".into()));
                }
            }
        }
        if let Some(tiers) = &self.context_tiers {
            if tiers.is_empty() || tiers.len() > 8 {
                return Err(Error::Config("context tiers must be 1..=8".into()));
            }
            if tiers.last().and_then(|t| t.up_to_tokens).is_some() {
                return Err(Error::Config("final context tier must be open".into()));
            }
            for tier in tiers {
                rate(&tier.input_per_million)?;
                rate(&tier.output_per_million)?;
                if let Some(r) = &tier.cached_input_per_million {
                    rate(r)?;
                }
            }
            for pair in tiers.windows(2) {
                let a = pair[0].up_to_tokens.unwrap_or(u64::MAX);
                let b = pair[1].up_to_tokens.unwrap_or(u64::MAX);
                if a >= b {
                    return Err(Error::Config("context tiers must ascend".into()));
                }
            }
        }
        Ok(())
    }
    pub fn estimate(&self, b: &BillingRecord) -> Result<Option<String>> {
        let Some(scaled) = self.compile()?.cost(b)? else {
            return Ok(None);
        };
        const DENOMINATOR: u128 = 1_000_000_000_000_000;
        let whole = scaled / DENOMINATOR;
        let fraction = scaled % DENOMINATOR;
        if fraction == 0 {
            return Ok(Some(whole.to_string()));
        }
        Ok(Some(
            format!("{whole}.{:015}", fraction)
                .trim_end_matches('0')
                .to_owned(),
        ))
    }
}
