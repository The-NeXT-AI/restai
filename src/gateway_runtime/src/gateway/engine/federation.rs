//! Private peer ingress and shared, bounded catalog polling.
#[path = "federation_proxy.rs"]
mod proxy;
#[path = "federation_tunnel.rs"]
mod tunnel;
use super::*;
use crate::config::federation::{self as wire, PeerConfig, ShareMode, ShareModels};
use crate::config::request_fields::RequestFieldPolicy;
use arc_swap::ArcSwapOption;
use http::{HeaderMap, HeaderValue};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::{Mutex, Weak},
};
pub(super) use tunnel::CenterPeer;

const OPERATION: &str = "openai-chat-completions";
const REQUEST_FIELDS_HEADER: &str = "x-restai-federation-request-fields";

#[derive(Debug, Clone, Hash, PartialEq, Eq)]
struct ImportKey {
    id: String,
    url: reqwest::Url,
    filter: Option<String>,
    alias_prefix: Option<String>,
    token: [u8; 32],
    ca: [u8; 32],
    reverse: Option<([u8; 32], wire::ReversePeerConfig)>,
    poll: Duration,
    stale: Duration,
    timeout: Duration,
}
impl ImportKey {
    fn prefix(&self) -> &str {
        self.alias_prefix
            .as_deref()
            .or(self.filter.as_deref())
            .expect("validated prefix")
    }
}

#[derive(Hash, PartialEq, Eq)]
struct EdgeKey {
    url: reqwest::Url,
    proxy: Option<ProxyKey>,
    node: String,
    token: [u8; 32],
    ca: [u8; 32],
    data: usize,
}

#[derive(Hash, PartialEq, Eq)]
struct ProxyKey {
    url: reqwest::Url,
    credentials: Option<([u8; 32], [u8; 32])>,
}

#[derive(Default)]
struct Active {
    peers: Vec<Weak<CenterPeer>>,
    edge: Option<Weak<tunnel::Edge>>,
}

#[derive(Default)]
pub(super) struct Bank {
    imports: Mutex<HashMap<ImportKey, Weak<Import>>>,
    edges: Mutex<HashMap<EdgeKey, Weak<tunnel::Edge>>>,
    active: Mutex<Active>,
}

struct Import {
    key: ImportKey,
    token: HeaderValue,
    client: reqwest::Client,
    reverse: Option<Arc<CenterPeer>>,
    snapshot: ArcSwapOption<Snapshot>,
    started: AtomicBool,
    stop: tokio_util::sync::CancellationToken,
}
impl Drop for Import {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

struct Snapshot {
    epoch: Option<u64>,
    models: Arc<BTreeMap<String, ImportedModel>>,
    etag: Option<HeaderValue>,
    expires: Instant,
}

struct ImportedModel {
    alias: Option<Arc<ModelAlias>>,
    request_fields: BTreeMap<String, RouteRequestFields<Arc<request_fields::Prepared>>>,
}

pub(super) struct ModelAlias {
    pub(super) remote_id: Arc<str>,
    pub(super) json: Bytes,
}

pub(super) struct Target {
    pub(super) route: usize,
    pub(super) alias: Option<Arc<ModelAlias>>,
    pub(super) request_fields: Option<Arc<request_fields::Prepared>>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Catalog {
    node_id: String,
    models: Vec<Model>,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Model {
    id: String,
    operation: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    request_fields: CatalogRequestFields,
}

type CatalogRequestFields = BTreeMap<String, RouteRequestFields<RequestFieldPolicy>>;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RouteRequestFields<P> {
    client_protocol: String,
    policy: P,
}

fn digest(b: &[u8]) -> [u8; 32] {
    ring::digest::digest(&ring::digest::SHA256, b)
        .as_ref()
        .try_into()
        .expect("SHA-256 length")
}

fn peer_token(
    secrets: &crate::config::secrets::ResolvedSecrets,
    reference: &str,
) -> Result<String> {
    let value = secrets.get(reference)?;
    if value.len() > 4096 || !value.bytes().all(|b| b.is_ascii_graphic() && b != b',') {
        return Err(Error::Config(format!(
            "invalid federation credential reference {reference}"
        )));
    }
    Ok(value)
}

fn bearer(token: &str) -> Result<HeaderValue> {
    let mut header = HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|_| Error::Config("invalid federation authorization header".into()))?;
    header.set_sensitive(true);
    Ok(header)
}

impl Bank {
    fn prepare(
        &self,
        c: &Config,
        peer: &PeerConfig,
        token: &str,
        ca: &[u8],
        reverse: Option<([u8; 32], wire::ReversePeerConfig)>,
    ) -> Result<Arc<Import>> {
        let config = c.federation.as_ref().expect("federation is configured");
        // An accounting/routing origin only. A reverse peer never resolves it,
        // and the ID lives in the path-safe subset but need not be a DNS name.
        let url = if reverse.is_some() {
            use std::fmt::Write;
            let mut host = String::from("https://peer-");
            for byte in &digest(peer.id.as_bytes())[..16] {
                write!(host, "{byte:02x}").expect("write to String");
            }
            host.push_str(".federation.invalid");
            reqwest::Url::parse(&host).expect("valid virtual peer authority")
        } else {
            peer.origin()?
        };
        let key = ImportKey {
            id: peer.id.clone(),
            url,
            filter: peer.import_model_prefix.clone(),
            alias_prefix: peer.import_model_alias_prefix.clone(),
            token: digest(token.as_bytes()),
            ca: digest(ca),
            reverse,
            poll: Duration::from_secs(config.catalog_poll_secs),
            stale: Duration::from_secs(config.catalog_max_stale_secs),
            timeout: Duration::from_secs(c.connect_timeout_secs.min(10)),
        };
        let mut slots = self
            .imports
            .lock()
            .expect("federation import bank poisoned");
        if let Some(import) = slots.get(&key).and_then(Weak::upgrade)
            && !import.reverse.as_ref().is_some_and(|p| p.retired())
        {
            return Ok(import);
        }
        let mut client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .timeout(key.timeout);
        if !ca.is_empty() {
            for cert in reqwest::Certificate::from_pem_bundle(ca).map_err(Error::http)? {
                client = client.add_root_certificate(cert);
            }
        }
        let import = Arc::new(Import {
            key: key.clone(),
            token: bearer(token)?,
            client: client.build().map_err(Error::http)?,
            reverse: key
                .reverse
                .as_ref()
                .map(|(token, config)| Arc::new(CenterPeer::new(*token, config))),
            snapshot: ArcSwapOption::empty(),
            started: AtomicBool::new(false),
            stop: tokio_util::sync::CancellationToken::new(),
        });
        slots.retain(|_, state| state.strong_count() != 0);
        slots.insert(key, Arc::downgrade(&import));
        Ok(import)
    }

