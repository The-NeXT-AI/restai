//! A whole-session hold on the same account/grant/WAL used by HTTP requests.
use super::*;
use crate::kernel::billing::realtime::Usage;
use crate::websocket::{BillingEvidence, ModelPolicy};

impl Ticket {
    pub(crate) fn admit_websocket(
        &mut self,
        model: &str,
        policy: Option<&ModelPolicy>,
    ) -> Result<()> {
        if self.reservation.is_some() || self.token_hold.is_some() {
            return Err(Rejection::InvalidRequest.error());
        }
        if !self.allows_model(model) {
            return Err(Rejection::Forbidden.error());
        }
        let key = &self.snapshot.keys[self.key];
        self.execution = Some(key.tenant.execution.acquire().map_err(Rejection::error)?);
        if !self.requires_metering() {
            return Ok(());
        }
        let policy = policy.ok_or_else(|| Rejection::InvalidRequest.error())?;
        let tokens = policy
            .max_input_tokens
            .checked_add(policy.max_output_tokens)
            .ok_or_else(|| Rejection::InvalidRequest.error())?;
        if let Some(window) = &key.tenant.tokens {
            self.token_hold = Some((
                window
                    .reserve(self.snapshot.now(), tokens)
                    .map_err(Rejection::error)?,
                tokens,
            ));
        }
        if let Some(accounting) = &self.snapshot.shared.accounting {
            let account = key
                .account_index
                .ok_or_else(|| Rejection::Forbidden.error())?;
            let account_config = &self
                .snapshot
                .shared
                .accounting_config
                .as_ref()
                .expect("funded config")
                .accounts[account];
            if account_config.currency != policy.pricing.currency {
                return Err(Rejection::Forbidden.error());
            }
            // A WS policy supplies its own session price. An HTTP tariff can
            // never authorize, or be used to replay, a WS debit.
            let model_index = self
                .snapshot
                .model_bindings
                .get(model)
                .and_then(|b| b.priced)
                .filter(|&i| self.snapshot.models[i].binding.is_none())
                .ok_or_else(|| Rejection::Forbidden.error())?;
            let mut reservation = accounting
                .reserve(
                    account,
                    policy
                        .pricing
                        .upper_bound(policy.max_input_tokens, policy.max_output_tokens)?,
                    tokens,
                )
                .map_err(Rejection::error)?;
            let record = reservation.record_mut();
            record.tenant_id = key.tenant.config.id;
            record.credential_id = key.id;
            record.model_index = model_index as u32;
            record.price_version = policy.price_version;
            record.realtime = Some(Box::new(BillingEvidence {
                policy: policy.clone(),
                observed: Usage::default(),
                completed_responses: 0,
                complete: false,
            }));
            self.reservation = Some(reservation);
        }
        self.end_reading();
        Ok(())
    }
    pub(crate) fn websocket_usage(
        &mut self,
        policy: &ModelPolicy,
        usage: &Usage,
        responses: usize,
        complete: bool,
    ) -> Result<()> {
        if self.invalidated {
            return Ok(());
        }
        if self.final_usage {
            if self
                .reservation
                .as_mut()
                .and_then(|r| r.record_mut().realtime.as_deref())
                .is_some_and(|e| {
                    complete
                        && e.completed_responses == responses
                        && &e.observed == usage
                        && &e.policy == policy
                })
            {
                return Ok(());
            }
            self.invalidate_usage();
            return Err(Error::Protocol(
                "conflicting terminal realtime usage".into(),
            ));
        }
        let input = usage.input.total()?;
        let output = usage.output.total()?;
        let cost = policy.pricing.cost(usage)?;
        self.usage = BillingRecord {
            input_tokens: Some(input),
            output_tokens: Some(output),
            cached_input_tokens: Some(usage.cached.total()?),
            ..BillingRecord::default()
        };
        if let Some(reservation) = &mut self.reservation {
            let record = reservation.record_mut();
            record.usage = TokenCounts::from_record(&self.usage);
            let evidence = record.realtime.as_mut().expect("WebSocket hold");
            evidence.observed = usage.clone();
            evidence.completed_responses = responses;
            evidence.complete = complete;
            if complete {
                reservation
                    .final_usage(TokenCounts::from_record(&self.usage), cost)
                    .map_err(Rejection::error)?;
            }
        }
        if input > policy.max_input_tokens
            || output > policy.max_output_tokens
            || responses > policy.max_responses
        {
            self.invalidate_usage();
            return Err(Error::Protocol(
                "provider exceeded funded WebSocket session exposure".into(),
            ));
        }
        if complete {
            self.final_usage = true;
        }
        Ok(())
    }
}
