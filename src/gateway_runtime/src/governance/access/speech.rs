//! Non-token speech holds use the same account/grant/completion WAL as HTTP tokens.
use super::*;
use crate::billing::{
    rating::{Charge, Statement, Tariff, UsageFacts},
    speech::{Pricing, Unit, Usage},
};
use serde::{Deserialize, Serialize};
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechModelConfig {
    pub route: String,
    pub pricing: Pricing,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tariff: Option<Tariff>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechEvidence {
    pub policy: SpeechModelConfig,
    pub task_id: String,
    pub usage: Usage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub statement: Option<Box<Statement>>,
}
impl SpeechModelConfig {
    pub fn token_priced(&self) -> bool {
        self.tariff
            .as_ref()
            .is_some_and(|t| t.profile == Profile::SpeechTokens)
    }

    pub(crate) fn has_terminal(&self, usage: &Usage) -> bool {
        if self.token_priced() {
            usage.terminal_tokens.is_some()
        } else {
            usage.complete
        }
    }

    pub(super) fn token_bound(&self) -> Result<u64> {
        let Some(t) = self.tariff.as_ref().filter(|_| self.token_priced()) else {
            return Ok(0);
        };
        t.components.iter().try_fold(0u64, |sum, c| {
            c.maximum
                .parse::<u64>()
                .ok()
                .and_then(|n| sum.checked_add(n))
                .ok_or_else(|| Error::Config("speech token exposure overflow".into()))
        })
    }

    pub(super) fn upper_bound(&self) -> Result<u128> {
        let Some(t) = &self.tariff else {
            return self.pricing.upper_bound();
        };
        let p = &self.pricing;
        p.validate_limits()?;
        let compiled = t.compile()?;
        let invalid = || Error::Config("incompatible or duplicate speech price".into());
        if !p.per_unit.is_empty()
            || p.minimum_units != 0
            || p.billing_increment != 1
            || p.price_version != t.version
            || p.currency != t.currency
            || t.components
                .iter()
                .any(|c| c.max_assets != 1 || c.scope != "request")
        {
            return Err(invalid());
        }
        let exposure = match (t.profile, p.unit) {
            (Profile::SpeechTokens, _) => {
                self.token_bound()?;
                return Ok(compiled.upper_bound_peta());
            }
            (Profile::AsrDuration, Unit::Seconds) => p.max_units * 1000,
            (Profile::TtsCharacters, Unit::Characters) => p.max_units,
            _ => return Err(invalid()),
        };
        if t.components[0]
            .maximum
            .parse::<u64>()
            .map_err(|_| invalid())?
            < exposure
        {
            return Err(invalid());
        }
        Ok(compiled.upper_bound_peta())
    }

    pub(super) fn settle(&self, usage: &Usage) -> Result<Charge> {
        if usage
            .observed_units
            .is_some_and(|n| n > self.pricing.max_units)
        {
            return Err(Error::Protocol(
                "supplier exceeded funded speech unit exposure".into(),
            ));
        }
        match &self.tariff {
            Some(t) => t
                .compile()?
                .settle(UsageFacts::Speech(self.pricing.unit, usage)),
            None => Ok(Charge {
                peta: usage.final_cost(&self.pricing)?,
                statement: None,
            }),
        }
    }
}

pub(crate) fn validate_models(a: &AccountingConfig) -> Result<()> {
    if a.speech_models.len() > 4096 || !a.speech_models.is_empty() && a.batch_records > 256 {
        return Err(Error::Config(
            "speech models/batch_records exceed WAL bounds".into(),
        ));
    }
    if crate::json::to_vec(&a.speech_models)?.len() > 1024 * 1024 {
        return Err(Error::Config("speech price book exceeds WAL bound".into()));
    }
    let mut routes = std::collections::HashSet::new();
    for p in &a.speech_models {
        let reserve = p.upper_bound()?;
        if !p.route.starts_with('/') || p.route.len() > 1024 || !routes.insert(&p.route) {
            return Err(Error::Config(
                "invalid/duplicate speech billing route".into(),
            ));
        }

        if !a
            .accounts
            .iter()
            .any(|account| account.currency == p.pricing.currency)
        {
            return Err(Error::Config(
                "speech currency has no funded account".into(),
            ));
        }
        for account in a
            .accounts
            .iter()
            .filter(|account| account.currency == p.pricing.currency)
        {
            if u128::from(account.grant_quanta) * accounting::QUANTUM < reserve {
                return Err(Error::Config(
                    "account grant cannot cover maximum speech reservation".into(),
                ));
            }
        }
    }
    Ok(())
}
pub(crate) fn validate_routes(
    c: &crate::config::Config,
    registry: &crate::plugin::Registry,
) -> Result<()> {
    use crate::protocol::operations::speech_ws::Backend;
    let Some(a) = c.access.as_ref().and_then(|a| a.accounting.as_ref()) else {
        return Ok(());
    };
    for p in &a.speech_models {
        let r = c
            .routes
            .iter()
            .find(|r| r.path == p.route)
            .ok_or_else(|| Error::Config("speech billing route is missing".into()))?;
        let adapter = registry.adapter(&r.upstream_protocol)?;
        let backend = adapter
            .operation()
            .and_then(|s| s.speech_websocket())
            .ok_or_else(|| Error::Config("speech pricing requires a speech WS backend".into()))?;
        let expected = match backend {
            Backend::Paraformer => Unit::Seconds,
            Backend::Cosyvoice => Unit::Characters,
        };
        if r.upstream_model.as_deref() != Some(&p.pricing.model) || p.pricing.unit != expected {
            return Err(Error::Config(
                "speech billing model/unit does not match fixed backend".into(),
            ));
        }
    }
    Ok(())
}
impl Ticket {
    /// Pin tenant execution capacity for the entire native WS connection,
    /// including the interval before a billable run-task is submitted.
    pub(crate) fn admit_speech_connection(&mut self, model: &str) -> Result<()> {
        if !self.allows_model(model) {
            return Err(Rejection::Forbidden.error());
        }
        let key = &self.snapshot.keys[self.key];
        if self.execution.is_none() {
            self.execution = Some(key.tenant.execution.acquire().map_err(Rejection::error)?);
        }
        Ok(())
    }
    pub(crate) fn admit_speech(
        &mut self,
        model: &str,
        policy: Option<(usize, &SpeechModelConfig)>,
        task_id: &str,
        coverage_floor: u64,
    ) -> Result<()> {
        if self.reservation.is_some() {
            return Err(Rejection::InvalidRequest.error());
        }
        self.admit_speech_connection(model)?;
        if let Some((_, policy)) = policy {
            self.hold_media_tokens(policy.token_bound()?)?;
        }
        let key = &self.snapshot.keys[self.key];
        let Some(accounting) = &self.snapshot.shared.accounting else {
            return Ok(());
        };
        let (index, policy) = policy.ok_or_else(|| {
            Error::Config("funded speech route requires explicit speech pricing".into())
        })?;
        let config = self
            .snapshot
            .shared
            .accounting_config
            .as_ref()
            .expect("funded config");
        if coverage_floor == 0 || coverage_floor > policy.pricing.max_units {
            return Err(Rejection::InvalidRequest.error());
        }
        if config.speech_models.get(index) != Some(policy) || policy.pricing.model != model {
            return Err(Rejection::Forbidden.error());
        }
        let account = key
            .account_index
            .ok_or_else(|| Rejection::Forbidden.error())?;
        if config.accounts[account].currency != policy.pricing.currency {
            return Err(Rejection::Forbidden.error());
        }
        let mut reservation = accounting
            .reserve(account, policy.upper_bound()?, policy.token_bound()?)
            .map_err(Rejection::error)?;
        let record = reservation.record_mut();
        record.tenant_id = key.tenant.config.id;
        record.credential_id = key.id;
        record.model_index = 0x8000_0000 | index as u32;
        record.price_version = policy.pricing.price_version;
        record.speech = Some(Box::new(SpeechEvidence {
            policy: policy.clone(),
            task_id: task_id.into(),
            statement: None,
            usage: Usage {
                coverage_floor,
                ..Usage::default()
            },
        }));
        self.reservation = Some(reservation);
        Ok(())
    }
    /// Raise a streaming task's cross-check after its bounded input has arrived.
    /// The full-task hold was already reserved; this never releases money.
    pub(crate) fn speech_coverage(&mut self, units: u64) -> Result<()> {
        if let Some(reservation) = &mut self.reservation {
            let evidence = reservation
                .record_mut()
                .speech
                .as_mut()
                .ok_or_else(|| Error::Protocol("missing speech hold".into()))?;
            if units < evidence.usage.coverage_floor || units > evidence.policy.pricing.max_units {
                return Err(Error::Protocol("invalid streaming speech coverage".into()));
            }
            evidence.usage.coverage_floor = units;
        }
        Ok(())
    }
    pub(crate) fn speech_usage(&mut self, usage: &Usage) -> Result<()> {
        if self.invalidated {
            return Ok(());
        }
        if self.final_usage {
            if self
                .reservation
                .as_mut()
                .and_then(|r| r.record_mut().speech.as_deref())
                .is_some_and(|e| &e.usage == usage)
            {
                return Ok(());
            }
            self.invalidate_usage();
            return Err(Error::Protocol("conflicting terminal speech usage".into()));
        }
        let result = self.speech_usage_inner(usage);
        if result.is_err() {
            self.invalidate_usage();
        }
        result
    }
    fn speech_usage_inner(&mut self, usage: &Usage) -> Result<()> {
        let Some(reservation) = &mut self.reservation else {
            return Ok(());
        };
        let evidence = reservation
            .record_mut()
            .speech
            .as_mut()
            .ok_or_else(|| Error::Protocol("missing speech hold".into()))?;
        if evidence.usage.coverage_floor != usage.coverage_floor {
            return Err(Error::Protocol("speech coverage bound changed".into()));
        }
        evidence.usage = usage.clone();
        if usage
            .observed_units
            .is_some_and(|n| n > evidence.policy.pricing.max_units)
        {
            return Err(Error::Protocol(
                "supplier exceeded funded speech unit exposure".into(),
            ));
        }
        if evidence.policy.has_terminal(usage) {
            let charge = evidence.policy.settle(usage)?;
            let counts = if evidence.policy.token_priced() {
                usage.terminal_tokens.map(|(i, o)| TokenCounts {
                    input: Some(i),
                    output: Some(o),
                    ..TokenCounts::default()
                })
            } else {
                None
            };
            if let Some(tokens) = counts {
                self.usage.input_tokens = tokens.input;
                self.usage.output_tokens = tokens.output;
            }
            evidence.statement = charge.statement;
            reservation
                .commit(counts, charge.peta)
                .map_err(Rejection::error)?;
            self.final_usage = true;
        }
        Ok(())
    }
}
