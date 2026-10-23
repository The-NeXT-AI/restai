use crate::{Error, Result, billing::BillingRecord};
use serde::{Deserialize, Serialize};
/// User-supplied display estimates, never provider-authoritative settlement.
/// Decimal units of currency per million tokens, at most nine decimal places.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pricing {
    pub currency: String,
    pub input_per_million: String,
    pub output_per_million: String,
    pub cached_input_per_million: Option<String>,
    pub cache_creation_per_million: Option<String>,
}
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
impl Pricing {
    pub fn validate(&self) -> Result<()> {
        if self.currency.is_empty()
            || self.currency.len() > 16
            || !self.currency.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            return Err(Error::Config("invalid pricing currency".into()));
        }
        rate(&self.input_per_million)?;
        rate(&self.output_per_million)?;
        if let Some(r) = &self.cached_input_per_million {
            rate(r)?;
        }
        if let Some(r) = &self.cache_creation_per_million {
            rate(r)?;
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

/// Prepared exact integer prices. Values are 10^-15 currency units per token.
/// Pure computation shared by server and client; this is not an account ledger.
#[derive(Debug, Clone)]
pub struct CompiledPricing {
    rates: [u128; 4],
}
impl Pricing {
    pub fn compile(&self) -> Result<CompiledPricing> {
        self.validate()?;
        Ok(CompiledPricing {
            rates: [
                rate(&self.input_per_million)?,
                rate(&self.output_per_million)?,
                rate(
                    self.cached_input_per_million
                        .as_deref()
                        .unwrap_or(&self.input_per_million),
                )?,
                rate(
                    self.cache_creation_per_million
                        .as_deref()
                        .unwrap_or(&self.input_per_million),
                )?,
            ],
        })
    }
}
impl CompiledPricing {
    pub fn cost(&self, b: &BillingRecord) -> Result<Option<u128>> {
        let (Some(input), Some(output)) = (b.input_tokens, b.output_tokens) else {
            return Ok(None);
        };
        let cached = b.cached_input_tokens.unwrap_or(0);
        let created = b.cache_creation_input_tokens.unwrap_or(0);
        let base = input
            .checked_sub(cached)
            .and_then(|n| n.checked_sub(created))
            .ok_or_else(|| Error::Protocol("cached token totals exceed input usage".into()))?;
        let mut sum = 0u128;
        for (tokens, rate) in [base, output, cached, created].into_iter().zip(self.rates) {
            sum = sum
                .checked_add(
                    u128::from(tokens)
                        .checked_mul(rate)
                        .ok_or(Error::Limit("price overflow"))?,
                )
                .ok_or(Error::Limit("price overflow"))?;
        }
        Ok(Some(sum))
    }
    pub fn upper_bound(&self, input: u64, output: u64) -> Result<u128> {
        let input_rate = self.rates[0].max(self.rates[2]).max(self.rates[3]);
        u128::from(input)
            .checked_mul(input_rate)
            .and_then(|v| {
                u128::from(output)
                    .checked_mul(self.rates[1])
                    .and_then(|o| v.checked_add(o))
            })
            .ok_or(Error::Limit("price overflow"))
    }
}
