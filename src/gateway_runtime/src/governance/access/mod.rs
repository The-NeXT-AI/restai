//! Immutable API-key snapshots, shared atomic admission and funded local escrow.
pub(crate) mod accounting;
mod config;
pub(crate) mod limits;
mod realtime;
pub(crate) mod speech;
pub use accounting::{
    AccountingStatus, CompletionRecord, Outcome, TokenCounts, VideoJob, VideoModelConfig,
};
pub use config::*;
pub use limits::Gcra;
pub use speech::{SpeechEvidence, SpeechModelConfig};
/// Trusted transport peer supplied by the CLI listener or an authenticated host.
#[derive(Debug, Clone, Copy)]
pub struct TransportPeer(pub std::net::SocketAddr);

/// Client credential presentation follows the entry's protocol dialect.
/// `Authorization: Bearer` works on every entry; gemini entries additionally
/// accept their native `x-goog-api-key` header and anthropic entries
/// `x-api-key`. An explicit Authorization header always wins; ambiguous
/// duplicate headers are rejected instead of guessed.
pub(crate) fn client_credential<'a>(
    headers: &'a http::HeaderMap,
    client_protocol: &str,
) -> Option<&'a str> {
    let mut authorization = headers.get_all(http::header::AUTHORIZATION).iter();
    let bearer = authorization.next();
    if authorization.next().is_some() {
        return None;
    }
    if let Some(value) = bearer {
        return value.to_str().ok().and_then(|s| s.strip_prefix("Bearer "));
    }
    let native = match client_protocol {
        "gemini"
        | "gemini-interactions"
        | "gemini-live"
        | "gemini-images"
        | "gemini-speech"
        | "imagen-images"
        | "veo-videos" => "x-goog-api-key",
        "anthropic" => "x-api-key",
        _ => return None,
    };
    let mut values = headers.get_all(native).iter();
    let value = values.next()?;
    if values.next().is_some() {
        return None;
    }
    value.to_str().ok()
}

struct Edge {
    buckets: Vec<Gcra>,
    hash: std::collections::hash_map::RandomState,
}

use crate::{Error, Result, billing::BillingRecord, config::secrets::ResolvedSecrets};
use accounting::{Accounting, Reservation};
use http::{HeaderMap, StatusCode, header};
use limits::{Counter, CounterPermit, Rate, TokenWindow};
use ring::hmac;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
    time::Instant,
};

