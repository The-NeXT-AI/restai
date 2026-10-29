//! Non-token speech holds use the same account/grant/completion WAL as HTTP tokens.
use super::*;
use crate::billing::speech::{Pricing, Unit, Usage};
use serde::{Deserialize, Serialize};
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechModelConfig {
    pub route: String,
    pub pricing: Pricing,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechEvidence {
    pub policy: SpeechModelConfig,
    pub task_id: String,
    pub usage: Usage,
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
        p.pricing.validate()?;
        if !p.route.starts_with('/') || p.route.len() > 1024 || !routes.insert(&p.route) {
            return Err(Error::Config(
                "invalid/duplicate speech billing route".into(),
            ));
        }
        let reserve = p.pricing.upper_bound()?;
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
        if key.tenant.tokens.is_some() {
            return Err(Error::Unsupported(
                "speech units cannot use token TPM".into(),
            ));
        }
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
        self.admit_speech_connection(model)?;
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
            .reserve(account, policy.pricing.upper_bound()?, 0)
            .map_err(Rejection::error)?;
        let record = reservation.record_mut();
        record.tenant_id = key.tenant.config.id;
        record.credential_id = key.id;
        record.model_index = 0x8000_0000 | index as u32;
        record.price_version = policy.pricing.price_version;
        record.speech = Some(Box::new(SpeechEvidence {
            policy: policy.clone(),
            task_id: task_id.into(),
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
        if usage.complete {
            let cost = usage.final_cost(&evidence.policy.pricing)?;
            reservation.final_speech(cost).map_err(Rejection::error)?;
            self.final_usage = true;
        }
        Ok(())
    }
}
