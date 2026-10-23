//! Exact, modality-aware token pricing. No implicit rates or audio-duration estimates.
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Modality {
    Text,
    Audio,
    Image,
    Video,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tokens {
    #[serde(default)]
    pub text: u64,
    #[serde(default)]
    pub audio: u64,
    #[serde(default)]
    pub image: u64,
    #[serde(default)]
    pub video: u64,
}
impl Tokens {
    pub fn entries(&self) -> [(Modality, u64); 4] {
        [
            (Modality::Text, self.text),
            (Modality::Audio, self.audio),
            (Modality::Image, self.image),
            (Modality::Video, self.video),
        ]
    }
    pub fn total(&self) -> Result<u64> {
        self.entries().into_iter().try_fold(0u64, |a, (_, b)| {
            a.checked_add(b)
                .ok_or(Error::Limit("realtime token overflow"))
        })
    }
    pub fn checked_add(&self, other: &Self) -> Result<Self> {
        let add = |a: u64, b| {
            a.checked_add(b)
                .ok_or(Error::Limit("realtime token overflow"))
        };
        Ok(Self {
            text: add(self.text, other.text)?,
            audio: add(self.audio, other.audio)?,
            image: add(self.image, other.image)?,
            video: add(self.video, other.video)?,
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Usage {
    /// Includes cached tokens; cached is a subset, not additional input.
    pub input: Tokens,
    pub cached: Tokens,
    pub output: Tokens,
}
impl Usage {
    pub fn validate(&self) -> Result<()> {
        self.input
            .total()?
            .checked_add(self.output.total()?)
            .ok_or(Error::Limit("realtime token overflow"))?;
        for ((_, input), (_, cached)) in self.input.entries().into_iter().zip(self.cached.entries())
        {
            if cached > input {
                return Err(Error::Protocol("cached modality exceeds input".into()));
            }
        }
        Ok(())
    }
    pub fn checked_add(&self, other: &Self) -> Result<Self> {
        let value = Self {
            input: self.input.checked_add(&other.input)?,
            cached: self.cached.checked_add(&other.cached)?,
            output: self.output.checked_add(&other.output)?,
        };
        value.validate()?;
        Ok(value)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pricing {
    pub currency: String,
    /// Decimal currency / million tokens. Each used modality needs an explicit rate.
    pub input_per_million: BTreeMap<Modality, String>,
    #[serde(default)]
    pub cached_input_per_million: BTreeMap<Modality, String>,
    pub output_per_million: BTreeMap<Modality, String>,
}
impl Pricing {
    pub fn validate(&self) -> Result<()> {
        if self.currency.is_empty()
            || self.currency.len() > 16
            || !self.currency.bytes().all(|b| b.is_ascii_alphanumeric())
            || self.input_per_million.is_empty()
            || self.output_per_million.is_empty()
        {
            return Err(Error::Config("invalid realtime token price book".into()));
        }
        for price in self
            .input_per_million
            .values()
            .chain(self.cached_input_per_million.values())
            .chain(self.output_per_million.values())
        {
            super::pricing::rate(price)?;
        }
        Ok(())
    }
    /// Integer 10^-15 currency units, identical scale to the durable account ledger.
    pub fn cost(&self, usage: &Usage) -> Result<u128> {
        self.validate()?;
        usage.validate()?;
        let mut sum = 0u128;
        for (((modality, input), (_, cached)), (_, output)) in usage
            .input
            .entries()
            .into_iter()
            .zip(usage.cached.entries())
            .zip(usage.output.entries())
        {
            for (count, rates) in [
                (input - cached, &self.input_per_million),
                (cached, &self.cached_input_per_million),
                (output, &self.output_per_million),
            ] {
                if count == 0 {
                    continue;
                }
                let price = rates
                    .get(&modality)
                    .ok_or_else(|| Error::Protocol("missing explicit modality price".into()))?;
                let amount = u128::from(count)
                    .checked_mul(super::pricing::rate(price)?)
                    .ok_or(Error::Limit("realtime price overflow"))?;
                sum = sum
                    .checked_add(amount)
                    .ok_or(Error::Limit("realtime price overflow"))?;
            }
        }
        Ok(sum)
    }
    pub fn upper_bound(&self, input: u64, output: u64) -> Result<u128> {
        self.validate()?;
        let max_rate = |maps: &[&BTreeMap<Modality, String>]| -> Result<u128> {
            maps.iter()
                .flat_map(|m| m.values())
                .map(|r| super::pricing::rate(r))
                .try_fold(0u128, |a, b| Ok(a.max(b?)))
        };
        let input_rate = max_rate(&[&self.input_per_million, &self.cached_input_per_million])?;
        let output_rate = max_rate(&[&self.output_per_million])?;
        u128::from(input)
            .checked_mul(input_rate)
            .and_then(|a| {
                u128::from(output)
                    .checked_mul(output_rate)
                    .and_then(|b| a.checked_add(b))
            })
            .ok_or(Error::Limit("realtime price overflow"))
    }
}