    fn edge(
        &self,
        node: &str,
        cfg: &wire::ReverseEdgeConfig,
        token: &str,
        ca: &[u8],
        secrets: &crate::config::secrets::ResolvedSecrets,
    ) -> Result<Arc<tunnel::Edge>> {
        let proxy_url = cfg.proxy()?;
        let credentials = cfg
            .proxy_username
            .as_ref()
            .zip(cfg.proxy_password_env.as_ref())
            .map(|(user, reference)| -> Result<_> {
                let password = secrets.get(reference)?;
                if proxy_url.as_ref().is_some_and(|url| url.scheme() != "http")
                    && password.len() > 255
                {
                    return Err(Error::Config(
                        "reverse federation SOCKS5 proxy password exceeds 255 bytes".into(),
                    ));
                }
                Ok((user.clone(), password))
            })
            .transpose()?;
        let key = EdgeKey {
            url: cfg.url()?,
            proxy: proxy_url.as_ref().map(|url| ProxyKey {
                url: url.clone(),
                credentials: credentials
                    .as_ref()
                    .map(|(user, password)| (digest(user.as_bytes()), digest(password.as_bytes()))),
            }),
            node: node.into(),
            token: digest(token.as_bytes()),
            ca: digest(ca),
            data: cfg.data_connections,
        };
        let mut slots = self.edges.lock().expect("federation edge bank poisoned");
        if let Some(edge) = slots.get(&key).and_then(Weak::upgrade)
            && !edge.retired()
        {
            return Ok(edge);
        }
        let edge = Arc::new(tunnel::Edge::new(
            key.url.clone(),
            node,
            token,
            ca,
            key.data,
            proxy_url.map(|url| Arc::new(proxy::Proxy::new(url, credentials))),
        )?);
        slots.retain(|_, edge| edge.strong_count() != 0);
        slots.insert(key, Arc::downgrade(&edge));
        Ok(edge)
    }

