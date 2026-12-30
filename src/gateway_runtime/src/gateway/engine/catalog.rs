//! Gateway-owned model discovery. Never queries upstreams or reserves inference credit.
use super::*;
use std::collections::{BTreeMap, HashMap, HashSet};

pub(super) struct MetadataAuth {
    local: Option<usize>,
    pub(super) portal: Option<crate::portal::Ticket>,
}
struct Candidate {
    route: usize,
    identity: Arc<str>,
    provider: Option<Arc<str>>,
    peer: Option<Arc<str>>,
}
pub(super) struct CatalogModel {
    id: String,
    candidates: Vec<Candidate>,
}
impl CatalogModel {
    pub(super) fn prepare(config: &Config, registry: &Registry) -> Result<Vec<Self>> {
        let mut models: BTreeMap<String, Vec<Candidate>> = BTreeMap::new();
        let effective =
            |protocol: &str, url: &str, model: Option<&str>| -> Result<Option<String>> {
                if let Some(model) = model {
                    return Ok(Some(model.into()));
                }
                let url = reqwest::Url::parse(url).expect("validated URL");
                Ok(registry
                    .adapter(protocol)?
                    .path_metadata(url.path())
                    .ok()
                    .flatten()
                    .map(|m| m.model))
            };
        // Resolve each deployment identity once, even when thousands of public
        // aliases reuse a large candidate group. Catalog entries share the text.
        let mut identities = HashMap::new();
        for deployment in &config.routing.deployments {
            let identity = if let Some(model) = &deployment.metering_model {
                Some(model.clone())
            } else {
                effective(
                    &deployment.protocol,
                    &deployment.url,
                    deployment.model.as_deref(),
                )?
            };
            identities.insert(
                deployment.id.as_str(),
                (
                    identity.map(Arc::<str>::from),
                    deployment.peer_id().map(Arc::<str>::from),
                ),
            );
        }
        let paths: HashMap<&str, usize> = config
            .routes
            .iter()
            .enumerate()
            .map(|(i, r)| (r.path.as_str(), i))
            .collect();
        let mut routed_paths = HashSet::new();
        for rule in &config.routing.models {
            let route = paths[rule.path.as_str()];
            routed_paths.insert(rule.path.as_str());
            // A wildcard rule routes unknown models; it exposes no fixed model
            // identity for discovery.
            if rule.model == "*" {
                continue;
            }
            for id in &rule.deployments {
                let (identity, peer) = identities[id.as_str()].clone();
                let identity = identity.unwrap_or_else(|| Arc::from(rule.model.as_str()));
                models
                    .entry(rule.model.clone())
                    .or_default()
                    .push(Candidate {
                        route,
                        identity,
                        peer,
                        provider: config
                            .portal_channels
                            .get(id)
                            .map(|c| Arc::from(c.provider.as_str())),
                    });
            }
        }
        for (index, route) in config.routes.iter().enumerate() {
            if routed_paths.contains(route.path.as_str())
                || (route.portal_models
                    && crate::config::catalog_protocols::is_pending(&route.upstream_url))
            {
                continue;
            }
            let upstream = effective(
                &route.upstream_protocol,
                &route.upstream_url,
                route.upstream_model.as_deref(),
            )?;
            let client = registry
                .adapter(&route.client_protocol)?
                .path_metadata(&route.path)?
                .map(|m| m.model);
            if let Some(public) = client.or_else(|| upstream.clone()) {
                let authorization = upstream.unwrap_or_else(|| public.clone());
                models.entry(public).or_default().push(Candidate {
                    route: index,
                    identity: authorization.into(),
                    provider: None,
                    peer: None,
                });
            }
        }
        Ok(models
            .into_iter()
            .map(|(id, candidates)| Self { id, candidates })
            .collect())
    }
}
impl PreparedGateway {
    pub(super) async fn metadata_auth(&self, req: &http::request::Parts) -> Result<MetadataAuth> {
        let local = if let Some(plan) = &self.access {
            plan.admit_peer(req.extensions.get::<crate::access::TransportPeer>())
                .map_err(crate::access::Rejection::error)?;
            Some(
                plan.authenticate_key(&req.headers)
                    .map_err(crate::access::Rejection::error)?,
            )
        } else {
            None
        };
        let portal = if let Some(portal) = &self.portal {
            Some(
                portal
                    .authenticate_catalog(
                        &req.headers,
                        req.extensions
                            .get::<crate::access::TransportPeer>()
                            .map(|p| p.0),
                    )
                    .await?,
            )
        } else {
            None
        };
        if let Some(key) = &self.gateway_key
            && req.extensions.get::<federation::Caller>().is_none()
        {
            let mut headers = req.headers.get_all(header::AUTHORIZATION).iter();
            let supplied = headers
                .next()
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer "));
            if headers.next().is_some()
                || !supplied.is_some_and(|s| constant_time_eq(s.as_bytes(), key.as_bytes()))
            {
                return Err(Error::Policy {
                    status: StatusCode::UNAUTHORIZED,
                    reason: "invalid_credentials",
                    retry_after: None,
                });
            }
        }
        Ok(MetadataAuth { local, portal })
    }
    pub(super) fn metadata_allows(
        &self,
        auth: &MetadataAuth,
        route: &PreparedRoute,
        model: &str,
    ) -> bool {
        self.access
            .as_ref()
            .zip(auth.local)
            .is_none_or(|(plan, key)| {
                plan.key_allows_route(key, route.access_route_id)
                    && plan.key_allows_model(key, model)
            })
            && auth.portal.as_ref().is_none_or(|ticket| {
                ticket.allows_route(&route.config.path) && ticket.allows_model(model)
            })
    }
    pub(super) async fn list_models(
        &self,
        req: &http::request::Parts,
    ) -> Result<Response<WireBody>> {
        if req.method != http::Method::GET {
            return Ok(Response::builder()
                .status(StatusCode::METHOD_NOT_ALLOWED)
                .header(header::ALLOW, "GET")
                .body(full(Bytes::new()))
                .expect("static method"));
        }
        let authorization = self.metadata_auth(req).await?;
        let catalogs = federation::Catalogs::all(self);
        let mut visible = self
            .model_catalog
            .iter()
            .filter(|model| {
                model.candidates.iter().any(|candidate| {
                    let model = &candidate.identity;
                    candidate
                        .peer
                        .as_ref()
                        .is_none_or(|peer| catalogs.contains(peer, model))
                        && self.metadata_allows(
                            &authorization,
                            &self.routes[candidate.route],
                            model,
                        )
                        && authorization.portal.as_ref().is_none_or(|ticket| {
                            ticket.allows_provider(model, candidate.provider.as_deref())
                        })
                })
            })
            .map(|model| model.id.as_str());
        let mut merged;
        let mut merged_iter;
        let visible: &mut dyn Iterator<Item = &str> = if let Some(federation) = &self.federation {
            merged = visible.by_ref().map(str::to_owned).collect();
            federation.add_visible_models(self, &authorization, &catalogs, &mut merged);
            merged_iter = merged.iter().map(String::as_str);
            &mut merged_iter
        } else {
            &mut visible
        };
        // Bound the encoded response incrementally, and retain its shared byte
        // reservation until the final output frame is consumed or dropped.
        let prefix = b"{\"object\":\"list\",\"data\":[";
        let mut budget = self.resources.bodies.lease();
        if prefix.len() + 2 > self.config.max_response_bytes {
            return Err(Error::Limit("model catalog response bytes"));
        }
        budget.resize(prefix.len() + 2)?;
        let mut bytes = prefix.to_vec();
        let mut first = true;
        for model in visible {
            let item = crate::json::to_vec(
                &json!({"id": model, "object": "model", "created": 0, "owned_by": model.split_once('/').map_or("restai", |(owner, _)| owner)}),
            )?;
            let length = bytes.len() + usize::from(!first) + item.len() + 2;
            if length > self.config.max_response_bytes {
                return Err(Error::Limit("model catalog response bytes"));
            }
            budget.resize(length)?;
            if !first {
                bytes.push(b',');
            }
            first = false;
            bytes.extend_from_slice(&item);
        }
        bytes.extend_from_slice(b"]}");
        Ok(Response::builder()
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CACHE_CONTROL, "no-store")
            .body(body::catalog_body(Bytes::from(bytes), budget))
            .expect("static catalog response"))
    }
}
