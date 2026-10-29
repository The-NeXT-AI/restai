//! Exact speech-unit prices and supplier usage snapshots. Never converts units to tokens.
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Unit {
    Seconds,
    Characters,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pricing {
    pub model: String,
    pub unit: Unit,
    pub currency: String,
    pub price_version: u64,
    /// Currency per billable second/character, <=9 decimal places. No default price.
    pub per_unit: String,
    /// Whole-task upper bound on the supplier's raw reported units.
    pub max_units: u64,
    #[serde(default = "one")]
    pub billing_increment: u64,
    #[serde(default)]
    pub minimum_units: u64,
}
fn one() -> u64 {
    1
}
impl Pricing {
    pub fn validate(&self) -> Result<()> {
        if self.model.is_empty()
            || self.model.len() > 256
            || self.price_version == 0
            || self.currency.is_empty()
            || self.currency.len() > 16
            || !self.currency.bytes().all(|b| b.is_ascii_alphanumeric())
            || self.max_units == 0
            || self.max_units > 1_000_000_000
            || self.billing_increment == 0
            || self.billing_increment > self.max_units
            || self.minimum_units > self.max_units
        {
            return Err(Error::Config("invalid speech price/bounds".into()));
        }
        super::pricing::rate(&self.per_unit)?;
        self.cost_unchecked(self.max_units)?;
        Ok(())
    }
    pub fn billed_units(&self, raw: u64) -> Result<u64> {
        if self.billing_increment == 0 || raw > self.max_units {
            return Err(Error::Protocol(
                "supplier exceeded speech unit exposure".into(),
            ));
        }
        raw.max(self.minimum_units)
            .div_ceil(self.billing_increment)
            .checked_mul(self.billing_increment)
            .ok_or(Error::Limit("speech unit rounding overflow"))
    }
    fn cost_unchecked(&self, units: u64) -> Result<u128> {
        super::pricing::rate(&self.per_unit)?
            .checked_mul(1_000_000)
            .and_then(|r| r.checked_mul(u128::from(self.billed_units(units).ok()?)))
            .ok_or(Error::Limit("speech price overflow"))
    }
    pub fn cost(&self, units: u64) -> Result<u128> {
        self.validate()?;
        self.billed_units(units)?;
        self.cost_unchecked(units)
    }
    pub fn upper_bound(&self) -> Result<u128> {
        self.cost(self.max_units)
    }
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Usage {
    /// Cross-check only; NEVER a substitute for supplier-reported settlement units.
    pub coverage_floor: u64,
    pub observed_units: Option<u64>,
    pub final_units: Option<u64>,
    pub observed_after_input: bool,
    pub complete: bool,
}
impl Usage {
    pub fn final_cost(&self, pricing: &Pricing) -> Result<u128> {
        if self.observed_units.is_none_or(|n| n < self.coverage_floor)
            || !self.complete
            || !self.observed_after_input
            || self.final_units.is_none()
            || self.final_units != self.observed_units
        {
            return Err(Error::Protocol(
                "speech task lacks final supplier usage".into(),
            ));
        }
        pricing.cost(self.final_units.expect("checked final usage"))
    }
}
/// Cumulative snapshots are replaced, not added. A missing field is never zero.
pub struct Meter {
    unit: Unit,
    usage: Usage,
    tokens: Option<(u64, u64, u64)>,
    streaming: bool,
}
impl Meter {
    pub fn new(unit: Unit) -> Self {
        Self {
            unit,
            usage: Usage::default(),
            tokens: None,
            streaming: false,
        }
    }
    /// Live task snapshots may include progress usage, but only a final sentence
    /// after input or an authoritative task-finished snapshot can settle it.
    pub fn streaming(unit: Unit) -> Self {
        Self {
            streaming: true,
            ..Self::new(unit)
        }
    }
    pub fn require_coverage(&mut self, units: u64) {
        self.usage.coverage_floor = units;
    }
    pub fn usage(&self) -> &Usage {
        &self.usage
    }
    pub fn observe(&mut self, v: &Value, input_finished: bool) -> Result<()> {
        let event = v.pointer("/header/event").and_then(Value::as_str);
        let result = event == Some("result-generated");
        let finished = event == Some("task-finished");
        if !result && !finished {
            return Ok(());
        }
        let key = match self.unit {
            Unit::Seconds => "duration",
            Unit::Characters => "characters",
        };
        let other = match self.unit {
            Unit::Seconds => "characters",
            Unit::Characters => "duration",
        };
        let usage = &v["payload"]["usage"];
        if !usage.is_null() {
            let object = usage
                .as_object()
                .ok_or_else(|| Error::Protocol("speech usage must be object/null".into()))?;
            if object.keys().any(|key| {
                ![
                    "duration",
                    "characters",
                    "input_tokens",
                    "output_tokens",
                    "total_tokens",
                ]
                .contains(&key.as_str())
            }) {
                return Err(Error::Protocol("unknown speech billing unit".into()));
            }
            if ["input_tokens", "output_tokens", "total_tokens"]
                .iter()
                .any(|key| object.contains_key(*key))
            {
                let get = |key: &str| {
                    object
                        .get(key)
                        .and_then(Value::as_u64)
                        .ok_or_else(|| Error::Protocol("invalid speech token metadata".into()))
                };
                let tokens = (
                    get("input_tokens")?,
                    get("output_tokens")?,
                    get("total_tokens")?,
                );
                if tokens.0.checked_add(tokens.1) != Some(tokens.2)
                    || self
                        .tokens
                        .is_some_and(|old| tokens.0 < old.0 || tokens.1 < old.1 || tokens.2 < old.2)
                {
                    return Err(Error::Protocol(
                        "inconsistent/regressed speech token metadata".into(),
                    ));
                }
                self.tokens = Some(tokens);
            }
        }
        if usage.get(other).is_some() {
            return Err(Error::Protocol("unexpected speech usage unit".into()));
        }
        let allowed = match self.unit {
            Unit::Seconds => {
                finished
                    || result
                        && (self.streaming
                            || v.pointer("/payload/output/sentence/sentence_end")
                                .and_then(Value::as_bool)
                                == Some(true))
                        && v.pointer("/payload/output/sentence/heartbeat")
                            .and_then(Value::as_bool)
                            != Some(true)
            }
            Unit::Characters => {
                finished
                    || result
                        && v.pointer("/payload/output/type").and_then(Value::as_str)
                            == Some("sentence-end")
            }
        };
        if let Some(value) = usage.get(key) {
            if !allowed {
                return Err(Error::Protocol(
                    "speech usage at unsupported event boundary".into(),
                ));
            }
            let units = value.as_u64().ok_or_else(|| {
                Error::Protocol("speech usage must be a nonnegative integer".into())
            })?;
            if self.usage.observed_units.is_some_and(|old| units < old) {
                return Err(Error::Protocol("speech usage regressed".into()));
            }
            self.usage.observed_units = Some(units);
            self.usage.observed_after_input = input_finished
                && (finished
                    || self.unit == Unit::Characters
                    || v.pointer("/payload/output/sentence/sentence_end")
                        .and_then(Value::as_bool)
                        == Some(true));
        }
        if finished && input_finished {
            // Accept authoritative terminal usage, or the legacy ASR post-input
            // final-sentence snapshot when the provider's terminal usage is null.
            let has_final = match self.unit {
                Unit::Seconds => self.usage.observed_after_input,
                Unit::Characters => usage.get(key).is_some(),
            };
            if has_final
                && self
                    .usage
                    .observed_units
                    .is_some_and(|n| n >= self.usage.coverage_floor)
            {
                self.usage.final_units = self.usage.observed_units;
                self.usage.complete = true;
            }
        }
        Ok(())
    }
}
