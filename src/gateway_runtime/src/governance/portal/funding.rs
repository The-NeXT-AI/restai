//! Request-scoped text credit. A provider must pause before each extension.
//! Standard streams keep their complete output ceiling until terminal evidence.
use super::*;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Bounds {
    pub model: String,
    pub price_version: String,
    pub input: u64,
    pub output: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<u64>,
}
impl Bounds {
    pub fn quote(&self, model: &Model, output: u64) -> Result<(u128, u64, u64)> {
        if self.model != model.model
            || self.price_version != model.price_version
            || self.input == 0
            || self.input > model.max_input_tokens.unwrap_or_default()
            || output > self.output
            || self.output > model.max_output_tokens.unwrap_or_default()
        {
            return Err(denied());
        }
        let price = model.compiled.as_ref().ok_or_else(unavailable)?;
        Ok((
            price.text_upper_bound(self.input, output)?,
            self.input.checked_add(output).ok_or_else(denied)?,
            output,
        ))
    }
    pub fn initial(&self, model: &Model) -> Result<(u128, u64, u64)> {
        self.quote(model, self.step.unwrap_or(self.output))
    }
}

impl Ticket {
    pub(crate) fn configure_funding(&mut self, input: Option<u64>, stream: Option<&reqwest::Url>) {
        if self.admission.is_none() && self.sales_stop.is_none() {
            self.verified_input = input;
            self.window = stream
                .and_then(|url| self.portal.shared.config.stream_windows.get(url.as_str()))
                .cloned();
        }
    }
    pub(super) fn text_bounds(&self, m: &Model, requested: Option<u64>) -> Result<Option<Bounds>> {
        if self.admission.is_some()
            || m.media
            || (m.metered_plan.is_some() && m.metering_profile.as_deref() != Some("text-tokens-v1"))
        {
            return Ok(None);
        }
        let max = m.max_input_tokens.ok_or_else(unavailable)?;
        let output = requested.unwrap_or(m.max_output_tokens.unwrap_or_default());
        let input = self.verified_input.unwrap_or(max).min(max);
        let step = self.window.as_ref().map(|w| w.step).filter(|&n| n < output);
        if step.is_some_and(|n| output.div_ceil(n) > 128) {
            return Err(denied());
        }
        if output == 0
            || (step.is_none()
                && input == max
                && !(m.metered_plan.is_some()
                    && self.portal.shared.config.request_output_bound
                    && requested.is_some()))
        {
            return Ok(None);
        }
        Ok(Some(Bounds {
            model: m.model.clone(),
            price_version: m.price_version.clone(),
            input,
            output,
            step,
        }))
    }
    pub(crate) fn credit_headers(&self, headers: &mut http::HeaderMap) -> Result<()> {
        if let Some(r) = &self.reservation
            && let Some(nonce) = &r.credit_id
        {
            headers.insert(
                "x-restai-credit-id",
                nonce.parse().map_err(|_| unavailable())?,
            );
            headers.insert(
                "x-restai-output-limit",
                http::HeaderValue::from(r.output_cap),
            );
        }
        Ok(())
    }
    pub(crate) fn windowed(&self) -> bool {
        self.reservation
            .as_ref()
            .is_some_and(|r| r.credit_id.is_some())
    }

    pub(crate) async fn advance(&mut self, raw: &[u8]) -> Result<()> {
        if self.invalidated || self.charge_peta.is_some() || !self.dispatched {
            return Err(denied());
        }
        let id = self.correlation().ok_or_else(unavailable)?;
        let r = self.reservation.as_mut().ok_or_else(unavailable)?;
        let nonce = r.credit_id.as_ref().ok_or_else(denied)?;
        let b = r.model.text_reservation.as_ref().ok_or_else(denied)?;
        let step = b.step.ok_or_else(denied)?;
        let w = self.window.as_ref().ok_or_else(denied)?;
        let from = r.output_cap;
        if from >= b.output || raw != from.to_string().as_bytes() {
            return Err(denied());
        }
        let to = from.saturating_add(step).min(b.output);
        let (money, tokens, _) = b.quote(&r.model, to)?;
        let s = &self.portal.shared;
        let data = serde_json::json!({"node_id":s.config.node_id,"boot":s.boot,"grant_id":r.grant.wire.grant_id,"event_id":id,"from":from,"to":to});
        let reply = request(&self.portal.client, s, "grants/advance", Some(&data)).await?;
        if reply["event_id"] != id
            || reply["grant_id"] != r.grant.wire.grant_id
            || reply["output"] != to
            || reply["money_peta"] != money.to_string()
            || reply["tokens"] != tokens.to_string()
        {
            return Err(unavailable());
        }
        // The Portal has committed the hold. Even a lost upstream ACK must
        // retain it. On recovery the original intent expands at the authority.
        r.money = money;
        r.tokens = tokens;
        r.output_cap = to;
        let response = self
            .portal
            .client
            .post(&w.ack_url)
            .json(&serde_json::json!({
                "credit_id":nonce,"output_limit":to
            }))
            .send()
            .await
            .map_err(|_| unavailable())?;
        if response.status() != http::StatusCode::NO_CONTENT {
            return Err(unavailable());
        }
        Ok(())
    }
}