#[derive(Debug, Clone, Copy)]
pub enum Rejection {
    Unauthorized,
    Forbidden,
    InsufficientBalance,
    SpendBudget,
    Rate { retry_after: u64 },
    Concurrency,
    TokenQuota,
    GrantNotReady,
    Contended,
    Unavailable,
    InvalidRequest,
}
impl Rejection {
    pub(crate) fn error(self) -> Error {
        Error::Policy {
            status: self.status(),
            reason: self.code(),
            retry_after: if let Self::Rate { retry_after } = self {
                Some(retry_after)
            } else {
                None
            },
        }
    }
    pub fn status(self) -> StatusCode {
        match self {
            Self::Unauthorized => StatusCode::UNAUTHORIZED,
            Self::Forbidden => StatusCode::FORBIDDEN,
            Self::InsufficientBalance => StatusCode::PAYMENT_REQUIRED,
            Self::SpendBudget => StatusCode::TOO_MANY_REQUESTS,
            Self::Rate { .. } | Self::Concurrency | Self::TokenQuota => {
                StatusCode::TOO_MANY_REQUESTS
            }
            Self::InvalidRequest => StatusCode::BAD_REQUEST,
            _ => StatusCode::SERVICE_UNAVAILABLE,
        }
    }
    pub fn code(self) -> &'static str {
        match self {
            Self::Unauthorized => "invalid_credentials",
            Self::Forbidden => "access_denied",
            Self::InsufficientBalance => "insufficient_balance",
            Self::SpendBudget => "spend_budget_exceeded",
            Self::Rate { .. } => "request_rate_exceeded",
            Self::Concurrency => "tenant_concurrency_exceeded",
            Self::TokenQuota => "token_quota_exceeded",
            Self::GrantNotReady => "grant_not_ready",
            Self::Contended => "admission_contended",
            Self::Unavailable => "accounting_unavailable",
            Self::InvalidRequest => "unsupported_funded_request",
        }
    }
}
struct TenantState {
    config: TenantConfig,
    rate: Option<Rate>,
    readers: Counter,
    execution: Counter,
    tokens: Option<TokenWindow>,
}
struct KeyState {
    rate_config: Option<RateConfig>,
    rate: Option<Rate>,
}
pub(crate) struct SharedState {
    compiled: Mutex<Option<([u8; 32], Weak<PreparedData>)>>,
    edge: Option<Edge>,
    edge_config: Option<RateConfig>,
    edge_buckets: usize,
    epoch: Instant,
    tenants: HashMap<u64, Arc<TenantState>>,
    keys: Mutex<HashMap<u64, Arc<KeyState>>>,
    accounting: Option<Arc<Accounting>>,
    accounting_config: Option<AccountingConfig>,
    token_models: Vec<TokenModelConfig>,
}
struct Key {
    account_index: Option<usize>,
    id: u64,
    tag: hmac::Tag,
    tenant: Arc<TenantState>,
    state: Arc<KeyState>,
    routes: [u64; 4],
    models: Box<[u32]>,
}
#[derive(Clone, Copy)]
struct ModelBinding {
    id: u32,
    priced: Option<usize>,
}
struct Model {
    config: ModelConfig,
    price: Option<crate::kernel::CompiledPricing>,
}
pub(crate) struct PreparedAccess {
    lane: usize,
    data: Arc<PreparedData>,
    shared: Arc<SharedState>,
}
pub(crate) struct PreparedData {
    hmac: hmac::Key,
    keys: Vec<Key>,
    index: HashMap<u64, usize>,
    models: Vec<Model>,
    model_bindings: HashMap<String, ModelBinding>,
    route_ids: HashMap<String, usize>,
}
impl std::ops::Deref for PreparedAccess {
    type Target = PreparedData;
    fn deref(&self) -> &PreparedData {
        &self.data
    }
}