    pub(super) fn commit(&self, prepared: Option<&Prepared>) {
        let mut active = self.active.lock().expect("active federation bank poisoned");
        let imports = prepared.map(|p| p.imports.as_slice()).unwrap_or_default();
        let peers: Vec<_> = imports
            .iter()
            .filter_map(|(_, i)| i.reverse.as_ref().map(Arc::downgrade))
            .collect();
        let edge = prepared.and_then(|p| p.edge.as_ref()).map(Arc::downgrade);
        for old in &active.peers {
            if !peers.iter().any(|p| Weak::ptr_eq(old, p))
                && let Some(old) = old.upgrade()
            {
                old.retire();
            }
        }
        if let Some(old) = &active.edge
            && !edge.as_ref().is_some_and(|new| Weak::ptr_eq(old, new))
            && let Some(old) = old.upgrade()
        {
            old.retire();
        }
        *active = Active { peers, edge };
    }
}

impl Import {
    fn start(self: &Arc<Self>) {
        if self.started.load(Ordering::Relaxed) {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if self.started.swap(true, Ordering::AcqRel) {
            return;
        }
        let weak = Arc::downgrade(self);
        let stop = self.stop.clone();
        runtime.spawn(async move {
            loop {
                let Some(peer) = weak.upgrade() else { break };
                let delay = peer.key.poll;
                let refreshed = if peer.reverse.is_some() {
                    timeout(peer.key.timeout, peer.refresh()).await.unwrap_or(Err("timeout"))
                } else {
                    peer.refresh().await
                };
                if let Err(error) = refreshed {
                    tracing::debug!(peer = %peer.key.id, reason = error, "federation catalog refresh failed");
                }
                let reverse = peer.reverse.clone();
                drop(peer);
                tokio::select! {
                    _ = stop.cancelled() => break,
                    _ = tokio::time::sleep(delay) => {},
                    _ = async {
                        match reverse {
                            Some(reverse) => reverse.changed.notified().await,
                            None => std::future::pending().await,
                        }
                    } => {},
                }
            }
        });
    }

    async fn refresh(&self) -> std::result::Result<(), &'static str> {
        let epoch = self
            .reverse
            .as_ref()
            .map(|p| p.epoch().ok_or("offline"))
            .transpose()?;
        let previous = self.snapshot.load_full().filter(|s| s.epoch == epoch);
        let mut request = self
            .client
            .get(self.key.url.join(wire::CATALOG).expect("static peer path"))
            .header(header::AUTHORIZATION, self.token.clone())
            .header(REQUEST_FIELDS_HEADER, "1");
        if let Some(etag) = previous.as_ref().and_then(|p| p.etag.as_ref()) {
            request = request.header(header::IF_NONE_MATCH, etag.clone());
        }
        let mut response = if let Some(peer) = &self.reverse {
            let request = request.build().map_err(|_| "request")?;
            peer.send(request, epoch, || {})
                .await
                .map_err(|_| "transport")?
        } else {
            request.send().await.map_err(|_| "transport")?
        };
        let expires = Instant::now() + self.key.stale;
        let next = match response.status() {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                self.snapshot.store(None);
                return Ok(());
            }
            StatusCode::NOT_MODIFIED => {
                let old = previous
                    .filter(|p| p.etag.is_some())
                    .ok_or("unexpected not-modified")?;
                Snapshot {
                    epoch,
                    models: old.models.clone(),
                    etag: old.etag.clone(),
                    expires,
                }
            }
            StatusCode::OK => {
                if response
                    .content_length()
                    .is_some_and(|n| n > wire::MAX_CATALOG_BYTES as u64)
                {
                    return Err("catalog size");
                }
                let etag = response.headers().get(header::ETAG).cloned();
                let mut bytes = Vec::new();
                while let Some(chunk) = response.chunk().await.map_err(|_| "catalog body")? {
                    if bytes.len() + chunk.len() > wire::MAX_CATALOG_BYTES {
                        return Err("catalog size");
                    }
                    bytes.extend_from_slice(&chunk);
                }
                let catalog: Catalog =
                    serde_json::from_slice(&bytes).map_err(|_| "catalog format")?;
                if catalog.node_id != self.key.id || catalog.models.len() > wire::MAX_MODELS {
                    return Err("catalog identity or count");
                }
                let mut models = BTreeMap::new();
                let mut seen = HashSet::new();
                for model in catalog.models {
                    if !wire::valid_model(&model.id) || !seen.insert(model.id.clone()) {
                        return Err("invalid catalog model");
                    }
                    if model.operation != OPERATION
                        || self
                            .key
                            .filter
                            .as_deref()
                            .is_some_and(|p| !model.id.starts_with(p))
                    {
                        continue;
                    }
                    let (public, alias) = if let Some(prefix) = &self.key.alias_prefix {
                        let public = format!("{prefix}{}", model.id);
                        if !wire::valid_model(&public) {
                            continue;
                        }
                        let json = serde_json::to_vec(&model.id)
                            .map_err(|_| "invalid catalog model alias")?;
                        (
                            public,
                            Some(Arc::new(ModelAlias {
                                remote_id: Arc::from(model.id),
                                json: Bytes::from(json),
                            })),
                        )
                    } else {
                        (model.id, None)
                    };
                    let mut request_fields = BTreeMap::new();
                    for (path, rule) in model.request_fields {
                        if !path.starts_with('/')
                            || path.starts_with(wire::PREFIX)
                            || path.contains('?')
                            || path.parse::<http::uri::PathAndQuery>().is_err()
                            || rule.client_protocol == "openai"
                            || !request_fields::inference_protocol(&rule.client_protocol)
                        {
                            return Err("invalid catalog request field route");
                        }
                        if let Some(policy) = rule
                            .policy
                            .prepare()
                            .map_err(|_| "invalid catalog request field policy")?
                        {
                            request_fields.insert(
                                path,
                                RouteRequestFields {
                                    client_protocol: rule.client_protocol,
                                    policy: Arc::new(policy),
                                },
                            );
                        }
                    }
                    models.insert(
                        public,
                        ImportedModel {
                            alias,
                            request_fields,
                        },
                    );
                }
                Snapshot {
                    epoch,
                    models: Arc::new(models),
                    etag,
                    expires,
                }
            }
            _ => return Err("catalog status"),
        };
        if self.reverse.as_ref().is_none_or(|p| p.epoch() == epoch) {
            self.snapshot.store(Some(Arc::new(next)));
        }
        Ok(())
    }

