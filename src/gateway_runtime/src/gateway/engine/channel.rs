//! One authenticated channel resolver for media and duplex entry points.
use super::*;
impl PreparedGateway {
    pub(super) async fn select_transport(
        &self,
        index: usize,
        model: &str,
        ticket: Option<&RequestTicket>,
        credential: Option<&crate::config::Credential>,
        identity: Option<(u64, u64)>,
        manual: Option<&str>,
    ) -> Result<(usize, Option<crate::routing::Lease>, Option<ScopePermit>)> {
        if !self.routing.has_path(index) {
            return Ok((index, None, None));
        }
        let missing = AtomicBool::new(false);
        let selected = self
            .routing
            .resolve(
                index,
                model,
                None,
                identity,
                manual,
                |target| {
                    let r = &self.routes[target];
                    let keyed = !r.byok || credential.is_some();
                    if !keyed {
                        missing.store(true, Ordering::Relaxed);
                    }
                    keyed
                        && r.portal_channel.as_ref().is_none_or(|c| c.available())
                        && ticket.is_none_or(|t| {
                            t.allows_channel(r.authorization_model(model), r.byok)
                                && t.allows_provider(
                                    r.authorization_model(model),
                                    r.portal_channel.as_deref(),
                                )
                        })
                },
                |target| match self.routes[target]
                    .upstream_admission
                    .acquire(self.upstream_limit)
                {
                    Ok(p) => Ok(Some(p)),
                    Err(Error::Busy) => Ok(None),
                    Err(e) => Err(e),
                },
            )
            .await;
        match selected {
            Ok((selection, permit)) => Ok((selection.route, Some(selection.lease), Some(permit))),
            Err(Error::Policy { status, .. })
                if missing.load(Ordering::Relaxed)
                    && matches!(
                        status,
                        StatusCode::FORBIDDEN | StatusCode::SERVICE_UNAVAILABLE
                    ) =>
            {
                Err(Error::Policy {
                    status: StatusCode::UNAUTHORIZED,
                    reason: "invalid_byok_key",
                    retry_after: None,
                })
            }
            Err(e) => Err(e),
        }
    }
    pub(super) fn transport_manual<B>(&self, req: &Request<B>) -> Result<Option<String>> {
        let Some(name) = self.routing.manual_header() else {
            return Ok(None);
        };
        let mut values = req.headers().get_all(name).iter();
        let value = values.next();
        if values.next().is_some() {
            return Err(Error::Invalid("duplicate manual channel header".into()));
        }
        value
            .map(|v| {
                let v = v
                    .to_str()
                    .map_err(|_| Error::Invalid("invalid manual channel".into()))?;
                if v.is_empty()
                    || v.len() > 128
                    || !v
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
                {
                    return Err(Error::Invalid("invalid manual channel".into()));
                }
                Ok(v.to_owned())
            })
            .transpose()
    }
    pub(super) fn transport_model<B>(&self, req: &Request<B>, index: usize) -> Result<String> {
        let Some(query) = req.uri().query() else {
            return if self.routing.has_path(index) {
                Err(Error::Invalid(
                    "Portal WebSocket requires ?model=<public model>".into(),
                ))
            } else {
                Ok(self.routes[index]
                    .effective_model
                    .as_deref()
                    .unwrap_or("")
                    .into())
            };
        };
        let url = reqwest::Url::parse(&format!("http://localhost/?{query}"))
            .map_err(|_| Error::Invalid("invalid model query".into()))?;
        let pairs: Vec<_> = url.query_pairs().collect();
        if pairs.len() != 1
            || pairs[0].0 != "model"
            || pairs[0].1.is_empty()
            || pairs[0].1.len() > 256
        {
            return Err(Error::Invalid(
                "only one model query is permitted; credentials belong in headers".into(),
            ));
        }
        let model = pairs[0].1.to_string();
        if !self.routing.has_path(index)
            && self.routes[index].effective_model.as_deref() != Some(&model)
        {
            return Err(Error::Invalid("WebSocket model is fixed by route".into()));
        }
        Ok(model)
    }
    pub(super) async fn authenticate_transport(
        &self,
        headers: &http::HeaderMap,
        peer: Option<crate::access::TransportPeer>,
        index: usize,
    ) -> Result<Option<RequestTicket>> {
        let route = &self.routes[index];
        if let Some(access) = &self.access {
            access
                .admit_peer(peer.as_ref())
                .map_err(crate::access::Rejection::error)?;
            let key = access
                .authenticate_index(headers, route.access_route_id)
                .map_err(crate::access::Rejection::error)?;
            Ok(Some(RequestTicket::Local(Box::new(
                access.begin(key).map_err(crate::access::Rejection::error)?,
            ))))
        } else if let Some(portal) = &self.portal {
            Ok(Some(RequestTicket::Portal(Box::new(
                portal
                    .authenticate(
                        headers,
                        &route.config.client_protocol,
                        &route.config.path,
                        peer.map(|p| p.0),
                    )
                    .await?,
            ))))
        } else {
            Ok(None)
        }
    }
    pub(super) fn transport_credential<B>(
        &self,
        req: &Request<B>,
        index: usize,
        model: &str,
    ) -> Result<Option<crate::config::Credential>> {
        let entry = &self.routes[index];
        if !entry.byok_exposed {
            return Ok(None);
        }
        let byok = self
            .byok
            .as_ref()
            .ok_or_else(|| Error::Config("missing BYOK configuration".into()))?;
        let mut key = if entry.byok {
            Some(byok.credential(req.headers())?)
        } else {
            byok.optional_credential(req.headers())?
        };
        if let Some(key) = &mut key {
            byok.bind_request(key, &entry.config.path, model)?;
        }
        Ok(key)
    }
}