impl PreparedAccess {
    pub(crate) fn prepare(
        config: &AccessConfig,
        secrets: &ResolvedSecrets,
        slot: &Mutex<Option<Arc<SharedState>>>,
        lane: usize,
        routes: &[crate::config::Route],
    ) -> Result<Arc<Self>> {
        config.validate()?;
        let mut slot = slot
            .lock()
            .map_err(|_| Error::Config("access state poisoned".into()))?;
        let shared = if let Some(s) = slot.as_ref() {
            if s.edge_config != config.edge_rate
                || s.edge_buckets != config.edge_buckets
                || s.tenants.len() != config.tenants.len()
                || config
                    .tenants
                    .iter()
                    .any(|t| s.tenants.get(&t.id).is_none_or(|old| old.config != *t))
                || s.accounting_config != config.accounting
                || s.token_models != config.token_models
            {
                return Err(Error::Config("tenant limits/accounting root changes require a new instance; reload never resets debt".into()));
            }
            s.clone()
        } else {
            let mut tenants = HashMap::new();
            for c in &config.tenants {
                tenants.insert(
                    c.id,
                    Arc::new(TenantState {
                        config: c.clone(),
                        rate: c.rate.as_ref().map(Rate::new).transpose()?,
                        readers: Counter::new(c.max_reading),
                        execution: Counter::new(c.max_inflight),
                        tokens: c.tokens_per_minute.map(TokenWindow::new),
                    }),
                );
            }
            let accounting = config
                .accounting
                .as_ref()
                .map(Accounting::start)
                .transpose()?;
            Arc::new(SharedState {
                compiled: Mutex::new(None),
                edge: config
                    .edge_rate
                    .as_ref()
                    .map(|rate| {
                        Ok::<_, Error>(Edge {
                            buckets: (0..config.edge_buckets)
                                .map(|_| Gcra::new(rate))
                                .collect::<Result<Vec<_>>>()?,
                            hash: Default::default(),
                        })
                    })
                    .transpose()?,
                edge_config: config.edge_rate.clone(),
                edge_buckets: config.edge_buckets,
                epoch: Instant::now(),
                tenants,
                keys: Mutex::new(HashMap::new()),
                accounting,
                accounting_config: config.accounting.clone(),
                token_models: config.token_models.clone(),
            })
        };
        // Only the control plane hashes configuration/credentials. Share the resulting table
        // across workers with identical source snapshots, without retaining plaintext secrets.
        let mut fingerprint = ring::digest::Context::new(&ring::digest::SHA256);
        fingerprint.update(&crate::json::to_vec(config)?);
        for route in routes {
            fingerprint.update(&(route.path.len() as u64).to_le_bytes());
            fingerprint.update(route.path.as_bytes());
        }
        for reference in config.secret_refs() {
            let value = secrets.get(reference)?;
            fingerprint.update(&(value.len() as u64).to_le_bytes());
            fingerprint.update(value.as_bytes());
        }
        let fingerprint: [u8; 32] = fingerprint
            .finish()
            .as_ref()
            .try_into()
            .expect("SHA256 size");
        let mut cache = shared
            .compiled
            .lock()
            .map_err(|_| Error::Config("compiled access cache poisoned".into()))?;
        if let Some((old, weak)) = &*cache
            && *old == fingerprint
            && let Some(data) = weak.upgrade()
        {
            drop(cache);
            return Ok(Arc::new(Self { lane, data, shared }));
        }
        let pepper = secrets.get(&config.pepper_secret)?;
        if pepper.len() < 32 {
            return Err(Error::Config(
                "access pepper requires at least 32 bytes".into(),
            ));
        }
        let mac = hmac::Key::new(hmac::HMAC_SHA256, pepper.as_bytes());
        let mut states = shared
            .keys
            .lock()
            .map_err(|_| Error::Config("key state poisoned".into()))?;
        if states.len().saturating_add(
            config
                .keys
                .iter()
                .filter(|k| !states.contains_key(&k.id))
                .count(),
        ) > 1_000_000
        {
            return Err(Error::Config("access key-state capacity exhausted".into()));
        }
        if routes.len() > 256 {
            return Err(Error::Config(
                "access supports at most 256 compiled routes".into(),
            ));
        }
        let route_ids: HashMap<_, _> = routes
            .iter()
            .enumerate()
            .map(|(i, r)| (r.path.clone(), i))
            .collect();
        let mut model_bindings = HashMap::new();
        for key in &config.keys {
            for model in &key.models {
                if !model_bindings.contains_key(model) {
                    let id = model_bindings.len() as u32;
                    if id >= 65536 {
                        return Err(Error::Config("compiled model table exhausted".into()));
                    }
                    model_bindings.insert(model.clone(), ModelBinding { id, priced: None });
                }
            }
        }
        let account_indices: HashMap<_, _> = config
            .accounting
            .as_ref()
            .map(|a| {
                a.accounts
                    .iter()
                    .enumerate()
                    .map(|(i, a)| (a.id, i))
                    .collect()
            })
            .unwrap_or_default();
        let mut keys = Vec::with_capacity(config.keys.len());
        let mut index = HashMap::with_capacity(config.keys.len());
        for c in &config.keys {
            let secret = secrets.get(&c.secret_ref)?;
            if secret.len() != 64 || !secret.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(Error::Config(
                    "API key secret must encode 32 random bytes as 64 hex characters".into(),
                ));
            }
            let state = if let Some(old) = states.get(&c.id) {
                if old.rate_config != c.rate {
                    return Err(Error::Config(
                        "key rate changes require restart/debt migration".into(),
                    ));
                }
                old.clone()
            } else {
                Arc::new(KeyState {
                    rate_config: c.rate.clone(),
                    rate: c.rate.as_ref().map(Rate::new).transpose()?,
                })
            };
            let mut route_bits = [0u64; 4];
            for path in &c.routes {
                let id = *route_ids.get(path).ok_or_else(|| {
                    Error::Config("credential references an unknown route".into())
                })?;
                route_bits[id / 64] |= 1u64 << (id % 64);
            }
            let mut allowed_models: Vec<_> = c
                .models
                .iter()
                .map(|name| model_bindings[name].id)
                .collect();
            allowed_models.sort_unstable();
            allowed_models.dedup();
            keys.push(Key {
                account_index: shared.tenants[&c.tenant_id]
                    .config
                    .account_id
                    .and_then(|id| account_indices.get(&id).copied()),
                id: c.id,
                tag: hmac::sign(&mac, format!("{}.{}", c.id, secret).as_bytes()),
                tenant: shared.tenants[&c.tenant_id].clone(),
                state,
                routes: route_bits,
                models: allowed_models.into_boxed_slice(),
            });
            index.insert(c.id, keys.len() - 1);
        }
        // Only publish new registry entries after all fallible credential preparation.
        for k in &keys {
            states.entry(k.id).or_insert_with(|| k.state.clone());
        }
        drop(states);
        let mut models = Vec::new();