    fn current(&self) -> Option<Arc<Snapshot>> {
        self.snapshot.load_full().filter(|s| {
            s.expires > Instant::now() && self.reverse.as_ref().is_none_or(|p| p.epoch() == s.epoch)
        })
    }
}

pub(super) struct Prepared {
    node_id: String,
    entry: Option<usize>,
    responses_entry: Option<usize>,
    synthetic: bool,
    imports: Vec<(usize, Arc<Import>)>,
    exports: Vec<Export>,
    edge: Option<Arc<tunnel::Edge>>,
}

struct Export {
    token: [u8; 32],
    service: Option<HeaderValue>,
    models: BTreeMap<String, Vec<usize>>,
    responses_models: BTreeMap<String, Vec<usize>>,
    catalog: Option<(Bytes, HeaderValue)>,
    catalog_with_request_fields: Option<(Bytes, HeaderValue)>,
    request_fields: BTreeMap<String, CatalogRequestFields>,
}

// Only publish policies that describe the same concrete Chat upstream as
// every candidate for an exported model, including its fallback deployments.
fn exported_request_fields(
    config: &Config,
    routes: &[PreparedRoute],
    models: &BTreeMap<String, Vec<usize>>,
) -> BTreeMap<String, CatalogRequestFields> {
    let sources = config
        .routes
        .iter()
        .zip(routes)
        .filter_map(|(r, route)| {
            (route.request_fields.is_some() && r.upstream_protocol == "openai")
                .then(|| (route, &config.request_fields[&r.path]))
        })
        .collect::<Vec<_>>();
    if sources.is_empty() {
        return BTreeMap::new();
    }
    models
        .iter()
        .filter_map(|(id, candidates)| {
            let rules: CatalogRequestFields = sources
                .iter()
                .filter(|(source, _)| {
                    candidates.iter().all(|&index| {
                        let target = &routes[index];
                        target.config.upstream_protocol == "openai"
                            && target.urls == source.urls
                            && target.headers == source.headers
                            && target.effective_model.as_deref().unwrap_or(id)
                                == source.effective_model.as_deref().unwrap_or(id)
                    })
                })
                .map(|(route, policy)| {
                    (
                        route.config.path.clone(),
                        RouteRequestFields {
                            client_protocol: route.config.client_protocol.clone(),
                            policy: (*policy).clone(),
                        },
                    )
                })
                .collect();
            (!rules.is_empty()).then(|| (id.clone(), rules))
        })
        .collect()
}

#[derive(Clone, Copy)]
pub(super) struct Caller(usize, bool);

impl Caller {
    pub(super) fn validate_request(self, bytes: &[u8]) -> Result<()> {
        if !self.1 {
            return Ok(());
        }
        let object: serde_json::Value = crate::json::from_slice(bytes)?;
        self.validate_value(&object)
    }

    pub(super) fn validate_value(self, object: &serde_json::Value) -> Result<()> {
        if !self.1 {
            return Ok(());
        }
        crate::protocol::media::reject_shared_references(crate::json::Ref::Compat(object))?;
        let allowed_fields = [
            "model",
            "input",
            "tools",
            "store",
            "stream",
            "reasoning",
            "max_output_tokens",
            "parallel_tool_calls",
            "tool_choice",
            "prompt_cache_options",
            "prompt_cache_key",
        ];
        let permitted = object.as_object().is_some_and(|map| {
            map.keys().all(|key| allowed_fields.contains(&key.as_str()))
                && map.get("store").and_then(serde_json::Value::as_bool) == Some(false)
                && map
                    .get("input")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|items| {
                        items.iter().all(|item| {
                            item.get("id").is_none()
                                && matches!(
                                    item.get("type").and_then(serde_json::Value::as_str),
                                    None | Some(
                                        "message" | "function_call" | "function_call_output"
                                    )
                                )
                        })
                    })
                && map.get("tools").is_none_or(|tools| {
                    tools.as_array().is_some_and(|tools| {
                        tools.iter().all(|tool| {
                            tool.get("type").and_then(serde_json::Value::as_str) == Some("function")
                        })
                    })
                })
                && map.get("prompt_cache_options").is_none_or(|options| {
                    options.as_object().is_some_and(|options| {
                        options
                            .keys()
                            .all(|key| matches!(key.as_str(), "mode" | "ttl"))
                    })
                })
        });
        if !permitted {
            return Err(Error::Invalid(
                "federation Responses requires stateless text/image and function inputs".into(),
            ));
        }
        Ok(())
    }
}

