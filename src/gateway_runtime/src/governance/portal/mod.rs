//! External Portal credentials and funded grants. No user/key directory replication.
//! This module is native-only; kernel remains the single owner of metering/pricing.
use crate::{Error, Result, billing::BillingRecord};
use crossbeam_queue::ArrayQueue;
use ring::{
    hmac,
    rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, Read, Seek, Write},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::*},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

mod config;
pub use config::PortalConfig;
use config::{decimal, parse_money};
mod journal;
#[cfg(test)]
use journal::Journal;
use journal::writer;

fn random_hex() -> Result<String> {
    let mut bytes = [0; 16];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| Error::Config("cannot generate portal epoch".into()))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}
fn uuid() -> Result<String> {
    let h = random_hex()?;
    Ok(format!(
        "{}-{}-4{}-a{}-{}",
        &h[..8],
        &h[8..12],
        &h[13..16],
        &h[17..20],
        &h[20..]
    ))
}
fn millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}
fn policy(status: http::StatusCode, reason: &'static str) -> Error {
    Error::Policy {
        status,
        reason,
        retry_after: None,
    }
}
fn unavailable() -> Error {
    policy(http::StatusCode::SERVICE_UNAVAILABLE, "portal_unavailable")
}
fn denied() -> Error {
    policy(http::StatusCode::FORBIDDEN, "access_denied")
}