        if let Some(a) = &config.accounting {
            for c in &a.models {
                if let Some(binding) = model_bindings.get_mut(&c.model) {
                    binding.priced = Some(models.len());
                }
                models.push(Model {
                    config: c.clone(),
                    price: Some(c.pricing.compile()?),
                });
            }
        }
        for c in &config.token_models {
            if let Some(existing) = models.iter().find(|m| m.config.model == c.model) {
                if existing.config.max_input_tokens != c.max_input_tokens
                    || existing.config.max_output_tokens != c.max_output_tokens
                {
                    return Err(Error::Config("quota/paid model bounds conflict".into()));
                }
                continue;
            }
            if let Some(binding) = model_bindings.get_mut(&c.model) {
                binding.priced = Some(models.len());
            }
            models.push(Model {
                config: ModelConfig {
                    model: c.model.clone(),
                    price_version: 0,
                    max_input_tokens: c.max_input_tokens,
                    max_output_tokens: c.max_output_tokens,
                    pricing: crate::kernel::Pricing {
                        currency: "QUOTA".into(),
                        input_per_million: Some("0".into()),
                        output_per_million: Some("0".into()),
                        cached_input_per_million: None,
                        cache_creation_per_million: None,
                        cache_writes: None,
                        context_tiers: None,
                        media_tiers: None,
                        max_units: None,
                        minimum_units: None,
                    },
                },
                price: None,
            });
        }
        if config.tenants.iter().any(|t| t.tokens_per_minute.is_some()) {
            for key in &keys {
                if key.tenant.tokens.is_some()
                    && key.models.iter().any(|id| {
                        model_bindings
                            .iter()
                            .find(|(_, b)| b.id == *id)
                            .is_none_or(|(name, b)| {
                                b.priced.is_none()
                                    && !config.accounting.as_ref().is_some_and(|a| {
                                        a.video_models.iter().any(|m| m.pricing.model == *name)
                                    })
                            })
                    })
                {
                    return Err(Error::Config(
                        "TPM requires verified bounds for every authorized model".into(),
                    ));
                }
            }
        }
        if slot.is_none() {
            *slot = Some(shared.clone());
        }
        let data = Arc::new(PreparedData {
            hmac: mac,
            keys,
            index,
            models,
            model_bindings,
            route_ids,
        });
        *cache = Some((fingerprint, Arc::downgrade(&data)));
        drop(cache);
        Ok(Arc::new(Self { lane, data, shared }))
    }
    pub(crate) fn admit_peer(
        &self,
        peer: Option<&TransportPeer>,
    ) -> std::result::Result<(), Rejection> {
        if let Some(edge) = &self.shared.edge {
            use std::hash::BuildHasher;
            let peer = peer.ok_or(Rejection::Unavailable)?;
            let index =
                edge.hash.hash_one(peer.0.ip().to_canonical()) as usize & (edge.buckets.len() - 1);
            edge.buckets[index].admit(self.now())?;
        }
        Ok(())
    }
    pub(crate) fn identity(&self, index: usize) -> (u64, u64) {
        let key = &self.keys[index];
        (key.tenant.config.id, key.id)
    }
    pub(crate) fn route_id(&self, path: &str) -> Option<usize> {
        self.route_ids.get(path).copied()
    }
    #[cfg(test)]
    fn authenticate(
        &self,
        headers: &HeaderMap,
        path: &str,
    ) -> std::result::Result<usize, Rejection> {
        self.authenticate_index(headers, self.route_id(path))
    }
    #[inline]
    pub(crate) fn authenticate_index(
        &self,
        headers: &HeaderMap,
        route: Option<usize>,
    ) -> std::result::Result<usize, Rejection> {
        let index = self.authenticate_key(headers)?;
        if !self.key_allows_route(index, route) {
            return Err(Rejection::Forbidden);
        }
        Ok(index)
    }
    pub(crate) fn key_allows_route(&self, index: usize, route: Option<usize>) -> bool {
        route.is_some_and(|route| {
            route < 256 && self.keys[index].routes[route / 64] & (1u64 << (route % 64)) != 0
        })
    }
    pub(crate) fn key_allows_model(&self, index: usize, model: &str) -> bool {
        self.model_bindings
            .get(model)
            .is_some_and(|m| self.keys[index].models.binary_search(&m.id).is_ok())
    }
    pub(crate) fn authenticate_key(
        &self,
        headers: &HeaderMap,
    ) -> std::result::Result<usize, Rejection> {
        let mut values = headers.get_all(header::AUTHORIZATION).iter();
        let value = values.next().ok_or(Rejection::Unauthorized)?;
        if values.next().is_some() {
            return Err(Rejection::Unauthorized);
        }
        let supplied = value
            .to_str()
            .ok()
            .and_then(|s| s.strip_prefix("Bearer "))
            .filter(|s| s.len() <= 85)
            .ok_or(Rejection::Unauthorized)?;
        let (id, secret) = supplied.split_once('.').ok_or(Rejection::Unauthorized)?;
        if secret.len() != 64 || id.is_empty() || (id.len() > 1 && id.starts_with('0')) {
            return Err(Rejection::Unauthorized);
        }
        let id = id.parse::<u64>().map_err(|_| Rejection::Unauthorized)?;
        let index = *self.index.get(&id).ok_or(Rejection::Unauthorized)?;
        let key = &self.keys[index];
        hmac::verify(&self.hmac, supplied.as_bytes(), key.tag.as_ref())
            .map_err(|_| Rejection::Unauthorized)?;
        Ok(index)
    }
    pub(crate) fn begin(self: &Arc<Self>, index: usize) -> std::result::Result<Ticket, Rejection> {
        let key = &self.keys[index];
        let now = self.now();
        if let Some(rate) = &key.tenant.rate {
            rate.admit(now, self.lane)?;
        }
        if let Some(rate) = &key.state.rate {
            rate.admit(now, self.lane)?;
        }
        let reading = key.tenant.readers.acquire()?;
        Ok(Ticket {
            snapshot: self.clone(),
            key: index,
            reading: Some(reading),
            execution: None,
            token_hold: None,
            reservation: None,
            model: None,
            usage: BillingRecord::default(),
            final_usage: false,
            output_cap: 0,
            dispatched: false,
        })
    }
    fn now(&self) -> u64 {
        self.shared
            .epoch
            .elapsed()
            .as_nanos()
            .min(u128::from(u64::MAX)) as u64
    }
    pub(crate) fn accounting_status(&self) -> Option<AccountingStatus> {
        self.shared.accounting.as_ref().map(|a| a.status())
    }
}
pub(crate) struct Ticket {
    snapshot: Arc<PreparedAccess>,
    key: usize,
    reading: Option<CounterPermit>,
    execution: Option<CounterPermit>,
    token_hold: Option<(u32, u64)>,
    reservation: Option<Reservation>,
    model: Option<usize>,
    usage: BillingRecord,
    final_usage: bool,
    output_cap: u64,
    dispatched: bool,
}
impl Ticket {
    pub(crate) fn allows_model(&self, model: &str) -> bool {
        self.snapshot.key_allows_model(self.key, model)
    }