impl Prepared {
    pub(super) fn add_import_entry(config: &mut Config) -> bool {
        if !config.federation.as_ref().is_some_and(|f| f.imports())
            || config.routes.iter().any(|r| r.path == wire::CHAT)
        {
            return false;
        }
        config.routes.push(Route {
            path: wire::CHAT.into(),
            client_protocol: "openai".into(),
            upstream_protocol: "openai".into(),
            upstream_url: "http://127.0.0.1:9".into(),
            upstream_model: None,
            api_key_env: None,
            byok: false,
            portal_models: false,
            stream: None,
            filters: Vec::new(),
        });
        true
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn prepare(
        config: &Config,
        resources: &Resources,
        secrets: &crate::config::secrets::ResolvedSecrets,
        routes: &mut Vec<PreparedRoute>,
        routing: &crate::routing::PreparedRouting,
        http: &transport::ClientPool,
        gateway_key: Option<&str>,
        synthetic: bool,
    ) -> Result<Option<Self>> {
        let Some(federation) = &config.federation else {
            return Ok(None);
        };
        let entry = config.routes.iter().position(|r| r.path == wire::CHAT);
        let responses_entry = config
            .routes
            .iter()
            .position(|r| r.path == wire::RESPONSES && r.client_protocol == "openai-responses");
        if federation
            .peers
            .iter()
            .any(|peer| peer.share || peer.import)
            && entry.is_some_and(|i| {
                let client = &routes[i].client;
                client.builtin_protocol() != Some(crate::protocol::WireProtocol::Openai)
                    || client.operation().is_some()
                    || client.websocket_protocol().is_some()
            })
        {
            return Err(Error::Config(
                "federation requires the OpenAI chat adapter".into(),
            ));
        }
        let mut imports = Vec::new();
        let mut exports = Vec::new();
        let mut tokens = HashSet::new();
        let mut service_keys = Vec::new();
        let mut register = |token: &str| -> Result<[u8; 32]> {
            let signature = digest(token.as_bytes());
            if !tokens.insert(signature)
                || gateway_key.is_some_and(|key| constant_time_eq(key.as_bytes(), token.as_bytes()))
            {
                return Err(Error::Config(
                    "federation credentials must be distinct".into(),
                ));
            }
            Ok(signature)
        };
        let edge = federation
            .reverse
            .as_ref()
            .map(|config| {
                let token = peer_token(secrets, &config.token_env)?;
                register(&token)?;
                resources.federation.edge(
                    &federation.node_id,
                    config,
                    &token,
                    http.ca_pem(),
                    secrets,
                )
            })
            .transpose()?;
        for peer in &federation.peers {
            if peer.import {
                let reference = peer.dial_token_env.as_deref().expect("dial ref checked");
                let token = peer_token(secrets, reference)?;
                register(&token)?;
                let reverse = peer
                    .reverse
                    .as_ref()
                    .map(|r| {
                        let token = peer_token(secrets, &r.token_env)?;
                        Ok::<_, Error>((register(&token)?, r.clone()))
                    })
                    .transpose()?;
                let import =
                    resources
                        .federation
                        .prepare(config, peer, &token, http.ca_pem(), reverse)?;
                let mut route = routes[entry.expect("federation import entry")].clone();
                let url = import
                    .key
                    .url
                    .join(wire::INFERENCE)
                    .expect("static peer path");
                route.config.upstream_url = url.as_str().into();
                route.config.upstream_protocol = "openai".into();
                route.config.upstream_model = None;
                route.config.api_key_env = None;
                route.config.stream = None;
                route.config.byok = false;
                route.byok = false;
                route.byok_exposed = false;
                route.effective_model = None;
                route.metering_model = None;
                route.model_json = None;
                route.portal_channel = None;
                route.request_fields = None;
                route.upstream = route.client.clone();
                route.headers = route.upstream.upstream_headers(Some(&token))?;
                route
                    .headers
                    .insert(header::AUTHORIZATION, import.token.clone());
                route.urls = [url.clone(), url.clone()];
                route.reverse_federation = import.reverse.clone();
                route.pools = if import.reverse.is_some() {
                    [None, None]
                } else {
                    [http.origin(&url), http.origin(&url)]
                };
                route.upstream_admission = resources.upstream(&url.origin().ascii_serialization());
                imports.push((routes.len(), import));
                routes.push(route);
            }
            if !peer.share {
                continue;
            }
            let reference = peer
                .accept_token_env
                .as_deref()
                .expect("accept ref checked");
            let token = peer_token(secrets, reference)?;
            let signature = register(&token)?;
            let service = peer
                .service_key_env
                .as_deref()
                .map(|name| {
                    let value = peer_token(secrets, name)?;
                    service_keys.push(digest(value.as_bytes()));
                    bearer(&value)
                })
                .transpose()?;
            let mut models = BTreeMap::new();
            if let Some(index) = entry.filter(|_| !synthetic) {
                let selected_models = match &peer.share_models {
                    ShareModels::Mode(ShareMode::All) => None,
                    ShareModels::Models(models) => {
                        Some(models.iter().map(String::as_str).collect::<HashSet<_>>())
                    }
                };
                let selected_providers: HashSet<_> =
                    peer.share_providers.iter().map(String::as_str).collect();
                let allows = |model: &str, target: usize, provider: Option<&str>| {
                    !routes[target].byok
                        && (selected_models
                            .as_ref()
                            .is_none_or(|models| models.contains(model))
                            || provider.is_some_and(|p| selected_providers.contains(p)))
                };
                if routing.has_path(index) {
                    for rule in config
                        .routing
                        .models
                        .iter()
                        .filter(|r| r.path == wire::CHAT && wire::valid_model(&r.model))
                    {
                        let candidates: Vec<_> = routing
                            .exact_candidates(index, &rule.model)
                            .filter(|target| {
                                allows(
                                    &rule.model,
                                    *target,
                                    routing
                                        .deployment_id(*target)
                                        .and_then(|id| federation.deployment_providers.get(id))
                                        .map(String::as_str),
                                )
                            })
                            .collect();
                        if !candidates.is_empty() {
                            models.insert(rule.model.clone(), candidates);
                        }
                    }
                } else if !routes[index].config.portal_models
                    && let Some(model) = routes[index]
                        .effective_model
                        .as_deref()
                        .filter(|m| wire::valid_model(m))
                    && allows(model, index, federation.fixed_route_provider.as_deref())
                {
                    models.insert(model.into(), vec![index]);
                }
            }
            if models.len() > wire::MAX_MODELS {
                return Err(Error::Config(
                    "federation export exceeds catalog model limit".into(),
                ));
            }
            let request_fields = exported_request_fields(config, routes, &models);
            let (catalog, catalog_with_request_fields) =
                if config.access.is_none() && config.portal.is_none() {
                    let legacy = encode_catalog(&federation.node_id, models.keys(), None)?;
                    let extended = if request_fields.is_empty() {
                        legacy.clone()
                    } else {
                        encode_catalog(&federation.node_id, models.keys(), Some(&request_fields))?
                    };
                    (Some(legacy), Some(extended))
                } else {
                    (None, None)
                };
            let mut responses_models = BTreeMap::new();
            if !peer.share_responses_models.is_empty() {
                let index = responses_entry.ok_or_else(|| {
                    Error::Config(
                        "federation Responses requires a native /v1/responses entry".into(),
                    )
                })?;
                for model in &peer.share_responses_models {
                    if !models.contains_key(model) {
                        return Err(Error::Config(
                            "federation Responses model must already be shared for chat".into(),
                        ));
                    }
                    let mut candidates: Vec<_> = routing.exact_candidates(index, model).collect();
                    if candidates.is_empty()
                        && !routing.has_path(index)
                        && routes[index].effective_model.as_deref() == Some(model)
                    {
                        candidates.push(index);
                    }
                    candidates.retain(|candidate| {
                        let route = &routes[*candidate];
                        !route.byok
                            && !route.config.portal_models
                            && route.config.upstream_protocol == "openai-responses"
                    });
                    if candidates.is_empty() {
                        return Err(Error::Config(
                            "federation Responses model requires a native upstream".into(),
                        ));
                    }
                    responses_models.insert(model.clone(), candidates);
                }
            }
            exports.push(Export {
                token: signature,
                service,
                models,
                responses_models,
                catalog,
                catalog_with_request_fields,
                request_fields,
            });
        }
        if service_keys.iter().any(|key| tokens.contains(key)) {
            return Err(Error::Config(
                "federation service keys must differ from peer tokens".into(),
            ));
        }
        Ok(Some(Self {
            node_id: federation.node_id.clone(),
            entry,
            responses_entry,
            synthetic,
            imports,
            exports,
            edge,
        }))
    }

    pub(super) fn start(&self, gateway: &PreparedGateway) {
        if let (Some(edge), Some(owner)) = (&self.edge, &gateway.reverse_edge_owner) {
            edge.start(owner.clone(), gateway.resources.tasks.stop.clone());
        }
        for (_, import) in &self.imports {
            import.start();
        }
    }

    pub(super) fn upgrade<B>(
        &self,
        gateway: &PreparedGateway,
        req: Request<B>,
    ) -> Result<Response<WireBody>> {
        if req.method() != http::Method::GET || req.uri().query().is_some() {
            return Err(tunnel::unauthorized());
        }
        let id = tunnel::single(req.headers(), tunnel::NODE).ok_or_else(tunnel::unauthorized)?;
        let peer = self
            .imports
            .iter()
            .find(|(_, i)| i.key.id == id)
            .and_then(|(_, i)| i.reverse.as_ref())
            .ok_or_else(tunnel::unauthorized)?;
        peer.accept(gateway, req)
    }

    pub(super) fn imports_at(&self, index: usize) -> bool {
        self.entry == Some(index) && !self.imports.is_empty()
    }

    pub(super) fn imports_conversion_at(&self, route: &PreparedRoute) -> bool {
        !self.imports.is_empty()
            && route.config.client_protocol != "openai"
            && request_fields::inference_protocol(&route.config.client_protocol)
            && route.client.builtin_protocol().is_some()
            && !route.client.asynchronous()
            && route.client.operation().is_none()
            && !route.byok
            && !route.config.portal_models
    }

    fn authenticate(&self, headers: &HeaderMap) -> Result<Caller> {
        let mut values = headers.get_all(header::AUTHORIZATION).iter();
        let token = values
            .next()
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .filter(|token| !token.is_empty() && token.len() <= 4096 && values.next().is_none())
            .ok_or_else(unauthorized)?;
        let signature = digest(token.as_bytes());
        self.exports
            .iter()
            .position(|e| constant_time_eq(&signature, &e.token))
            .map(|index| Caller(index, false))
            .ok_or_else(unauthorized)
    }

    fn owner_headers(&self, headers: &HeaderMap, caller: Caller) -> HeaderMap {
        let mut admitted = HeaderMap::new();
        for name in [
            header::CONTENT_TYPE,
            header::CONTENT_ENCODING,
            header::CONTENT_LENGTH,
            header::IF_NONE_MATCH,
        ] {
            for value in headers.get_all(&name) {
                admitted.append(name.clone(), value.clone());
            }
        }
        if let Some(service) = &self.exports[caller.0].service {
            admitted.insert(header::AUTHORIZATION, service.clone());
        }
        admitted
    }

    pub(super) fn allowed(&self, caller: Caller, model: &str) -> Result<&[usize]> {
        let export = &self.exports[caller.0];
        let models = if caller.1 {
            &export.responses_models
        } else {
            &export.models
        };
        models
            .get(model)
            .map(Vec::as_slice)
            .ok_or_else(|| policy(StatusCode::NOT_FOUND, "federation_model_not_shared"))
    }

    pub(super) fn local_model(&self, gateway: &PreparedGateway, index: usize, model: &str) -> bool {
        gateway
            .routing
            .exact_candidates(index, model)
            .next()
            .is_some()
            || (!gateway.routing.has_path(index)
                && !gateway.routes[index].config.portal_models
                && gateway.routes[index].effective_model.as_deref() == Some(model))
    }

    pub(super) fn imported_route(
        &self,
        gateway: &PreparedGateway,
        index: usize,
        model: &str,
    ) -> Result<Option<Target>> {
        if self.local_model(gateway, index, model) {
            return Ok(None);
        }
        if let Some((route, peer)) = self
            .imports
            .iter()
            .find(|(_, peer)| model.starts_with(peer.key.prefix()))
        {
            if peer.reverse.as_ref().is_some_and(|p| p.epoch().is_none()) {
                return Err(tunnel::offline());
            }
            let snapshot = peer.current().ok_or_else(|| {
                policy(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "federation_catalog_unavailable",
                )
            })?;
            if let Some(imported) = snapshot.models.get(model) {
                let entry = &gateway.routes[index].config;
                let request_fields = imported
                    .request_fields
                    .get(&entry.path)
                    .filter(|rule| rule.client_protocol == entry.client_protocol)
                    .map(|rule| rule.policy.clone());
                return Ok(Some(Target {
                    route: *route,
                    alias: imported.alias.clone(),
                    request_fields,
                }));
            }
            return Err(policy(StatusCode::NOT_FOUND, "unknown_federation_model"));
        }
        if self.synthetic
            || crate::config::catalog_protocols::is_pending(
                &gateway.routes[index].config.upstream_url,
            )
        {
            return Err(policy(StatusCode::NOT_FOUND, "unknown_model"));
        }
        Ok(None)
    }

    pub(super) fn add_visible_models(
        &self,
        gateway: &PreparedGateway,
        auth: &catalog::MetadataAuth,
        models: &mut BTreeSet<String>,
    ) {
        let Some(entry) = self.entry else { return };
        for (index, peer) in &self.imports {
            if let Some(snapshot) = peer.current() {
                for model in snapshot.models.keys() {
                    if !self.local_model(gateway, entry, model)
                        && gateway.metadata_allows(auth, &gateway.routes[*index], model)
                    {
                        models.insert(model.clone());
                    }
                }
            }
        }
    }
}

impl PreparedGateway {
    pub(super) async fn peer_catalog(
        &self,
        mut request: http::request::Parts,
    ) -> Result<Response<WireBody>> {
        let federation = self.federation.as_ref().ok_or_else(unauthorized)?;
        let caller = federation.authenticate(&request.headers)?;
        let export = &federation.exports[caller.0];
        let with_request_fields =
            request.headers.get(REQUEST_FIELDS_HEADER) == Some(&HeaderValue::from_static("1"));
        let computed;
        let cached = if with_request_fields {
            &export.catalog_with_request_fields
        } else {
            &export.catalog
        };
        let (bytes, etag) = if let Some(cached) = cached {
            cached
        } else {
            request.headers = federation.owner_headers(&request.headers, caller);
            request.extensions.insert(caller);
            let auth = self.metadata_auth(&request).await?;
            let visible = export
                .models
                .iter()
                .filter(|(model, candidates)| {
                    candidates.iter().any(|index| {
                        let route = &self.routes[*index];
                        route
                            .portal_channel
                            .as_ref()
                            .is_none_or(|channel| channel.available())
                            && self.metadata_allows(&auth, route, route.authorization_model(model))
                    })
                })
                .map(|(model, _)| model);
            computed = encode_catalog(
                &federation.node_id,
                visible,
                with_request_fields.then_some(&export.request_fields),
            )?;
            &computed
        };
        let response = Response::builder()
            .header(header::ETAG, etag)
            .header(header::VARY, "Authorization")
            .header(header::VARY, REQUEST_FIELDS_HEADER)
            .header(header::CACHE_CONTROL, "private, no-cache");
        if request_if_none_match(&request, etag) {
            return Ok(response
                .status(StatusCode::NOT_MODIFIED)
                .body(full(Bytes::new()))
                .expect("static response"));
        }
        if bytes.len() > self.config.max_response_bytes {
            return Err(Error::Limit("federation catalog response bytes"));
        }
        let mut budget = self.resources.bodies.lease();
        budget.resize(bytes.len())?;
        Ok(response
            .header(header::CONTENT_TYPE, "application/json")
            .body(body::catalog_body(bytes.clone(), budget))
            .expect("static response"))
    }

