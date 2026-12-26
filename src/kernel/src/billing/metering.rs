//! Versioned, declarative multi-meter rating. No floats, network or account state.
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashSet};

const SCALE: u128 = 1_000_000_000_000_000;
const LIMIT: u128 = SCALE * SCALE;
const QLIMIT: u128 = 100_000_000_000_000_000_000_000_000_000_000_000_000;
fn invalid() -> Error {
    Error::Protocol("invalid v3 metering evidence or plan".into())
}
pub fn quantity(s: &str) -> Result<u128> {
    if s.is_empty()
        || s.len() > 38
        || !s.bytes().all(|b| b.is_ascii_digit())
        || (s.len() > 1 && s.starts_with('0'))
    {
        return Err(invalid());
    }
    s.parse().map_err(|_| invalid())
}
pub fn peta(s: &str) -> Result<u128> {
    let (whole, fraction) = s.split_once('.').unwrap_or((s, ""));
    if whole.len() > 15
        || s.ends_with('.')
        || fraction.len() > 15
        || !fraction.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(invalid());
    }
    let whole = quantity(whole)?;
    let fraction = if fraction.is_empty() {
        0
    } else {
        fraction.parse::<u128>().map_err(|_| invalid())? * 10u128.pow(15 - fraction.len() as u32)
    };
    let value = whole
        .checked_mul(SCALE)
        .and_then(|v| v.checked_add(fraction))
        .ok_or_else(invalid)?;
    if value >= LIMIT {
        return Err(invalid());
    }
    Ok(value)
}
pub fn amount(v: u128) -> Result<String> {
    if v >= LIMIT {
        return Err(invalid());
    }
    let fraction = format!("{:015}", v % SCALE);
    let fraction = fraction.trim_end_matches('0');
    Ok(if fraction.is_empty() {
        (v / SCALE).to_string()
    } else {
        format!("{}.{fraction}", v / SCALE)
    })
}
/// Exact ceil(a*b/d), including products wider than u128. Four base-2^64 limbs;
/// division is bitwise and bounded (256 steps), with no precision-losing fallback.
pub fn mul_div_ceil(a: u128, b: u128, d: u128) -> Result<u128> {
    if d == 0 || d >= QLIMIT {
        return Err(invalid());
    }
    let aa = [a as u64, (a >> 64) as u64];
    let bb = [b as u64, (b >> 64) as u64];
    let mut product = [0u64; 4];
    for (i, &x) in aa.iter().enumerate() {
        let mut carry = 0u128;
        for (j, &y) in bb.iter().enumerate() {
            let v = u128::from(x) * u128::from(y) + u128::from(product[i + j]) + carry;
            product[i + j] = v as u64;
            carry = v >> 64;
        }
        product[i + 2] = carry as u64;
    }
    let mut rem = 0u128;
    let mut quotient = 0u128;
    for bit in (0..256).rev() {
        // rem<d<10^38, so rem*2 fits u128.
        rem = rem * 2 + u128::from((product[bit / 64] >> (bit % 64)) & 1);
        if rem >= d {
            rem -= d;
            if bit >= 128 {
                return Err(invalid());
            }
            quotient |= 1u128 << bit;
        }
    }
    quotient
        .checked_add(u128::from(rem != 0))
        .ok_or_else(invalid)
}
pub fn unit(meter: &str) -> Option<&'static str> {
    Some(match meter {
        "usage.input.tokens"
        | "usage.output.tokens"
        | "text.input.uncached_tokens"
        | "text.input.cache_read_tokens"
        | "text.input.cache_write_tokens"
        | "text.output.tokens"
        | "audio.input.uncached_tokens"
        | "audio.input.cache_read_tokens"
        | "audio.output.tokens"
        | "image.input.uncached_tokens"
        | "image.input.cache_read_tokens"
        | "image.output.tokens"
        | "video.input.uncached_tokens"
        | "video.input.cache_read_tokens"
        | "video.output.tokens" => "token",
        "audio.input.duration"
        | "audio.output.duration"
        | "video.output.duration"
        | "video.input.duration"
        | "video.billable.duration" => "millisecond",
        "text.input.characters" => "character",
        "image.output.count" | "image.input.count" => "image",
        "image.output.pixels" => "pixel",
        "moderation.requests" => "request",
        "retrieval.search_units" => "search_unit",
        _ => return None,
    })
}
fn name(s: &str, max: usize) -> bool {
    !s.is_empty()
        && s.len() <= max
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
}
fn dimensions(d: &Map<String, Value>) -> Result<()> {
    for (k, v) in d {
        let valid = match k.as_str() {
            "width" | "height" => v.as_u64().is_some_and(|n| (1..=65536).contains(&n)),
            "ttlSeconds" => v.as_u64().is_some_and(|n| (1..=31536000).contains(&n)),
            "audio" => v.is_boolean(),
            "servedModel" => v.as_str().is_some_and(|s| !s.is_empty() && s.len() <= 256),
            "resolution" | "quality" | "mode" => v.as_str().is_some_and(|s| name(s, 64)),
            _ => false,
        };
        if !valid {
            return Err(invalid());
        }
    }
    Ok(())
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Measurement {
    pub meter: String,
    pub quantity: Option<String>,
    pub unit: String,
    pub asset: String,
    pub dimensions: Map<String, Value>,
    pub source: String,
    pub evidence: String,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Rate {
    pub when: Map<String, Value>,
    pub amount: String,
    pub per: String,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Component {
    pub id: String,
    pub meter: String,
    pub unit: String,
    pub rates: Vec<Rate>,
    pub quantum: String,
    pub scope: String,
    pub minimum: String,
    pub maximum: String,
    pub max_assets: usize,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    /// Negotiated adapter limits. The gateway validates them against the selected profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<Value>,
    pub schema: u8,
    pub currency: String,
    pub components: Vec<Component>,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Line {
    pub component: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asset: Option<String>,
    pub meter: String,
    pub unit: String,
    pub actual_quantity: Option<String>,
    pub billable_quantity: String,
    pub rate: String,
    pub price_quantity: String,
    pub amount: String,
    pub dimensions: Map<String, Value>,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Budget {
    pub meter: String,
    pub unit: String,
    pub quantity: String,
}
impl Plan {
    pub fn validate(&self) -> Result<()> {
        self.validate_with(unit)
    }
    // The Portal v3 wire format stays closed. Local-only profiles can reuse
    // the same arithmetic with a separate, explicitly selected unit registry.
    pub(super) fn validate_with(&self, resolve: fn(&str) -> Option<&'static str>) -> Result<()> {
        if self.schema != 3
            || !["USD", "CNY"].contains(&self.currency.as_str())
            || self.components.is_empty()
            || self.components.len() > 32
        {
            return Err(invalid());
        }
        let mut ids = HashSet::new();
        let mut meters = HashSet::new();
        for c in &self.components {
            if !name(&c.id, 64)
                || !ids.insert(&c.id)
                || !meters.insert(c.meter.as_str())
                || resolve(&c.meter) != Some(c.unit.as_str())
                || !["request", "asset"].contains(&c.scope.as_str())
                || !(1..=4096).contains(&c.max_assets)
                || c.rates.is_empty()
                || c.rates.len() > 64
            {
                return Err(invalid());
            }
            let (min, max, q) = (
                quantity(&c.minimum)?,
                quantity(&c.maximum)?,
                quantity(&c.quantum)?,
            );
            if max
                .checked_mul(if c.scope == "asset" {
                    c.max_assets as u128
                } else {
                    1
                })
                .is_none_or(|n| n >= QLIMIT)
            {
                return Err(invalid());
            }
            if q == 0 || max == 0 || min > max || min % q != 0 || max % q != 0 {
                return Err(invalid());
            }
            for (i, r) in c.rates.iter().enumerate() {
                dimensions(&r.when)?;
                peta(&r.amount)?;
                if quantity(&r.per)? == 0 {
                    return Err(invalid());
                }
                for other in &c.rates[i + 1..] {
                    if !r
                        .when
                        .iter()
                        .any(|(k, v)| other.when.get(k).is_some_and(|o| o != v))
                    {
                        return Err(invalid());
                    }
                }
            }
        }
        if meters.contains("image.output.count") && meters.contains("image.output.pixels") {
            return Err(invalid());
        }
        self.bound_unchecked()?;
        Ok(())
    }
    pub(super) fn bound_unchecked(&self) -> Result<u128> {
        self.bound_with_caps(None)
    }
    /// Cap raw text lanes independently. Never change the compiled sale price.
    pub fn text_upper_bound(&self, input: u64, output: u64) -> Result<u128> {
        self.validate()?;
        self.bound_with_caps(Some((input, output)))
    }
    fn bound_with_caps(&self, caps: Option<(u64, u64)>) -> Result<u128> {
        let mut total = 0u128;
        for c in &self.components {
            let mut maximum = quantity(&c.maximum)?;
            if let Some((input, output)) = caps {
                let raw = match c.meter.as_str() {
                    "usage.input.tokens"
                    | "text.input.uncached_tokens"
                    | "text.input.cache_read_tokens"
                    | "text.input.cache_write_tokens" => input,
                    "usage.output.tokens" | "text.output.tokens" => output,
                    _ => return Err(invalid()),
                };
                let quantum = quantity(&c.quantum)?;
                let rounded = u128::from(raw).div_ceil(quantum) * quantum;
                maximum = maximum.min(rounded.max(quantity(&c.minimum)?));
            }
            let mut worst = 0;
            for r in &c.rates {
                worst = worst.max(mul_div_ceil(maximum, peta(&r.amount)?, quantity(&r.per)?)?);
            }
            total = total
                .checked_add(
                    worst
                        .checked_mul(if c.scope == "asset" {
                            c.max_assets as u128
                        } else {
                            1
                        })
                        .ok_or_else(invalid)?,
                )
                .ok_or_else(invalid)?;
        }
        amount(total)?;
        Ok(total)
    }
    pub fn upper_bound(&self) -> Result<u128> {
        self.validate()?;
        self.bound_unchecked()
    }
    pub fn budget(&self) -> Result<Vec<Budget>> {
        self.validate()?;
        self.components
            .iter()
            .map(|c| {
                Ok(Budget {
                    meter: c.meter.clone(),
                    unit: c.unit.clone(),
                    quantity: (quantity(&c.maximum)?
                        .checked_mul(if c.scope == "asset" {
                            c.max_assets as u128
                        } else {
                            1
                        })
                        .ok_or_else(invalid)?)
                    .to_string(),
                })
            })
            .collect()
    }
    pub fn token_bound(&self) -> Result<u64> {
        let sum = self
            .budget()?
            .iter()
            .filter(|b| b.unit == "token")
            .try_fold(0u128, |sum, b| {
                sum.checked_add(quantity(&b.quantity)?).ok_or_else(invalid)
            })?;
        u64::try_from(sum).map_err(|_| invalid())
    }
    pub fn rate(&self, values: &[Measurement]) -> Result<(u128, Vec<Line>)> {
        self.validate()?;
        self.rate_validated(values, unit)
    }
    pub(super) fn rate_validated(
        &self,
        values: &[Measurement],
        resolve: fn(&str) -> Option<&'static str>,
    ) -> Result<(u128, Vec<Line>)> {
        if values.len() > 4096 {
            return Err(invalid());
        }
        let mut seen = HashSet::new();
        for v in values {
            if !seen.insert((&v.meter, &v.asset))
                || !name(&v.asset, 128)
                || resolve(&v.meter) != Some(v.unit.as_str())
                || !["provider", "gateway"].contains(&v.source.as_str())
                || v.evidence.is_empty()
                || v.evidence.len() > 160
                || !v.evidence.bytes().all(|b| (33..=126).contains(&b))
            {
                return Err(invalid());
            }
            dimensions(&v.dimensions)?;
            if let Some(q) = &v.quantity {
                quantity(q)?;
            }
        }
        let mut lines = Vec::new();
        for c in &self.components {
            let values: Vec<_> = values.iter().filter(|v| v.meter == c.meter).collect();
            if values.is_empty() || values.len() > c.max_assets {
                return Err(invalid());
            }
            let mut grouped = BTreeMap::<usize, u128>::new();
            let mut line = |actual: u128,
                            index: usize,
                            dims: &Map<String, Value>,
                            asset: Option<String>|
             -> Result<()> {
                let max = quantity(&c.maximum)?;
                if actual > max {
                    return Err(invalid());
                }
                let q = quantity(&c.quantum)?;
                let billable = actual
                    .div_ceil(q)
                    .checked_mul(q)
                    .ok_or_else(invalid)?
                    .max(quantity(&c.minimum)?);
                if billable > max {
                    return Err(invalid());
                }
                let r = &c.rates[index];
                let cost = mul_div_ceil(billable, peta(&r.amount)?, quantity(&r.per)?)?;
                lines.push(Line {
                    component: c.id.clone(),
                    asset,
                    meter: c.meter.clone(),
                    unit: c.unit.clone(),
                    actual_quantity: Some(actual.to_string()),
                    billable_quantity: billable.to_string(),
                    rate: r.amount.clone(),
                    price_quantity: r.per.clone(),
                    amount: amount(cost)?,
                    dimensions: dims.clone(),
                });
                Ok(())
            };
            for v in values {
                let matches: Vec<_> = c
                    .rates
                    .iter()
                    .enumerate()
                    .filter(|(_, r)| r.when.iter().all(|(k, x)| v.dimensions.get(k) == Some(x)))
                    .collect();
                if matches.len() != 1 {
                    return Err(invalid());
                }
                let index = matches[0].0;
                let actual = quantity(v.quantity.as_deref().ok_or_else(invalid)?)?;
                if c.scope == "asset" {
                    line(actual, index, &v.dimensions, Some(v.asset.clone()))?;
                } else {
                    *grouped.entry(index).or_default() = grouped
                        .get(&index)
                        .copied()
                        .unwrap_or(0)
                        .checked_add(actual)
                        .ok_or_else(invalid)?;
                }
            }
            if c.scope == "request" && grouped.len() != 1 {
                return Err(invalid());
            }
            for (index, actual) in grouped {
                line(actual, index, &c.rates[index].when, None)?;
            }
        }
        let total = lines.iter().try_fold(0u128, |sum, l| {
            sum.checked_add(peta(&l.amount)?).ok_or_else(invalid)
        })?;
        amount(total)?;
        Ok((total, lines))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn text_bounds_cover_block_rounding_minimum_and_each_cache_asset() {
        let lane = |meter: &str, scope: &str| Component {
            id: meter.into(),
            meter: meter.into(),
            unit: "token".into(),
            rates: vec![Rate {
                when: Map::new(),
                amount: "1".into(),
                per: "1000000".into(),
            }],
            scope: scope.into(),
            max_assets: 2,
            quantum: "8".into(),
            minimum: "16".into(),
            maximum: "64".into(),
        };
        for (input, output) in [
            ("usage.input.tokens", "usage.output.tokens"),
            ("text.input.uncached_tokens", "text.output.tokens"),
        ] {
            let mut plan = Plan {
                limits: None,
                schema: 3,
                currency: "USD".into(),
                components: vec![lane(input, "request"), lane(output, "request")],
            };
            assert_eq!(plan.text_upper_bound(17, 2).unwrap(), 40_000_000_000);
            plan.components
                .push(lane("text.input.cache_write_tokens", "asset"));
            assert_eq!(plan.text_upper_bound(17, 2).unwrap(), 88_000_000_000);
            assert_eq!(
                plan.text_upper_bound(100, 90).unwrap(),
                plan.upper_bound().unwrap()
            );
            plan.components.push(lane("audio.output.tokens", "request"));
            assert!(plan.text_upper_bound(1, 1).is_err());
        }
    }

    #[test]
    fn wide_multiplication_is_exact() {
        let a = QLIMIT - 1;
        let b = LIMIT - 1;
        assert_eq!(mul_div_ceil(a, b, a).unwrap(), b);
        assert_eq!(mul_div_ceil(a, 1, a - 1).unwrap(), 2);
        assert!(mul_div_ceil(u128::MAX, u128::MAX, 1).is_err());
        for a in [0, 1, 17, u64::MAX as u128] {
            for b in [0, 1, 12345, u64::MAX as u128] {
                for d in [1, 2, 13, QLIMIT - 1] {
                    assert_eq!(mul_div_ceil(a, b, d).unwrap(), (a * b).div_ceil(d));
                }
            }
        }
    }
}

/// One disjoint counter per modality/cache lane. Cached tokens are a subset of input.
pub fn modality_measurements(usage: &super::realtime::Usage) -> Result<Vec<Measurement>> {
    usage.validate()?;
    let mut values = Vec::with_capacity(12);
    for (((modality, input), (_, cached)), (_, output)) in usage
        .input
        .entries()
        .into_iter()
        .zip(usage.cached.entries())
        .zip(usage.output.entries())
    {
        let name = match modality {
            super::realtime::Modality::Text => "text",
            super::realtime::Modality::Audio => "audio",
            super::realtime::Modality::Image => "image",
            super::realtime::Modality::Video => "video",
        };
        for (suffix, count) in [
            ("input.uncached_tokens", input - cached),
            ("input.cache_read_tokens", cached),
            ("output.tokens", output),
        ] {
            values.push(Measurement {
                meter: format!("{name}.{suffix}"),
                quantity: Some(count.to_string()),
                unit: "token".into(),
                asset: "request".into(),
                dimensions: Map::new(),
                source: "provider".into(),
                evidence: "provider:modality-usage".into(),
            });
        }
    }
    Ok(values)
}