    pub(crate) fn admit_video(&mut self, model: &str) -> Result<(Arc<Accounting>, usize, u64)> {
        if !self.allows_model(model) {
            return Err(Rejection::Forbidden.error());
        }
        let key = &self.snapshot.keys[self.key];
        self.execution = Some(key.tenant.execution.acquire().map_err(Rejection::error)?);
        let index = key
            .account_index
            .ok_or_else(|| Rejection::Forbidden.error())?;
        let accounting = self
            .snapshot
            .shared
            .accounting
            .clone()
            .ok_or_else(|| Rejection::Forbidden.error())?;
        let account_id = key
            .tenant
            .config
            .account_id
            .ok_or_else(|| Rejection::Forbidden.error())?;
        Ok((accounting, index, account_id))
    }

    pub(crate) fn metered(&self) -> bool {
        self.model.is_some()
    }
    pub(crate) fn identity(&self) -> (u64, u64) {
        let k = &self.snapshot.keys[self.key];
        (k.tenant.config.id, k.id)
    }
    pub(crate) fn usage_complete(&self) -> bool {
        self.final_usage
    }
    pub(crate) fn usage(&self) -> &BillingRecord {
        &self.usage
    }
    pub(crate) fn requires_metering(&self) -> bool {
        self.snapshot.shared.accounting.is_some()
            || self.snapshot.keys[self.key].tenant.tokens.is_some()
    }

