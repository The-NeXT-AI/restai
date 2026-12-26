//! Cluster-wide execution permits. Expiring a permit never releases escrow.
use super::*;
use tokio_util::sync::CancellationToken;

pub(super) struct Lease {
    pub id: String,
    portal: std::sync::Weak<Portal>,
    done: CancellationToken,
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.done.cancel();
        let Some(portal) = self.portal.upgrade() else {
            return;
        };
        if let Ok(mut requests) = portal.shared.grant_requests.lock() {
            requests.remove(&format!("sales:{}", self.id));
        }
        let body = serde_json::json!({"id": self.id, "node_id":portal.shared.config.node_id, "boot":portal.shared.boot});
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = request(&portal.client, &portal.shared, "sales/release", Some(&body)).await;
            });
        }
    }
}

impl Ticket {
    pub(crate) fn allows_provider(&self, model: &str, provider: Option<&str>) -> bool {
        self.binding.sales_revision.is_none()
            || self.binding.models.iter().any(|m| {
                m.model == model
                    && (m.sales_providers.is_empty()
                        || provider
                            .is_some_and(|p| m.sales_providers.iter().any(|allowed| allowed == p)))
            })
    }

    pub(super) async fn sales_permit(&mut self, name: &str, tokens: Option<u64>) -> Result<()> {
        let Some(revision) = self.binding.sales_revision else {
            return Ok(());
        };
        let provider = self.runtime_channel.as_ref().map(|c| c.provider.as_str());
        if !self.allows_provider(name, provider) || self.sales.is_some() {
            return Err(denied());
        }
        let start = tokio::time::Instant::now();
        let id = uuid()?;
        let group = self
            .binding
            .models
            .iter()
            .find(|m| m.model == name)
            .and_then(|m| m.sales_group.as_deref());
        let mut body = serde_json::json!({"revision":revision,"route":group,"customer":self.binding.sales_customer,"id":id,"key":self.authorization,
            "node_id":self.portal.shared.config.node_id,"boot":self.portal.shared.boot,
            "model":name,"provider":provider,"tokens":tokens.map(|t|t.to_string())});
        if let Some(ip) = &self.client_ip {
            body["client_ip"] = serde_json::json!(ip)
        }
        let stop = self.sales_stop.clone().ok_or_else(unavailable)?;
        let done = CancellationToken::new();
        self.sales = Some(Lease {
            id,
            portal: Arc::downgrade(&self.portal),
            done: done.clone(),
        });
        let response = request(
            &self.portal.client,
            &self.portal.shared,
            "sales/acquire",
            Some(&body),
        )
        .await?;
        let ms = response["valid_for_ms"]
            .as_u64()
            .filter(|n| (1..=3_600_000).contains(n))
            .ok_or_else(unavailable)?;
        let deadline = start + Duration::from_millis(ms);
        if deadline <= tokio::time::Instant::now() {
            return Err(denied());
        }
        tokio::spawn(async move {
            tokio::select! { biased; _=done.cancelled()=>{}, _=tokio::time::sleep_until(deadline)=>stop.cancel() }
        });
        Ok(())
    }

    pub(crate) async fn byok_sales_permit(&mut self, name: &str) -> Result<()> {
        // No platform quote to prove an upper token bound. A configured TPM limit
        // must fail closed while concurrency and RPM still work for BYOK.
        self.sales_permit(name, None).await
    }
}