    pub(super) fn peer_inference<B>(&self, req: &mut Request<B>) -> Result<usize> {
        let federation = self.federation.as_ref().ok_or_else(unauthorized)?;
        let mut caller = federation.authenticate(req.headers())?;
        caller.1 = req.uri().path() == wire::RESPONSES_INFERENCE;
        let index = if caller.1 {
            (!federation.exports[caller.0].responses_models.is_empty())
                .then_some(federation.responses_entry)
                .flatten()
        } else {
            federation.entry
        }
        .ok_or_else(|| policy(StatusCode::NOT_FOUND, "federation_route_unavailable"))?;
        *req.headers_mut() = federation.owner_headers(req.headers(), caller);
        req.extensions_mut().insert(caller);
        Ok(index)
    }
}

fn encode_catalog<'a>(
    node_id: &str,
    ids: impl Iterator<Item = &'a String>,
    request_fields: Option<&BTreeMap<String, CatalogRequestFields>>,
) -> Result<(Bytes, HeaderValue)> {
    let catalog = Catalog {
        node_id: node_id.into(),
        models: ids
            .map(|id| Model {
                id: id.clone(),
                operation: OPERATION.into(),
                request_fields: request_fields
                    .and_then(|rules| rules.get(id))
                    .cloned()
                    .unwrap_or_default(),
            })
            .collect(),
    };
    let bytes = serde_json::to_vec(&catalog)?;
    if bytes.len() > wire::MAX_CATALOG_BYTES {
        return Err(Error::Limit("federation catalog response bytes"));
    }
    let hash = digest(&bytes)
        .iter()
        .map(|v| format!("{v:02x}"))
        .collect::<String>();
    let etag = HeaderValue::from_str(&format!("\"{hash}\"")).expect("hex ETag");
    Ok((Bytes::from(bytes), etag))
}
fn request_if_none_match(request: &http::request::Parts, etag: &HeaderValue) -> bool {
    request.headers.get(header::IF_NONE_MATCH) == Some(etag)
}
fn unauthorized() -> Error {
    policy(StatusCode::UNAUTHORIZED, "invalid_federation_credentials")
}
fn policy(status: StatusCode, reason: &'static str) -> Error {
    Error::Policy {
        status,
        reason,
        retry_after: None,
    }
}