    pub(crate) fn end_reading(&mut self) {
        self.reading.take();
    }
    #[cfg(test)]
    pub(crate) fn admit_execution(
        &mut self,
        chain: &crate::buffer::BufferChain,
        model: &str,
        protocol: &str,
        stream: bool,
    ) -> std::result::Result<(), Rejection> {
        self.admit_inner(chain, model, None, stream, true, |v| {
            crate::protocol::inspect_metered(protocol, v, stream, model)
        })
    }
    pub(crate) fn admit_with_adapter(
        &mut self,
        chain: &crate::buffer::BufferChain,
        model: &str,
        metering_model: Option<&str>,
        adapter: &dyn crate::protocol::ProtocolAdapter,
        stream: bool,
    ) -> std::result::Result<(), Rejection> {
        self.admit_inner(chain, model, metering_model, stream, true, |v| {
            adapter.inspect_metered_request(v, stream, model)
        })
    }
    fn admit_inner(
        &mut self,
        chain: &crate::buffer::BufferChain,
        effective_model: &str,
        metering_model: Option<&str>,
        _stream: bool,
        acquire_execution: bool,
        inspect: impl Fn(crate::json::Ref<'_>) -> Result<crate::protocol::MeteredRequest>,
    ) -> std::result::Result<(), Rejection> {
        let key = &self.snapshot.keys[self.key];
        let binding = *self
            .snapshot
            .model_bindings
            .get(metering_model.unwrap_or(effective_model))
            .ok_or(Rejection::Forbidden)?;
        if key.models.binary_search(&binding.id).is_err() {
            return Err(Rejection::Forbidden);
        }
        if acquire_execution {
            self.execution = Some(key.tenant.execution.acquire()?);
        }
        if !self.requires_metering() {
            return Ok(());
        }
        let i = binding.priced.ok_or(Rejection::Forbidden)?;
        let m = &self.snapshot.models[i];
        let facts = inspect_chain(chain, inspect).map_err(|_| Rejection::InvalidRequest)?;
        if !facts.model_matches {
            return Err(Rejection::InvalidRequest);
        }
        // Caller caps stay optional: the verified model output limit bounds
        // the charge when the request declares none.
        let output_cap = match facts.output_cap {
            Some(cap) if cap > 0 && cap <= m.config.max_output_tokens => cap,
            Some(_) => return Err(Rejection::InvalidRequest),
            None if m.config.max_output_tokens > 0 => m.config.max_output_tokens,
            None => return Err(Rejection::InvalidRequest),
        };
        let tokens = m
            .config
            .max_input_tokens
            .checked_add(output_cap)
            .ok_or(Rejection::InvalidRequest)?;
        if let Some(window) = &key.tenant.tokens {
            let epoch = window.reserve(self.snapshot.now(), tokens)?;
            self.token_hold = Some((epoch, tokens));
        }
        if let Some(accounting) = &self.snapshot.shared.accounting {
            let price = m.price.as_ref().ok_or(Rejection::Forbidden)?;
            let account = key.account_index.ok_or(Rejection::Forbidden)?;
            if self
                .snapshot
                .shared
                .accounting_config
                .as_ref()
                .and_then(|a| a.accounts.get(account))
                .map(|a| a.currency.as_str())
                != Some(m.config.pricing.currency.as_str())
            {
                return Err(Rejection::Forbidden);
            }
            let cost = price
                .upper_bound(m.config.max_input_tokens, output_cap)
                .map_err(|_| Rejection::Unavailable)?;
            let mut reservation = accounting.reserve(account, cost, tokens)?;
            let record = reservation.record_mut();
            record.tenant_id = key.tenant.config.id;
            record.credential_id = key.id;
            record.model_index = i as u32;
            record.price_version = m.config.price_version;
            self.reservation = Some(reservation);
        }
        self.model = Some(i);
        self.output_cap = output_cap;
        Ok(())
    }
    pub(crate) fn begin_server_tool_run(&mut self) -> std::result::Result<(), Rejection> {
        self.execution = Some(self.snapshot.keys[self.key].tenant.execution.acquire()?);
        Ok(())
    }
    pub(crate) fn new_tool_attempt(&self) -> Self {
        Self {
            snapshot: self.snapshot.clone(),
            key: self.key,
            reading: None,
            execution: None,
            token_hold: None,
            reservation: None,
            model: None,
            usage: BillingRecord::default(),
            final_usage: false,
            output_cap: 0,
            dispatched: false,
        }
    }
    pub(crate) fn admit_tool_attempt(
        &mut self,
        chain: &crate::buffer::BufferChain,
        model: &str,
        metering_model: Option<&str>,
        adapter: &dyn crate::protocol::ProtocolAdapter,
    ) -> std::result::Result<(), Rejection> {
        self.admit_inner(chain, model, metering_model, false, false, |v| {
            adapter.inspect_metered_request(v, false, model)
        })
    }
    pub(crate) fn dispatched(&mut self) {
        self.dispatched = true;
        if let Some(r) = &mut self.reservation {
            r.dispatched();
        }
    }
    pub(crate) fn invalidate_usage(&mut self) {
        self.final_usage = false;
        if let Some(r) = &mut self.reservation {
            let record = r.record_mut();
            record.outcome = if self.dispatched {
                Outcome::Unknown
            } else {
                Outcome::Unsent
            };
            record.charge_peta = None;
            if let Some(e) = &mut record.speech {
                e.usage.complete = false;
                e.usage.final_units = None;
            }
        }
    }
    pub(crate) fn observe(&mut self, r: &BillingRecord, complete: bool) -> Result<()> {
        let result = self.observe_inner(r, complete);
        if result.is_err() {
            self.invalidate_usage();
        }
        result
    }
    fn observe_inner(&mut self, r: &BillingRecord, complete: bool) -> Result<()> {
        if let Some(i) = self.model {
            let m = &self.snapshot.models[i];
            if [
                (self.usage.input_tokens, r.input_tokens),
                (self.usage.output_tokens, r.output_tokens),
                (self.usage.cached_input_tokens, r.cached_input_tokens),
                (
                    self.usage.cache_creation_input_tokens,
                    r.cache_creation_input_tokens,
                ),
            ]
            .iter()
            .any(|(a, b)| matches!((a,b),(Some(a),Some(b))if b<a))
            {
                return Err(Error::Protocol("upstream usage regressed".into()));
            }
            self.usage = r.clone();
            if let Some(reservation) = &mut self.reservation {
                reservation.record_mut().usage = TokenCounts::from_record(r);
            }
            if r.input_tokens
                .is_some_and(|n| n > m.config.max_input_tokens)
                || r.output_tokens.is_some_and(|n| n > self.output_cap)
            {
                return Err(Error::Protocol(
                    "provider violated funded token upper bound".into(),
                ));
            }
            if complete && r.input_tokens.is_some() && r.output_tokens.is_some() {
                if let Some(price) = &m.price
                    && let Some(cost) = price.cost(r)?
                {
                    self.reservation
                        .as_mut()
                        .expect("funded reservation")
                        .final_usage(TokenCounts::from_record(r), cost)
                        .map_err(|_| {
                            Error::Protocol("provider exceeded funded reservation".into())
                        })?;
                }
                self.final_usage = true;
            }
        }
        Ok(())
    }
}
impl SharedState {
    pub(crate) fn accounting_status(&self) -> Option<AccountingStatus> {
        self.accounting.as_ref().map(|a| a.status())
    }
    pub(crate) fn video_accounting(&self) -> Option<Arc<Accounting>> {
        self.accounting.clone()
    }
    pub(crate) fn stop_accounting(&self) {
        if let Some(a) = &self.accounting {
            a.stop();
        }
    }
}
impl Drop for Ticket {
    fn drop(&mut self) {
        self.end_reading();
        let tenant = &self.snapshot.keys[self.key].tenant;
        self.execution.take();
        if let Some((epoch, reserved)) = self.token_hold
            && let Some(window) = &tenant.tokens
        {
            let unused = if !self.dispatched {
                reserved
            } else if self.final_usage {
                reserved.saturating_sub(self.usage.total_tokens().unwrap_or(reserved))
            } else {
                0
            };
            window.refund(epoch, unused);
        }
    }
}
#[cfg(test)]
fn inspect(
    chain: &crate::buffer::BufferChain,
    protocol: &str,
    stream: bool,
    effective_model: &str,
) -> Result<crate::protocol::MeteredRequest> {
    inspect_chain(chain, |v| {
        crate::protocol::inspect_metered(protocol, v, stream, effective_model)
    })
}
pub(crate) fn inspect_chain<T>(
    chain: &crate::buffer::BufferChain,
    inspect: impl Fn(crate::json::Ref<'_>) -> Result<T>,
) -> Result<T> {
    thread_local! {static INPUT:std::cell::RefCell<Vec<u8>>=const{std::cell::RefCell::new(Vec::new())};}
    let inspect = |bytes: &[u8]| crate::json::with_slice(bytes, &inspect);
    let mut segments = chain.segments();
    let first = segments
        .next()
        .ok_or_else(|| Error::Invalid("empty request".into()))?;
    if chain.len() == 1 {
        return inspect(first);
    }
    INPUT.with(|cell| {
        let mut bytes = cell.borrow_mut();
        bytes.clear();
        bytes.extend_from_slice(first);
        for segment in segments {
            bytes.extend_from_slice(segment);
        }
        let result = inspect(&bytes);
        if bytes.capacity() > 256 * 1024 {
            *bytes = Vec::new();
        }
        result
    })
}

#[cfg(test)]
mod tests;
