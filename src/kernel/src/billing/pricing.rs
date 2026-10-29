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
fn unit_rate(text: &str) -> Result<u128> {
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
fn mul(tokens: u64, rate: u128) -> Result<u128> {
    u128::from(tokens)
        .checked_mul(rate)
        .ok_or(Error::Limit("price overflow"))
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

/// Prepared exact integer prices. Values are 10^-15 currency units per token
/// (token plans) or per unit (media plans). Pure computation shared by server
/// and client; this is not an account ledger.
#[derive(Debug, Clone)]
pub enum CompiledPricing {
    Token(TokenCompiled),
    Media(MediaCompiled),
}
#[derive(Debug, Clone)]
pub struct TokenCompiled {
    base_input: u128,
    base_output: u128,
    base_cached: u128,
    /// Explicit cache_creation rate when the pricebook carried one.
    explicit_created: Option<u128>,
    cache_writes: Vec<(u64, u128)>,
    context_tiers: Vec<(Option<u64>, u128, u128, u128)>,
}
#[derive(Debug, Clone)]
pub struct MediaCompiled {
    tiers: Vec<(String, u128)>,
    max_units: u64,
    minimum_units: u64,
}
impl Pricing {
    pub fn compile(&self) -> Result<CompiledPricing> {
        self.validate()?;
        if let Some(media) = &self.media_tiers {
            let mut tiers = Vec::with_capacity(media.len());
            for tier in media {
                tiers.push((tier.key.clone(), unit_rate(&tier.per_unit)?));
            }
            return Ok(CompiledPricing::Media(MediaCompiled {
                tiers,
                max_units: self.max_units.unwrap_or(0),
                minimum_units: self.minimum_units.unwrap_or(0),
            }));
        }
        let input = self.input_per_million.as_deref().unwrap_or("0");
        let output = self.output_per_million.as_deref().unwrap_or("0");
        let cached = self.cached_input_per_million.as_deref().unwrap_or(input);
        Ok(CompiledPricing::Token(TokenCompiled {
            base_input: rate(input)?,
            base_output: rate(output)?,
            base_cached: rate(cached)?,
            explicit_created: match &self.cache_creation_per_million {
                Some(created) => Some(rate(created)?),
                None => None,
            },
            cache_writes: self
                .cache_writes
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .map(|t| Ok((t.ttl_seconds, rate(&t.per_million)?)))
                .collect::<Result<_>>()?,
            context_tiers: {
                // Tier cached rate falls back to the plan-level cached rate and
                // only then to the tier's input price, mirroring priceUsageV2.
                let plan = self.cached_input_per_million.clone();
                self.context_tiers
                    .as_deref()
                    .unwrap_or(&[])
                    .iter()
                    .map(move |t| {
                        let fallback = plan.as_deref().unwrap_or(&t.input_per_million);
                        Ok((
                            t.up_to_tokens,
                            rate(&t.input_per_million)?,
                            rate(&t.output_per_million)?,
                            rate(t.cached_input_per_million.as_deref().unwrap_or(fallback))?,
                        ))
                    })
                    .collect::<Result<_>>()?
            },
        }))
    }
}
impl CompiledPricing {
    pub fn cost(&self, b: &BillingRecord) -> Result<Option<u128>> {
        match self {
            CompiledPricing::Token(token) => token.cost(b),
            CompiledPricing::Media(media) => media.cost(b),
        }
    }
    pub fn upper_bound(&self, input: u64, output: u64) -> Result<u128> {
        match self {
            CompiledPricing::Token(token) => token.upper_bound(input, output),
            CompiledPricing::Media(media) => media.upper_bound(),
        }
    }
}
impl TokenCompiled {
    /// Mirrors the portal priceUsageV2 bit for bit: whole-request context tier,
    /// TTL-attributed writes with fail-closed unknown TTLs, and legacy
    /// unattributed writes on the default creation rate (explicit rate when the
    /// pricebook carried one, otherwise the active tier's input price).
    fn cost(&self, b: &BillingRecord) -> Result<Option<u128>> {
        let (Some(input), Some(output)) = (b.input_tokens, b.output_tokens) else {
            return Ok(None);
        };
        let cached = b.cached_input_tokens.unwrap_or(0);
        let created = b.cache_creation_input_tokens.unwrap_or(0);
        let writes = b.cache_write_ttls.as_deref().unwrap_or(&[]);
        let mut ttl_total = 0u64;
        for write in writes {
            ttl_total = ttl_total
                .checked_add(write.tokens)
                .ok_or(Error::Limit("price overflow"))?;
        }
        let base = input
            .checked_sub(cached)
            .and_then(|n| n.checked_sub(created))
            .and_then(|n| n.checked_sub(ttl_total))
            .ok_or_else(|| Error::Protocol("cached token totals exceed input usage".into()))?;
        // Locate the whole-request tier: the first tier covering the prompt.
        let tier = self.context_tiers.iter().find(|(up_to, ..)| match up_to {
            Some(bound) => input <= *bound,
            None => true,
        });
        let (input_rate, output_rate, cached_rate, fallback_input) = match tier {
            Some((_, tier_input, tier_output, tier_cached)) => {
                (*tier_input, *tier_output, *tier_cached, *tier_input)
            }
            None => (
                self.base_input,
                self.base_output,
                self.base_cached,
                self.base_input,
            ),
        };
        let created_rate = self.explicit_created.unwrap_or(fallback_input);
        let mut sum = mul(base, input_rate)?;
        sum = sum
            .checked_add(mul(output, output_rate)?)
            .ok_or(Error::Limit("price overflow"))?;
        sum = sum
            .checked_add(mul(cached, cached_rate)?)
            .ok_or(Error::Limit("price overflow"))?;
        sum = sum
            .checked_add(mul(created, created_rate)?)
            .ok_or(Error::Limit("price overflow"))?;
        for write in writes {
            let rate = self
                .cache_writes
                .iter()
                .find(|(ttl, _)| *ttl == write.ttl_seconds)
                .map(|(_, rate)| *rate)
                .ok_or_else(|| {
                    Error::Protocol(format!("undeclared cache write ttl {}s", write.ttl_seconds))
                })?;
            sum = sum
                .checked_add(mul(write.tokens, rate)?)
                .ok_or(Error::Limit("price overflow"))?;
        }
        Ok(Some(sum))
    }
    pub fn upper_bound(&self, input: u64, output: u64) -> Result<u128> {
        let mut input_rate = self
            .base_input
            .max(self.base_cached)
            .max(self.explicit_created.unwrap_or(self.base_input));
        for (_, tier_input, _, tier_cached) in &self.context_tiers {
            input_rate = input_rate.max(*tier_input).max(*tier_cached);
        }
        for (_, rate) in &self.cache_writes {
            input_rate = input_rate.max(*rate);
        }
        let mut output_rate = self.base_output;
        for (_, _, tier_output, _) in &self.context_tiers {
            output_rate = output_rate.max(*tier_output);
        }
        u128::from(input)
            .checked_mul(input_rate)
            .and_then(|v| {
                u128::from(output)
                    .checked_mul(output_rate)
                    .and_then(|o| v.checked_add(o))
            })
            .ok_or(Error::Limit("price overflow"))
    }
}
impl MediaCompiled {
    fn cost(&self, b: &BillingRecord) -> Result<Option<u128>> {
        let (Some(units), Some(tier)) = (b.units, b.tier.as_deref()) else {
            return Ok(None);
        };
        let billed = units.max(self.minimum_units);
        if billed > self.max_units {
            return Err(Error::Protocol("media units exceed exposure".into()));
        }
        let rate = self
            .tiers
            .iter()
            .find(|(key, _)| key == tier)
            .map(|(_, rate)| *rate)
            .ok_or_else(|| Error::Protocol(format!("unknown media tier {tier}")))?;
        mul(billed, rate).map(Some)
    }
    fn upper_bound(&self) -> Result<u128> {
        let worst = self
            .tiers
            .iter()
            .map(|(_, rate)| *rate)
            .max()
            .ok_or_else(|| Error::Config("media plan without tiers".into()))?;
        mul(self.max_units, worst)
    }
}
