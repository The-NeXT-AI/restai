//! Central, fixed-deadline permits. Money is NEVER refunded by permit expiry.
use super::*;
use tokio_util::sync::CancellationToken;
#[derive(Clone, Deserialize)]
pub(super) struct Policy {
    pub parent_key_id: String,
}
#[derive(Clone, Deserialize)]
struct PermitWire {
    admission_id: String,
    valid_for_ms: u64,
}
pub(crate) struct Admission {
    pub(super) id: String,
    pub(crate) stop: CancellationToken,
    done: CancellationToken,
    pub(super) used: AtomicBool,
    portal: std::sync::Weak<Portal>,
}
impl Drop for Admission {
    fn drop(&mut self) {
        self.done.cancel();
        let Some(portal) = self.portal.upgrade() else {
            return;
        };
        if let Ok(mut requests) = portal.shared.grant_requests.lock() {
            requests.remove(&format!("admission:{}", self.id));
        }
        let body = serde_json::json!({"admission_id":self.id,"node_id":portal.shared.config.node_id,"boot":portal.shared.boot});
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = request(
                    &portal.client,
                    &portal.shared,
                    "delegation/release",
                    Some(&body),
                )
                .await;
            });
        }
    }
}
impl Portal {
    pub(super) async fn admission(
        self: &Arc<Self>,
        raw: &str,
        path: &str,
        protocol: &str,
        ip: Option<&str>,
    ) -> Result<Arc<Admission>> {
        let start = Instant::now();
        let mut body = serde_json::json!({"key":raw,"node_id":self.shared.config.node_id,"boot":self.shared.boot,"request_id":uuid()?,"path":path,"protocol":protocol});
        if let Some(ip) = ip {
            body["client_ip"] = serde_json::json!(ip);
        }
        let value = request(
            &self.client,
            &self.shared,
            "delegation/acquire",
            Some(&body),
        )
        .await?;
        let wire: PermitWire = serde_json::from_value(value).map_err(|_| unavailable())?;
        if wire.admission_id.len() != 36 || wire.valid_for_ms == 0 || wire.valid_for_ms > 3_600_000
        {
            return Err(unavailable());
        }
        let guard = Arc::new(Admission {
            id: wire.admission_id,
            stop: CancellationToken::new(),
            done: CancellationToken::new(),
            used: AtomicBool::new(false),
            portal: Arc::downgrade(self),
        });
        let stop = guard.stop.clone();
        let done = guard.done.clone();
        let portal = Arc::downgrade(self);
        let id = guard.id.clone();
        let deadline =
            tokio::time::Instant::from_std(start + Duration::from_millis(wire.valid_for_ms));
        tokio::spawn(async move {
            loop {
                tokio::select! {biased;_=done.cancelled()=>break,_=tokio::time::sleep_until(deadline)=>{stop.cancel();break;},_=tokio::time::sleep(Duration::from_millis(1000))=>{}}
                let Some(portal) = portal.upgrade() else {
                    stop.cancel();
                    break;
                };
                let body = serde_json::json!({"admission_id":id,"node_id":portal.shared.config.node_id,"boot":portal.shared.boot});
                let result = tokio::select! {biased;_=done.cancelled()=>break,_=tokio::time::sleep_until(deadline)=>{stop.cancel();break;},result=request(&portal.client,&portal.shared,"delegation/check",Some(&body))=>result};
                if result.is_err() {
                    stop.cancel();
                    break;
                }
            }
        });
        Ok(guard)
    }
    /// One-use browser ticket in subprotocol, never URL, cookie, or a reusable API key.
    pub(crate) async fn exchange_browser_ticket<B>(
        self: &Arc<Self>,
        req: &mut http::Request<B>,
        path: &str,
        model: &str,
    ) -> Result<bool> {
        let mut values = req.headers().get_all("sec-websocket-protocol").iter();
        let Some(value) = values.next() else {
            return Ok(false);
        };
        if values.next().is_some() {
            return Err(denied());
        }
        let value = value.to_str().map_err(|_| denied())?;
        if !value.contains("restai-ticket.") {
            return Ok(false);
        }
        let parts: Vec<_> = value.split(',').map(str::trim).collect();
        if parts.len() != 2 || parts[0] != "restai" {
            return Err(denied());
        }
        let ticket = parts[1]
            .strip_prefix("restai-ticket.")
            .filter(|s| s.len() <= 128)
            .ok_or_else(denied)?;
        for header in [
            "authorization",
            "x-api-key",
            "x-goog-api-key",
            "x-restai-upstream-key",
        ] {
            if req.headers().contains_key(header) {
                return Err(denied());
            }
        }
        let mut origins = req.headers().get_all("origin").iter();
        let origin = origins
            .next()
            .and_then(|v| v.to_str().ok())
            .ok_or_else(denied)?;
        if origins.next().is_some() {
            return Err(denied());
        }
        let body = serde_json::json!({"ticket":ticket,"node_id":self.shared.config.node_id,"boot":self.shared.boot,"origin":origin,"path":path,"model":model});
        let value = request(
            &self.client,
            &self.shared,
            "delegation/exchange",
            Some(&body),
        )
        .await?;
        let key = value["key"]
            .as_str()
            .filter(|s| s.starts_with("rds_") && s.len() < 128)
            .ok_or_else(unavailable)?;
        let mut authorization =
            http::HeaderValue::from_str(&format!("Bearer {key}")).map_err(|_| unavailable())?;
        authorization.set_sensitive(true);
        req.headers_mut().remove("sec-websocket-protocol");
        req.headers_mut()
            .insert(http::header::AUTHORIZATION, authorization);
        Ok(true)
    }
}
