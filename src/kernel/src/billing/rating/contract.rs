//! One prepared sales contract per reservation. v2 price books retain their
//! original integer scale, context tiers and disjoint cache-write semantics.
use super::{
    CompiledTariff, Statement, invalid,
    metering::{Measurement, Plan, peta},
};
use crate::{
    Error, Result,
    billing::{
        BillingRecord, Pricing,
        pricing::{rate, unit_rate},
    },
};

pub(crate) fn mul(tokens: u64, rate: u128) -> Result<u128> {
    u128::from(tokens)
        .checked_mul(rate)
        .ok_or(Error::Limit("price overflow"))
}
/// Prepared exact integer prices. Values are 10^-15 currency units per token
/// (token plans) or per unit (media plans). Pure computation shared by server
/// and client; this is not an account ledger.
#[derive(Debug, Clone)]
pub enum Contract {
    Token(TokenCompiled),
    Media(MediaCompiled),
    Local(Box<CompiledTariff>),
    Portal(Box<PortalPrice>),
}
#[derive(Debug, Clone)]
pub struct PortalPrice {
    plan: Plan,
    bound: u128,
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
    pub fn compile(&self) -> Result<Contract> {
        self.validate()?;
        if let Some(media) = &self.media_tiers {
            let mut tiers = Vec::with_capacity(media.len());
            for tier in media {
                tiers.push((tier.key.clone(), unit_rate(&tier.per_unit)?));
            }
            return Ok(Contract::Media(MediaCompiled {
                tiers,
                max_units: self.max_units.unwrap_or(0),
                minimum_units: self.minimum_units.unwrap_or(0),
            }));
        }
        let input = self.input_per_million.as_deref().unwrap_or("0");
        let output = self.output_per_million.as_deref().unwrap_or("0");
        let cached = self.cached_input_per_million.as_deref().unwrap_or(input);
        Ok(Contract::Token(TokenCompiled {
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
        token_bound(input, input_rate, output, output_rate)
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

/// A charge is a calculation, never a second wallet mutation.
#[derive(Debug, Clone, PartialEq)]
pub struct Charge {
    pub peta: u128,
    pub statement: Option<Box<Statement>>,
}

impl CompiledTariff {
    pub fn settle(&self, facts: super::UsageFacts<'_>) -> Result<Charge> {
        let statement = self.rate(facts)?;
        let peta = peta(&statement.amount)?;
        if peta > self.upper_bound_peta() {
            return Err(invalid());
        }
        Ok(Charge {
            peta,
            statement: Some(Box::new(statement)),
        })
    }
}

impl Contract {
    pub fn portal(plan: &Plan) -> Result<Self> {
        Ok(Self::Portal(Box::new(PortalPrice {
            bound: plan.upper_bound()?,
            plan: plan.clone(),
        })))
    }

    pub fn upper_bound(&self, input: u64, output: u64) -> Result<u128> {
        match self {
            Self::Token(token) => token.upper_bound(input, output),
            Self::Media(media) => media.upper_bound(),
            Self::Local(price) => Ok(price.upper_bound_peta()),
            Self::Portal(price) => Ok(price.bound),
        }
    }

    /// Only callers with an independently verified input bound may opt in.
    pub fn text_upper_bound(&self, input: u64, output: u64) -> Result<u128> {
        match self {
            Self::Token(p) => p.upper_bound(input, output),
            Self::Local(p) => p.plan.text_upper_bound(input, output),
            Self::Portal(p) => p.plan.text_upper_bound(input, output),
            Self::Media(_) => Err(invalid()),
        }
    }
    /// Exactly one contract is selected during admission. Missing proof stays
    /// unknown and cannot fall back to a cheaper contract or a zero amount.
    pub fn settle(
        &self,
        record: &BillingRecord,
        measurements: Option<&[Measurement]>,
        reserved: u128,
    ) -> Result<Option<Charge>> {
        let mut statement = None;
        let value = match (self, measurements) {
            (Self::Token(price), None) => price.cost(record)?,
            (Self::Media(price), None) => price.cost(record)?,
            (Self::Local(price), None) => {
                let charge = price.settle(super::UsageFacts::Tokens(record))?;
                statement = charge.statement;
                Some(charge.peta)
            }
            (Self::Portal(price), Some(values)) => {
                let cost = price.plan.rate_validated(values, super::metering::unit)?.0;
                if cost > price.bound {
                    return Err(invalid());
                }
                Some(cost)
            }
            (Self::Portal(_), None) => None,
            _ => return Err(invalid()),
        };
        if value.is_some_and(|n| n > reserved) {
            return Err(invalid());
        }
        Ok(value.map(|peta| Charge { peta, statement }))
    }
    /// SDK compatibility for standalone estimates, without a wallet.
    pub fn cost(&self, record: &BillingRecord) -> Result<Option<u128>> {
        Ok(self
            .settle(record, None, u128::MAX)?
            .map(|price| price.peta))
    }
}

impl PortalPrice {
    pub(super) fn ttl_profile(&self) -> Option<super::Profile> {
        let write = self
            .plan
            .components
            .iter()
            .find(|c| c.meter == super::WRITE)?;
        if write.scope != "asset"
            || write.max_assets != 2
            || write.minimum != "0"
            || write.rates.len() != 2
        {
            return None;
        }
        [super::Profile::AnthropicTtl, super::Profile::ResponsesTtl]
            .into_iter()
            .find(|profile| {
                profile.ttls().is_some_and(|ttls| {
                    ttls.iter().all(|ttl| {
                        write.rates.iter().any(|r| {
                            r.when.len() == 1
                                && r.when.get("ttlSeconds").and_then(|v| v.as_u64()) == Some(*ttl)
                        })
                    })
                })
            })
    }
}

/// Checked integer arithmetic shared by v2, session and native media adapters.
/// No conversion to wallet quanta happens before the ledger commits the sum.
pub(crate) fn token_bound(
    input: u64,
    input_rate: u128,
    output: u64,
    output_rate: u128,
) -> Result<u128> {
    mul(input, input_rate)?
        .checked_add(mul(output, output_rate)?)
        .ok_or(Error::Limit("price overflow"))
}
pub(crate) fn unit_cost(price: &str, units: u64) -> Result<u128> {
    let per_unit = rate(price)?
        .checked_mul(1_000_000)
        .ok_or(Error::Limit("unit price overflow"))?;
    mul(units, per_unit)
}