#[derive(Clone, Deserialize, Serialize)]
struct Model {
    model: String,
    price_version: String,
    max_input_tokens: u64,
    max_output_tokens: u64,
    pricing: crate::kernel::Pricing,
    #[serde(skip)]
    compiled: Option<crate::kernel::CompiledPricing>,
}
impl Model {
    fn compile(&mut self) -> Result<()> {
        if self.max_input_tokens == 0
            || self.max_output_tokens == 0
            || self
                .max_input_tokens
                .checked_add(self.max_output_tokens)
                .is_none()
        {
            return Err(unavailable());
        }
        self.compiled = Some(self.pricing.compile()?);
        Ok(())
    }
}
#[derive(Deserialize)]
struct Binding {
    key_id: String,
    tenant_id: String,
    account_id: String,
    currency: String,
    version: u64,
    routes: Vec<String>,
    models: Vec<Model>,
    valid_for_ms: u64,
}
struct Cached {
    binding: Option<Arc<Binding>>,
    weight: usize,
    expires: Instant,
}
#[derive(Deserialize)]
struct GrantWire {
    grant_id: String,
    account_id: String,
    key_id: String,
    money_peta: String,
    tokens: String,
    expires_at_ms: u64,
    models: Vec<Model>,
}
struct Credit {
    money: u128,
    tokens: u64,
}
struct Grant {
    wire: GrantWire,
    weight: usize,
    credit: Mutex<Credit>,
    active: AtomicUsize,
    returning: AtomicBool,
    retire: AtomicBool,
}
#[derive(Clone, Serialize, Deserialize)]
struct Record {
    event_id: String,
    model: String,
    price_version: String,
    outcome: String,
    occurred_at_ms: u64,
    input_tokens: Option<String>,
    output_tokens: Option<String>,
    cached_tokens: Option<String>,
    cache_write_tokens: Option<String>,
    charge_peta: Option<String>,
    reserved_peta: String,
    reserved_tokens: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    supplier_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    upstream_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    upstream_request_id: Option<String>,
}
#[derive(Clone, Serialize, Deserialize)]
struct Batch {
    node_id: String,
    boot: String,
    grant_id: String,
    records: Vec<Record>,
}
#[derive(Clone, Serialize, Deserialize)]
struct Delivery {
    id: String,
    path: String,
    body: serde_json::Value,
}
#[derive(Serialize, Deserialize)]
#[serde(tag = "kind")]
enum WalRecord {
    Intent { delivery: Delivery },
    Pending { delivery: Delivery },
    Ack { id: String },
}
struct Completion {
    delivery: Delivery,
    refund: Option<(Arc<Grant>, u128, u64)>,
    intent: bool,
    persisted: Option<tokio::sync::oneshot::Sender<()>>,
}
const ADMISSION_CLOSED: usize = 1usize << (usize::BITS - 1);
const PENDING_MASK: usize = !ADMISSION_CLOSED;
struct Shared {
    config: PortalConfig,
    token: String,
    boot: String,
    sequence: AtomicU64,
    cache: Vec<Mutex<HashMap<[u8; 32], Cached>>>,
    cache_bytes: Vec<AtomicUsize>,
    fingerprint: hmac::Key,
    flights: Vec<tokio::sync::Mutex<()>>,
    resolving: tokio::sync::Semaphore,
    grants: Mutex<HashMap<String, Vec<Arc<Grant>>>>,
    grant_requests: Mutex<HashMap<String, serde_json::Value>>,
    grant_slots: AtomicUsize,
    grant_bytes: AtomicUsize,
    cache_epoch: AtomicU64,
    queue: ArrayQueue<Completion>,
    pending: AtomicUsize,
    healthy: AtomicBool,
    stop: AtomicBool,
    closed: AtomicBool,
    settled: AtomicU64,
    unknown: AtomicU64,
}
pub(crate) struct Portal {
    shared: Arc<Shared>,
    client: reqwest::Client,
    worker: std::thread::Thread,
}
impl Drop for Portal {
    fn drop(&mut self) {
        self.stop();
    }
}
fn client(timeout: u64) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(Duration::from_millis(timeout))
        .connect_timeout(Duration::from_millis(timeout))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .map_err(|_| unavailable())
}
async fn request(
    client: &reqwest::Client,
    s: &Shared,
    path: &str,
    body: Option<&serde_json::Value>,
) -> Result<serde_json::Value> {
    let url = format!(
        "{}/api/billing/gateway/{path}",
        s.config.url.trim_end_matches('/')
    );
    let req = if let Some(body) = body {
        client.post(url).json(body)
    } else {
        client.get(url)
    };
    let mut response = req
        .bearer_auth(&s.token)
        .send()
        .await
        .map_err(|_| unavailable())?;
    if !response.status().is_success() {
        return Err(match response.status().as_u16() {
            401 => policy(http::StatusCode::UNAUTHORIZED, "invalid_credentials"),
            402 => policy(http::StatusCode::PAYMENT_REQUIRED, "insufficient_balance"),
            403 => denied(),
            400 | 409 | 422 => policy(http::StatusCode::CONFLICT, "portal_contract_rejected"),
            429 => policy(http::StatusCode::TOO_MANY_REQUESTS, "spend_budget_exceeded"),
            _ => unavailable(),
        });
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| unavailable())? {
        if bytes.len() + chunk.len() > 1024 * 1024 {
            return Err(unavailable());
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| unavailable())
}
impl Portal {
    pub(crate) fn prepare(
        config: &PortalConfig,
        token: String,
        slot: &Mutex<Option<Arc<Self>>>,
    ) -> Result<Arc<Self>> {
        config.validate()?;
        if token.len() < 32 {
            return Err(Error::Config(
                "portal service token requires at least 32 bytes".into(),
            ));
        }
        let mut slot = slot.lock().map_err(|_| unavailable())?;
        if let Some(previous) = slot.as_ref() {
            if previous.shared.config != *config || previous.shared.token != token {
                return Err(Error::Config("portal configuration/credentials changes require restart; pending funds cannot be reset".into()));
            }
            return Ok(previous.clone());
        }
        let shared = Arc::new(Shared {
            config: config.clone(),
            token,
            boot: random_hex()?,
            sequence: AtomicU64::new(1),
            cache: (0..16).map(|_| Mutex::new(HashMap::new())).collect(),
            cache_bytes: (0..16).map(|_| AtomicUsize::new(0)).collect(),
            fingerprint: hmac::Key::new(hmac::HMAC_SHA256, random_hex()?.as_bytes()),
            flights: (0..64).map(|_| tokio::sync::Mutex::new(())).collect(),
            resolving: tokio::sync::Semaphore::new(config.max_resolving),
            grants: Mutex::new(HashMap::new()),
            grant_requests: Mutex::new(HashMap::new()),
            grant_slots: AtomicUsize::new(0),
            grant_bytes: AtomicUsize::new(0),
            cache_epoch: AtomicU64::new(0),
            queue: ArrayQueue::new(config.max_pending.saturating_mul(2)),
            pending: AtomicUsize::new(0),
            healthy: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            settled: AtomicU64::new(0),
            unknown: AtomicU64::new(0),
        });
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let background = shared.clone();
        let handle = std::thread::Builder::new()
            .name("restai-portal-settlement".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    writer(background.clone(), tx)
                }));
                if result.is_err() {
                    background.healthy.store(false, Release);
                }
                background.closed.store(true, Release);
            })?;
        let portal = Arc::new(Self {
            client: client(config.timeout_ms)?,
            shared,
            worker: handle.thread().clone(),
        });
        drop(handle);
        rx.recv().map_err(|_| unavailable())??;
        *slot = Some(portal.clone());
        Ok(portal)
    }
    pub(crate) fn stop(&self) {
        self.shared.pending.fetch_or(ADMISSION_CLOSED, AcqRel);
        self.shared.stop.store(true, Release);
        self.worker.unpark();
    }
    pub(crate) fn status(&self) -> crate::access::AccountingStatus {
        crate::access::AccountingStatus {
            pending: self.shared.pending.load(Acquire) & PENDING_MASK,
            closed: self.shared.closed.load(Acquire),
            healthy: self.shared.healthy.load(Acquire),
            settled: self.shared.settled.load(Relaxed),
            unknown: self.shared.unknown.load(Relaxed),
            boot: hex_boot(&self.shared.boot),
            video_tasks: 0,
            video_unsettled: 0,
            video_settled: 0,
        }
    }
    pub(crate) async fn authenticate(
        self: &Arc<Self>,
        headers: &http::HeaderMap,
        path: &str,
    ) -> Result<Ticket> {
        self.authenticate_binding(headers, Some(path)).await
    }
    pub(crate) async fn authenticate_catalog(
        self: &Arc<Self>,
        headers: &http::HeaderMap,
    ) -> Result<Ticket> {
        self.authenticate_binding(headers, None).await
    }
    async fn authenticate_binding(
        self: &Arc<Self>,
        headers: &http::HeaderMap,
        path: Option<&str>,
    ) -> Result<Ticket> {
        if !self.shared.healthy.load(Acquire) || self.shared.stop.load(Acquire) {
            return Err(unavailable());
        }
        let mut values = headers.get_all(http::header::AUTHORIZATION).iter();
        let value = values
            .next()
            .ok_or_else(|| policy(http::StatusCode::UNAUTHORIZED, "invalid_credentials"))?;
        if values.next().is_some() {
            return Err(policy(
                http::StatusCode::UNAUTHORIZED,
                "invalid_credentials",
            ));
        }
        let raw = value
            .to_str()
            .ok()
            .and_then(|s| s.strip_prefix("Bearer "))
            .filter(|s| s.len() >= 16 && s.len() <= 256)
            .ok_or_else(|| policy(http::StatusCode::UNAUTHORIZED, "invalid_credentials"))?;
        let tag = hmac::sign(&self.shared.fingerprint, raw.as_bytes());
        let mut digest = [0u8; 32];
        digest.copy_from_slice(tag.as_ref());
        let shard = digest[0] as usize % 16;
        let cached = || {
            self.shared.cache[shard].lock().ok().and_then(|c| {
                c.get(&digest)
                    .filter(|v| v.expires > Instant::now())
                    .map(|v| v.binding.clone())
            })
        };
        let binding = if let Some(binding) = cached() {
            binding.ok_or_else(|| policy(http::StatusCode::UNAUTHORIZED, "invalid_credentials"))?
        } else {
            let _capacity = self
                .shared
                .resolving
                .try_acquire()
                .map_err(|_| unavailable())?;
            let _flight = tokio::time::timeout(
                Duration::from_millis(self.shared.config.timeout_ms),
                self.shared.flights[digest[1] as usize % 64].lock(),
            )
            .await
            .map_err(|_| unavailable())?;
            if let Some(binding) = cached() {
                binding
                    .ok_or_else(|| policy(http::StatusCode::UNAUTHORIZED, "invalid_credentials"))?
            } else {
                let epoch = self.shared.cache_epoch.load(Acquire);
                let verified_from = Instant::now();
                let value = request(
                    &self.client,
                    &self.shared,
                    "resolve",
                    Some(&serde_json::json!({"key":raw})),
                )
                .await;
                let value = match value {
                    Ok(v) => v,
                    Err(error) => {
                        if matches!(&error,Error::Policy{status,..} if *status==http::StatusCode::UNAUTHORIZED)
                            && let Ok(mut cache) = self.shared.cache[shard].lock()
                        {
                            let mut used = self.shared.cache_bytes[shard].load(Relaxed);
                            let limit = (self.shared.config.cache_max_bytes / 16).max(256);
                            while cache.len() >= (self.shared.config.cache_capacity / 16).max(1)
                                || used.saturating_add(256) > limit
                            {
                                let Some(victim) = cache.keys().next().copied() else {
                                    break;
                                };
                                if let Some(old) = cache.remove(&victim) {
                                    used = used.saturating_sub(old.weight);
                                }
                            }
                            if let Some(old) = cache.insert(
                                digest,
                                Cached {
                                    binding: None,
                                    weight: 256,
                                    expires: Instant::now() + Duration::from_millis(500),
                                },
                            ) {
                                used = used.saturating_sub(old.weight);
                            }
                            self.shared.cache_bytes[shard].store(used + 256, Relaxed);
                        }

                        return Err(error);
                    }
                };
                let weight = serde_json::to_vec(&value)
                    .map_err(|_| unavailable())?
                    .len()
                    .saturating_mul(2)
                    .saturating_add(512);
                let mut b: Binding = serde_json::from_value(value).map_err(|_| unavailable())?;
                if b.key_id.parse::<u64>().is_err()
                    || b.tenant_id.parse::<u64>().is_err()
                    || b.account_id.is_empty()
                    || b.models.len() > 256
                    || b.routes.len() > 256
                    || b.version == 0
                {
                    return Err(unavailable());
                }
                for model in &mut b.models {
                    model.compile()?;
                    if model.pricing.currency != b.currency {
                        return Err(unavailable());
                    }
                }
                if self.shared.cache_epoch.load(Acquire) != epoch {
                    return Err(unavailable());
                }
                let ttl = b.valid_for_ms.min(self.shared.config.cache_ttl_ms);
                let b = Arc::new(b);
                let mut cache = self.shared.cache[shard].lock().map_err(|_| unavailable())?;
                if self.shared.cache_epoch.load(Acquire) != epoch {
                    return Err(unavailable());
                }
                let byte_limit = (self.shared.config.cache_max_bytes / 16).max(1);
                if weight <= byte_limit {
                    let mut used = self.shared.cache_bytes[shard].load(Relaxed);
                    while cache.len() >= (self.shared.config.cache_capacity / 16).max(1)
                        || used.saturating_add(weight) > byte_limit
                    {
                        let Some(victim) = cache.keys().next().copied() else {
                            break;
                        };
                        if let Some(old) = cache.remove(&victim) {
                            used = used.saturating_sub(old.weight);
                        }
                    }
                    if let Some(old) = cache.insert(
                        digest,
                        Cached {
                            binding: Some(b.clone()),
                            weight,
                            expires: verified_from + Duration::from_millis(ttl),
                        },
                    ) {
                        used = used.saturating_sub(old.weight);
                    }
                    self.shared.cache_bytes[shard].store(used + weight, Relaxed);
                }
                b
            }
        };
        if path.is_some_and(|path| !binding.routes.iter().any(|r| r == path)) {
            return Err(denied());
        }
        Ok(Ticket {
            portal: self.clone(),
            binding,
            authorization: value.clone(),
            reservation: None,
            usage: BillingRecord::default(),
            complete: false,
            dispatched: false,
            supplier_id: None,
            upstream_model: None,
            upstream_request_id: None,
        })
    }
    async fn grant(
        self: &Arc<Self>,
        binding: &Binding,
        raw: &str,
        minimum: u128,
        tokens: u64,
    ) -> Result<Arc<Grant>> {
        let find = || {
            self.shared.grants.lock().ok().and_then(|g| {
                g.get(&binding.key_id).and_then(|list| {
                    list.iter()
                        .find(|g| {
                            g.wire.expires_at_ms > millis()
                                && !g.returning.load(Acquire)
                                && !g.retire.load(Acquire)
                                && g.credit
                                    .lock()
                                    .is_ok_and(|c| c.money >= minimum && c.tokens >= tokens)
                        })
                        .cloned()
                })
            })
        };
        if let Some(g) = find() {
            return Ok(g);
        }
        let index = binding.key_id.parse::<usize>().unwrap_or(0) % 64;
        let _flight = tokio::time::timeout(
            Duration::from_millis(self.shared.config.timeout_ms),
            self.shared.flights[index].lock(),
        )
        .await
        .map_err(|_| unavailable())?;
        if let Some(g) = find() {
            return Ok(g);
        }
        // Bound active cold-key grant state independently of the credential cache.
        {
            let grants = self.shared.grants.lock().map_err(|_| unavailable())?;
            if !grants.contains_key(&binding.key_id)
                && grants.len() >= self.shared.config.cache_capacity
            {
                return Err(unavailable());
            }
        }
        {
            let grants = self.shared.grants.lock().map_err(|_| unavailable())?;
            if let Some(list) = grants.get(&binding.key_id) {
                for grant in list {
                    grant.retire.store(true, Release);
                }
                if list.len() >= 16 {
                    return Err(unavailable());
                }
            }
        }
        let amount = parse_money(&self.shared.config.grant_amount)?.max(minimum);
        let mut body = {
            let mut requests = self
                .shared
                .grant_requests
                .lock()
                .map_err(|_| unavailable())?;
            if requests.len() >= self.shared.config.cache_capacity
                && !requests.contains_key(&binding.key_id)
            {
                return Err(unavailable());
            }
            requests.entry(binding.key_id.clone()).or_insert(serde_json::json!({"node_id":self.shared.config.node_id,"boot":self.shared.boot,"request_id":uuid()?,"amount":decimal(amount),"tokens":self.shared.config.grant_tokens.max(tokens).to_string(),"minimum_amount":decimal(minimum),"minimum_tokens":tokens.to_string(),"event_id_format":"grant-v1"})).clone()
        };
        self.shared
            .grant_slots
            .fetch_update(AcqRel, Acquire, |n| {
                (n < self.shared.config.max_grants).then_some(n + 1)
            })
            .map_err(|_| unavailable())?;
        let mut slot = GrantSlot {
            shared: self.shared.clone(),
            keep: false,
            weight: 0,
        };
        body.as_object_mut()
            .ok_or_else(unavailable)?
            .insert("key".into(), serde_json::Value::String(raw.into()));
        let value = request(&self.client, &self.shared, "grants", Some(&body)).await?;
        let weight = serde_json::to_vec(&value)
            .map_err(|_| unavailable())?
            .len()
            .saturating_mul(2)
            .saturating_add(512);
        self.shared
            .grant_bytes
            .fetch_update(AcqRel, Acquire, |n| {
                n.checked_add(weight)
                    .filter(|v| *v <= self.shared.config.grant_max_bytes)
            })
            .map_err(|_| {
                self.shared.healthy.store(false, Release);
                unavailable()
            })?;
        slot.weight = weight;
        let mut wire: GrantWire = serde_json::from_value(value).map_err(|_| unavailable())?;
        self.shared
            .grant_requests
            .lock()
            .map_err(|_| unavailable())?
            .remove(&binding.key_id);
        if wire.account_id != binding.account_id
            || wire.key_id != binding.key_id
            || wire.models.len() > 256
        {
            return Err(unavailable());
        }
        for m in &mut wire.models {
            m.compile()?;
            if m.pricing.currency != binding.currency {
                return Err(unavailable());
            }
        }
        let credit = Credit {
            money: wire.money_peta.parse().map_err(|_| unavailable())?,
            tokens: wire.tokens.parse().map_err(|_| unavailable())?,
        };
        let g = Arc::new(Grant {
            wire,
            weight,
            credit: Mutex::new(credit),
            active: AtomicUsize::new(0),
            returning: AtomicBool::new(false),
            retire: AtomicBool::new(false),
        });
        self.shared
            .grants
            .lock()
            .map_err(|_| unavailable())?
            .entry(binding.key_id.clone())
            .or_default()
            .push(g.clone());
        slot.keep = true;
        Ok(g)
    }
}
struct GrantSlot {
    shared: Arc<Shared>,
    keep: bool,
    weight: usize,
}
impl Drop for GrantSlot {
    fn drop(&mut self) {
        if !self.keep {
            self.shared.grant_slots.fetch_sub(1, Release);
            self.shared.grant_bytes.fetch_sub(self.weight, Release);
        }
    }
}
fn hex_boot(s: &str) -> [u8; 16] {
    let mut out = [0; 16];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).unwrap_or(0);
    }
    out
}
// Grant-bound IDs allow the Portal to retire closed-grant receipts without enabling
// a previously accepted event to be rebound to a different grant. WAL replay keeps its stored ID.
fn funded_event_id(boot: &str, grant: &str, sequence: u64) -> String {
    format!("{boot}:{grant}:{sequence}")
}
struct Reservation {
    grant: Arc<Grant>,
    model: Model,
    money: u128,
    tokens: u64,
    output_cap: u64,
    sequence: u64,
    occurred: u64,
}
pub(crate) struct Ticket {
    portal: Arc<Portal>,
    binding: Arc<Binding>,
    authorization: http::HeaderValue,
    reservation: Option<Reservation>,
    usage: BillingRecord,
    complete: bool,
    dispatched: bool,
    supplier_id: Option<String>,
    upstream_model: Option<String>,
    upstream_request_id: Option<String>,
}
impl Ticket {
    pub(crate) fn durable(&self) -> bool {
        self.portal.shared.config.durable_request
    }
    pub(crate) fn bind_supplier(&mut self, url: &str, model: &str) {
        self.supplier_id = self.portal.shared.config.supplier_routes.get(url).cloned();
        self.upstream_model = self.supplier_id.as_ref().map(|_| model.to_owned());
    }
    pub(crate) fn correlation(&self) -> Option<String> {
        self.reservation
            .as_ref()
            .map(|r| funded_event_id(&self.portal.shared.boot, &r.grant.wire.grant_id, r.sequence))
    }
    pub(crate) fn upstream_headers(&mut self, headers: &http::HeaderMap) {
        self.upstream_request_id = headers
            .get("x-request-id")
            .or_else(|| headers.get("request-id"))
            .and_then(|v| v.to_str().ok())
            .filter(|v| !v.is_empty() && v.len() <= 256 && v.bytes().all(|b| b.is_ascii_graphic()))
            .map(str::to_owned);
    }
    async fn wait_persisted(&self, rx: tokio::sync::oneshot::Receiver<()>) -> Result<()> {
        tokio::time::timeout(
            Duration::from_millis(self.portal.shared.config.timeout_ms),
            rx,
        )
        .await
        .map_err(|_| unavailable())?
        .map_err(|_| unavailable())
    }
    pub(crate) async fn finish(&mut self) -> Result<()> {
        if !self.durable() || self.reservation.is_none() {
            return Ok(());
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.enqueue(Some(tx));
        self.wait_persisted(rx).await
    }

    pub(crate) fn identity(&self) -> (u64, u64) {
        (
            self.binding.tenant_id.parse().unwrap_or(0),
            self.binding.key_id.parse().unwrap_or(0),
        )
    }
    pub(crate) fn allows_route(&self, path: &str) -> bool {
        self.binding.routes.iter().any(|r| r == path)
    }
    pub(crate) fn allows_model(&self, model: &str) -> bool {
        self.binding.models.iter().any(|m| m.model == model)
    }
    pub(crate) fn metered(&self) -> bool {
        self.reservation.is_some()
    }
    pub(crate) fn usage(&self) -> &BillingRecord {
        &self.usage
    }
    pub(crate) fn usage_complete(&self) -> bool {
        self.complete
    }
    pub(crate) fn new_attempt(&self) -> Self {
        Self {
            portal: self.portal.clone(),
            binding: self.binding.clone(),
            authorization: self.authorization.clone(),
            reservation: None,
            usage: BillingRecord::default(),
            complete: false,
            dispatched: false,
            supplier_id: None,
            upstream_model: None,
            upstream_request_id: None,
        }
    }
    pub(crate) async fn admit(
        &mut self,
        chain: &crate::buffer::BufferChain,
        effective: &str,
        metering: Option<&str>,
        adapter: &dyn crate::protocol::ProtocolAdapter,
        stream: bool,
    ) -> Result<()> {
        if self.reservation.is_some() {
            return Err(unavailable());
        }
        let name = metering.unwrap_or(effective);
        if !self.allows_model(name) {
            return Err(denied());
        }
        let facts = crate::access::inspect_chain(chain, |v| {
            adapter.inspect_metered_request(v, stream, effective)
        })?;
        if !facts.model_matches || facts.output_cap == 0 {
            return Err(policy(
                http::StatusCode::BAD_REQUEST,
                "unsupported_funded_request",
            ));
        }
        let quoted = self
            .binding
            .models
            .iter()
            .find(|m| m.model == name)
            .ok_or_else(denied)?;
        if facts.output_cap > quoted.max_output_tokens {
            return Err(policy(
                http::StatusCode::BAD_REQUEST,
                "unsupported_funded_request",
            ));
        }
        let initial = quoted
            .compiled
            .as_ref()
            .ok_or_else(unavailable)?
            .upper_bound(quoted.max_input_tokens, facts.output_cap)?;
        let tokens = quoted
            .max_input_tokens
            .checked_add(facts.output_cap)
            .ok_or_else(unavailable)?;
        let raw = self
            .authorization
            .to_str()
            .ok()
            .and_then(|s| s.strip_prefix("Bearer "))
            .ok_or_else(unavailable)?;
        let grant = self
            .portal
            .grant(&self.binding, raw, initial, tokens)
            .await?;
        let model = grant
            .wire
            .models
            .iter()
            .find(|m| m.model == name)
            .cloned()
            .ok_or_else(denied)?;
        if facts.output_cap > model.max_output_tokens {
            return Err(policy(
                http::StatusCode::BAD_REQUEST,
                "unsupported_funded_request",
            ));
        }
        let money = model
            .compiled
            .as_ref()
            .ok_or_else(unavailable)?
            .upper_bound(model.max_input_tokens, facts.output_cap)?;
        let tokens = model
            .max_input_tokens
            .checked_add(facts.output_cap)
            .ok_or_else(unavailable)?;
        let s = &self.portal.shared;
        if !s.healthy.load(Acquire) || s.stop.load(Acquire) {
            return Err(unavailable());
        }
        s.pending
            .fetch_update(AcqRel, Acquire, |n| {
                (n & ADMISSION_CLOSED == 0 && n & PENDING_MASK < s.config.max_pending)
                    .then_some(n + 1)
            })
            .map_err(|_| unavailable())?;
        let sequence = {
            let mut credit = grant.credit.lock().map_err(|_| {
                s.pending.fetch_sub(1, Release);
                unavailable()
            })?;
            if credit.money < money
                || credit.tokens < tokens
                || grant.wire.expires_at_ms <= millis()
                || grant.returning.load(Acquire)
                || grant.retire.load(Acquire)
            {
                s.pending.fetch_sub(1, Release);
                return Err(policy(
                    http::StatusCode::SERVICE_UNAVAILABLE,
                    "grant_not_ready",
                ));
            }
            let sequence = match s
                .sequence
                .fetch_update(AcqRel, Acquire, |n| n.checked_add(1))
            {
                Ok(n) => n,
                Err(_) => {
                    s.pending.fetch_sub(1, Release);
                    return Err(unavailable());
                }
            };
            credit.money -= money;
            credit.tokens -= tokens;
            grant.active.fetch_add(1, AcqRel);
            sequence
        };
        self.reservation = Some(Reservation {
            grant,
            model,
            money,
            tokens,
            output_cap: facts.output_cap,
            sequence,
            occurred: millis(),
        });
        if self.durable() {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let r = self.reservation.as_ref().ok_or_else(unavailable)?;
            let delivery = self.delivery(r, true)?.0;
            if s.queue
                .push(Completion {
                    delivery,
                    refund: None,
                    intent: true,
                    persisted: Some(tx),
                })
                .is_err()
            {
                s.healthy.store(false, Release);
                return Err(unavailable());
            }
            self.portal.worker.unpark();
            self.wait_persisted(rx).await?;
        }
        Ok(())
    }
    pub(crate) fn dispatched(&mut self) {
        self.dispatched = true;
    }
    pub(crate) fn invalidate_usage(&mut self) {
        self.complete = false;
    }
    pub(crate) fn observe(&mut self, record: &BillingRecord, complete: bool) -> Result<()> {
        let Some(r) = &self.reservation else {
            return Ok(());
        };
        let previous = [
            self.usage.input_tokens,
            self.usage.output_tokens,
            self.usage.cached_input_tokens,
            self.usage.cache_creation_input_tokens,
        ];
        let next = [
            record.input_tokens,
            record.output_tokens,
            record.cached_input_tokens,
            record.cache_creation_input_tokens,
        ];
        if previous
            .into_iter()
            .zip(next)
            .any(|(a, b)| matches!((a,b),(Some(a),Some(b))if b<a))
            || record
                .input_tokens
                .is_some_and(|n| n > r.model.max_input_tokens)
            || record.output_tokens.is_some_and(|n| n > r.output_cap)
        {
            self.complete = false;
            return Err(Error::Protocol(
                "provider exceeded or regressed funded usage".into(),
            ));
        }
        self.usage = record.clone();
        if complete && record.input_tokens.is_some() && record.output_tokens.is_some() {
            match r
                .model
                .compiled
                .as_ref()
                .ok_or_else(unavailable)?
                .cost(record)
            {
                Ok(Some(cost)) if cost <= r.money => self.complete = true,
                _ => {
                    self.complete = false;
                    return Err(Error::Protocol("invalid funded usage".into()));
                }
            }
        }
        Ok(())
    }
    fn delivery(&self, r: &Reservation, recovering: bool) -> Result<(Delivery, u128, u64)> {
        let cost = if self.complete && !recovering {
            r.model
                .compiled
                .as_ref()
                .and_then(|p| p.cost(&self.usage).ok().flatten())
        } else {
            None
        };
        let outcome = if recovering {
            "UNKNOWN"
        } else if !self.dispatched {
            "UNSENT"
        } else if cost.is_some() {
            "FINAL"
        } else {
            "UNKNOWN"
        };
        let refund = match outcome {
            "UNSENT" => (r.money, r.tokens),
            "FINAL" => (
                r.money - cost.unwrap_or(0),
                r.tokens
                    .saturating_sub(self.usage.total_tokens().unwrap_or(r.tokens)),
            ),
            _ => (0, 0),
        };
        let record = Record {
            event_id: funded_event_id(&self.portal.shared.boot, &r.grant.wire.grant_id, r.sequence),
            model: r.model.model.clone(),
            price_version: r.model.price_version.clone(),
            outcome: outcome.into(),
            occurred_at_ms: r.occurred,
            input_tokens: self.usage.input_tokens.map(|n| n.to_string()),
            output_tokens: self.usage.output_tokens.map(|n| n.to_string()),
            cached_tokens: self.usage.cached_input_tokens.map(|n| n.to_string()),
            cache_write_tokens: self
                .usage
                .cache_creation_input_tokens
                .map(|n| n.to_string()),
            charge_peta: if outcome == "FINAL" {
                cost.map(|n| n.to_string())
            } else {
                None
            },
            reserved_peta: r.money.to_string(),
            reserved_tokens: r.tokens.to_string(),
            supplier_id: self.supplier_id.clone(),
            upstream_model: self.upstream_model.clone(),
            upstream_request_id: self.upstream_request_id.clone(),
        };
        let batch = Batch {
            node_id: self.portal.shared.config.node_id.clone(),
            boot: self.portal.shared.boot.clone(),
            grant_id: r.grant.wire.grant_id.clone(),
            records: vec![record],
        };
        let id = batch.records[0].event_id.clone();
        let body = serde_json::to_value(batch).map_err(|_| unavailable())?;
        Ok((
            Delivery {
                id,
                path: "settle".into(),
                body,
            },
            refund.0,
            refund.1,
        ))
    }
    fn enqueue(&mut self, persisted: Option<tokio::sync::oneshot::Sender<()>>) {
        let Some(r) = self.reservation.take() else {
            return;
        };
        let Ok((delivery, money, tokens)) = self.delivery(&r, false) else {
            self.portal.shared.healthy.store(false, Release);
            return;
        };
        if self
            .portal
            .shared
            .queue
            .push(Completion {
                delivery,
                refund: Some((r.grant, money, tokens)),
                intent: false,
                persisted,
            })
            .is_err()
        {
            self.portal.shared.healthy.store(false, Release);
        }
        self.portal.worker.unpark();
    }
}
impl Drop for Ticket {
    fn drop(&mut self) {
        self.enqueue(None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn config_at_temp() -> (PortalConfig, PathBuf) {
        let directory =
            std::env::temp_dir().join(format!("restai-portal-{}", random_hex().unwrap()));
        std::fs::create_dir(&directory).unwrap();
        (
            PortalConfig {
                journal: directory.join("usage.jsonl"),
                ..PortalConfig::default()
            },
            directory,
        )
    }
    #[test]
    fn journal_replay_ack_and_compaction_preserve_unacknowledged_delivery() {
        let (config, directory) = config_at_temp();
        let (mut journal, queue) = Journal::open(&config).unwrap();
        assert!(queue.is_empty());
        let first = Delivery {
            id: "first".into(),
            path: "settle".into(),
            body: serde_json::json!({"event":"one","node_id":config.node_id}),
        };
        let second = Delivery {
            id: "second".into(),
            path: "returns".into(),
            body: serde_json::json!({"event":"two","node_id":config.node_id}),
        };
        for delivery in [first, second.clone()] {
            journal
                .append(&WalRecord::Pending { delivery }, config.max_journal_bytes)
                .unwrap();
        }
        journal
            .append(
                &WalRecord::Ack { id: "first".into() },
                config.max_journal_bytes,
            )
            .unwrap();
        journal.file.sync_all().unwrap();
        assert!(Journal::open(&config).is_err());
        drop(journal);
        let (mut journal, queue) = Journal::open(&config).unwrap();
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].delivery.id, "second");
        journal.rewrite(&config, &queue, &HashMap::new()).unwrap();
        drop(journal);
        let (mut journal, queue) = Journal::open(&config).unwrap();
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].delivery.body, second.body);
        journal
            .append(
                &WalRecord::Ack {
                    id: "second".into(),
                },
                config.max_journal_bytes,
            )
            .unwrap();
        journal.file.sync_all().unwrap();
        drop(journal);
        let (mut journal, queue) = Journal::open(&config).unwrap();
        assert!(queue.is_empty());
        journal.compact().unwrap();
        assert_eq!(journal.size, 0);
        drop(journal);
        std::fs::remove_dir_all(directory).unwrap();
    }
    #[test]
    fn journal_compaction_remains_writable_and_appends_without_stale_cursor_gaps() {
        // Cover both the original handle and the one reopened after rewrite.
        // Windows must grant truncation rights in both cases; all platforms
        // must seek back to EOF after set_len leaves a stale file cursor.
        for rewritten in [false, true] {
            let (config, directory) = config_at_temp();
            let (mut journal, _) = Journal::open(&config).unwrap();
            let first = Delivery {
                id: "before-compaction".into(),
                path: "settle".into(),
                body: serde_json::json!({"node_id":config.node_id,"padding":"x".repeat(1024)}),
            };
            journal
                .append(
                    &WalRecord::Pending {
                        delivery: first.clone(),
                    },
                    config.max_journal_bytes,
                )
                .unwrap();
            journal.file.sync_all().unwrap();
            if rewritten {
                let pending = VecDeque::from([Completion {
                    delivery: first.clone(),
                    refund: None,
                    intent: false,
                    persisted: None,
                }]);
                journal.rewrite(&config, &pending, &HashMap::new()).unwrap();
            }
            journal
                .append(&WalRecord::Ack { id: first.id }, config.max_journal_bytes)
                .unwrap();
            journal.file.sync_all().unwrap();
            assert!(journal.file.stream_position().unwrap() > 1024);
            journal.compact().unwrap();
            assert_eq!(journal.size, 0);
            assert_eq!(journal.file.metadata().unwrap().len(), 0);
            let next = Delivery {
                id: "after-compaction".into(),
                path: "returns".into(),
                body: serde_json::json!({"node_id":config.node_id}),
            };
            let record = WalRecord::Pending {
                delivery: next.clone(),
            };
            let mut expected = serde_json::to_vec(&record).unwrap();
            expected.push(b'\n');
            journal.append(&record, config.max_journal_bytes).unwrap();
            journal.file.sync_all().unwrap();
            assert_eq!(std::fs::read(&config.journal).unwrap(), expected);
            assert_eq!(journal.size, expected.len() as u64);
            drop(journal);
            let (journal, pending) = Journal::open(&config).unwrap();
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].delivery.id, next.id);
            assert_eq!(pending[0].delivery.body, next.body);
            drop(journal);
            std::fs::remove_dir_all(directory).unwrap();
        }
    }

    #[test]
    fn durable_intents_recover_unknown_and_terminal_supersedes_intent() {
        let (config, directory) = config_at_temp();
        let (mut journal, _) = Journal::open(&config).unwrap();
        let delivery = Delivery {
            id: "request-1".into(),
            path: "settle".into(),
            body: serde_json::json!({"node_id":config.node_id,"records":[{"outcome":"UNKNOWN"}]}),
        };
        journal
            .append(
                &WalRecord::Intent {
                    delivery: delivery.clone(),
                },
                config.max_journal_bytes,
            )
            .unwrap();
        journal.file.sync_all().unwrap();
        let intents = [(delivery.id.clone(), delivery.clone())]
            .into_iter()
            .collect();
        journal
            .rewrite(&config, &VecDeque::new(), &intents)
            .unwrap();
        drop(journal);
        let (mut journal, queue) = Journal::open(&config).unwrap();
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].delivery.body["records"][0]["outcome"], "UNKNOWN");
        let mut terminal = delivery;
        terminal.body["records"][0]["outcome"] = "FINAL".into();
        journal
            .append(
                &WalRecord::Pending { delivery: terminal },
                config.max_journal_bytes,
            )
            .unwrap();
        journal.file.sync_all().unwrap();
        drop(journal);
        let (journal, queue) = Journal::open(&config).unwrap();
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].delivery.body["records"][0]["outcome"], "FINAL");
        drop(journal);
        std::fs::remove_dir_all(directory).unwrap();
    }
    #[test]
    fn torn_journal_fails_closed_without_discarding_evidence() {
        let (config, directory) = config_at_temp();
        std::fs::write(&config.journal, b"{\"kind\":\"Pending\"").unwrap();
        assert!(Journal::open(&config).is_err());
        assert_eq!(
            std::fs::read(&config.journal).unwrap(),
            b"{\"kind\":\"Pending\""
        );
        std::fs::remove_dir_all(directory).unwrap();
    }
    #[test]
    fn sealed_completion_counter_cannot_admit_after_stop() {
        let pending = AtomicUsize::new(2);
        pending.fetch_or(ADMISSION_CLOSED, AcqRel);
        assert!(
            pending
                .fetch_update(AcqRel, Acquire, |n| (n & ADMISSION_CLOSED == 0)
                    .then_some(n + 1))
                .is_err()
        );
        pending.fetch_sub(2, Release);
        assert_eq!(pending.load(Acquire) & PENDING_MASK, 0);
        assert_ne!(pending.load(Acquire) & ADMISSION_CLOSED, 0);
    }
    #[test]
    fn funded_event_correlation_is_bound_to_the_grant() {
        let boot = "a".repeat(32);
        let first = funded_event_id(&boot, "00000000-0000-4000-8000-000000000001", 42);
        assert_eq!(
            first,
            format!("{boot}:00000000-0000-4000-8000-000000000001:42")
        );
        assert_ne!(
            first,
            funded_event_id(&boot, "00000000-0000-4000-8000-000000000002", 42)
        );
        assert!(first.len() < 160);
    }
    #[test]
    fn exact_grant_amount() {
        assert_eq!(
            parse_money("1.234567891234567").unwrap(),
            1_234_567_891_234_567
        );
        assert_eq!(decimal(1_234_567_891_234_567), "1.234567891234567");
        assert!(parse_money("NaN").is_err());
        assert!(parse_money("-1").is_err());
    }
    #[test]
    fn configuration_is_bounded_and_transport_is_trusted() {
        let mut c = PortalConfig::default();
        assert!(c.validate().is_ok());
        c.url = "http://example.org".into();
        assert!(c.validate().is_err());
        c.url = "https://example.org".into();
        assert!(c.validate().is_ok());
        c.max_pending = 0;
        assert!(c.validate().is_err());
    }
}
