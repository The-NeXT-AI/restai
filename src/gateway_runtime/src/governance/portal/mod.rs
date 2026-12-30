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
pub mod control;
mod delegation;
pub use config::{PortalConfig, StreamWindow};
use config::{decimal, parse_money};
mod extended;
mod funding;
mod image_evidence;
mod journal;
mod native_operations;
mod sales;

const BASE_PROFILES: &[&str] = &[
    "text-tokens-v1",
    "image-count-v1",
    "tts-characters-v1",
    "asr-duration-v1",
    "video-duration-v1",
    "image-pixels-v1",
    "modality-tokens-v1",
    "realtime-tokens-v1",
    "veo-duration-v1",
    "tts-characters-ws-v1",
    "asr-duration-ws-v1",
];
/// Machine-readable release contract for Portal CI. No configuration, credentials
/// or running catalog are needed. Only full protocol builds qualify for release.
pub fn release_contract() -> serde_json::Value {
    use crate::config::catalog_protocols::{CLIENTS, UPSTREAMS, compatible, websocket};
    let adapters: Vec<_> = UPSTREAMS
        .iter()
        .map(|p| {
            serde_json::json!({
                "protocol":p,
                "transport":if websocket(p) {"websocket"}else{"http"},
                "clients":CLIENTS.iter().filter(|c|compatible(c,p)).collect::<Vec<_>>()
            })
        })
        .collect();
    serde_json::json!({
        "catalog":2,"sales":1,"billing":3,"protocols":cfg!(all(feature="protocol-openai", feature="protocol-anthropic",feature="protocol-gemini",feature="protocol-typesafe",feature="protocol-cloudflare")),
        "profiles":([BASE_PROFILES,extended::PROFILES].concat()),
        "adapters":adapters
    })
}
mod metering;
pub(crate) use metering::operation_evidence;
mod multimodal;
use crate::kernel::billing::metering::{Measurement, Plan as MeteredPlan};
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    sales_providers: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sales_group: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    text_reservation: Option<funding::Bounds>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    metered_plan: Option<MeteredPlan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    metering_profile: Option<String>,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    unit: String,
    /// BYOK entries authorize the model but carry no price snapshot: the
    /// caller pays their own provider, so grants/settle never apply.
    #[serde(default)]
    byok: bool,
    #[serde(default)]
    price_version: String,
    /// Null for media plans which meter units instead of tokens.
    #[serde(default)]
    max_input_tokens: Option<u64>,
    #[serde(default)]
    max_output_tokens: Option<u64>,
    /// Absent on BYOK entries; required on every prepaid snapshot.
    #[serde(default)]
    pricing: Option<crate::kernel::Pricing>,
    // Multi-modal tier tables ride at the snapshot top level; compile folds
    // them into the pricing plan so the kernel stays the single rating engine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cache_writes: Option<Vec<crate::kernel::CacheWriteTier>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    context_tiers: Option<Vec<crate::kernel::ContextTier>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    media_tiers: Option<Vec<crate::kernel::MediaTier>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_units: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    minimum_units: Option<u64>,
    #[serde(skip)]
    compiled: Option<crate::billing::rating::Contract>,
    #[serde(skip)]
    media: bool,
    /// Per-request unit cap used as the units budget for media reservations.
    #[serde(skip)]
    media_budget_units: u64,
}
impl Model {
    fn portal_video_task(&self) -> bool {
        self.metering_profile.as_deref().is_some_and(|profile| {
            matches!(profile, "video-duration-v1" | "veo-duration-v1")
                || extended::video(profile).is_some()
        })
    }

    fn compile(&mut self) -> Result<()> {
        // BYOK models never enter grants/settle; no pricing or caps to compile.
        if self.byok {
            return Ok(());
        }
        if let Some(plan) = &self.metered_plan {
            self.compiled = Some(crate::billing::rating::Contract::portal(plan)?);
            if self.unit != "multi_meter"
                || self
                    .pricing
                    .as_ref()
                    .is_none_or(|p| p.currency != plan.currency)
            {
                return Err(unavailable());
            }
            metering::validate_profile(self)?;
            self.media = !matches!(
                self.metering_profile.as_deref(),
                Some(
                    "text-tokens-v1"
                        | "rerank-tokens-v1"
                        | "modality-tokens-v1"
                        | "realtime-tokens-v1"
                        | "jev-input-v1"
                        | "clairic-input-v1"
                        | "speech-tokens-ws-v1"
                )
            );
            // Asset-scoped lanes (e.g. two cache TTLs) each have a per-asset
            // maximum. Use the same total as the signed grant's meter budget.
            let budget = plan.budget()?;
            let token_cap = |direction: &str| {
                budget
                    .iter()
                    .filter(|b| b.unit == "token" && b.meter.contains(direction))
                    .try_fold(0u64, |sum, b| {
                        sum.checked_add(b.quantity.parse::<u64>().map_err(|_| unavailable())?)
                            .ok_or_else(unavailable)
                    })
            };
            self.max_input_tokens = Some(token_cap(".input.")?);
            self.max_output_tokens = Some(token_cap(".output.")?);
            self.media_budget_units = plan
                .components
                .first()
                .map(|c| c.maximum.parse())
                .transpose()
                .map_err(|_| unavailable())?
                .unwrap_or(0);
            return Ok(());
        }
        let Some(pricing) = self.pricing.as_mut() else {
            return Err(unavailable());
        };
        if pricing.cache_writes.is_none() {
            pricing.cache_writes = self.cache_writes.clone();
        }
        if pricing.context_tiers.is_none() {
            pricing.context_tiers = self.context_tiers.clone();
        }
        if pricing.media_tiers.is_none() {
            pricing.media_tiers = self.media_tiers.clone();
        }
        if pricing.max_units.is_none() {
            pricing.max_units = self.max_units;
        }
        if pricing.minimum_units.is_none() {
            pricing.minimum_units = self.minimum_units;
        }
        self.media = pricing.is_media();
        self.compiled = Some(pricing.compile()?);
        if self.media {
            self.media_budget_units = pricing.max_units.unwrap_or(0);
            return Ok(());
        }
        let (Some(max_input), Some(max_output)) = (self.max_input_tokens, self.max_output_tokens)
        else {
            return Err(unavailable());
        };
        if max_input == 0 || max_output == 0 || max_input.checked_add(max_output).is_none() {
            return Err(unavailable());
        }
        Ok(())
    }
}
#[derive(Deserialize)]
struct Binding {
    #[serde(default)]
    sales_revision: Option<u32>,
    #[serde(default)]
    sales_customer: Option<String>,
    #[serde(default)]
    delegation: Option<delegation::Policy>,
    key_id: String,
    tenant_id: String,
    account_id: String,
    currency: String,
    version: u64,
    routes: Vec<String>,
    models: Vec<Model>,
    valid_for_ms: u64,
    #[serde(default)]
    runtime_policy: control::IdentityPolicy,
}
struct Cached {
    binding: Option<Arc<Binding>>,
    weight: usize,
    expires: Instant,
}
#[derive(Clone, Deserialize)]
struct GrantWire {
    #[serde(default)]
    pool_size: Option<usize>,
    #[serde(default)]
    pool_finalize: bool,
    #[serde(default)]
    prefetched: Vec<String>,
    grant_id: String,
    account_id: String,
    key_id: String,
    money_peta: String,
    tokens: String,
    expires_at_ms: u64,
    models: Vec<Model>,
    #[serde(default)]
    meter_budget: Option<Vec<crate::kernel::billing::metering::Budget>>,
}
struct Credit {
    uses: usize,
    money: u128,
    tokens: u64,
}
struct Grant {
    free_slots: AtomicUsize,
    claimed: AtomicBool,
    idle_until: Option<Instant>,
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
    measurements: Option<Vec<Measurement>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    units: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cache_writes: Option<Vec<CacheWriteWire>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    channel_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    supplier_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    upstream_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    upstream_request_id: Option<String>,
}
/// Wire form of TTL-attributed cache writes; tokens stay exact decimal text.
#[derive(Clone, Serialize, Deserialize)]
struct CacheWriteWire {
    ttl_seconds: u64,
    tokens: String,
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
type CatalogApplier = Arc<dyn Fn(&Arc<crate::config::Catalog>) + Send + Sync>;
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
    /// Last validated provider catalog pulled from the portal; hosts merge it
    /// into fresh TOML generations (boot, reload and catalog-change swaps).
    last_catalog: std::sync::RwLock<Option<Arc<crate::config::Catalog>>>,
    /// Host hook invoked after every successful catalog fetch.
    catalog_applier: Mutex<Option<CatalogApplier>>,
    governor: Arc<control::Governor>,
    control_status: Mutex<control::ControlStatus>,
}
pub struct Portal {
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
        .header("x-restai-sales", "1")
        .bearer_auth(&s.token)
        .send()
        .await
        .map_err(|_| unavailable())?;
    if !response.status().is_success() {
        return Err(match response.status().as_u16() {
            401 => policy(http::StatusCode::UNAUTHORIZED, "invalid_credentials"),
            402 => policy(http::StatusCode::PAYMENT_REQUIRED, "insufficient_balance"),
            403 => denied(),
            404 => policy(http::StatusCode::NOT_FOUND, "resource_not_found"),
            400 => policy(http::StatusCode::BAD_REQUEST, "portal_contract_rejected"),
            409 | 422 => policy(http::StatusCode::CONFLICT, "portal_contract_rejected"),
            429 => policy(http::StatusCode::TOO_MANY_REQUESTS, "spend_budget_exceeded"),
            _ => unavailable(),
        });
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| unavailable())? {
        // Large model sets may exceed 1 MiB. Keep control acknowledgements small.
        let limit = if matches!(path, "resolve" | "grants") || path.starts_with("catalog") {
            8 * 1024 * 1024
        } else {
            1024 * 1024
        };
        if bytes.len().saturating_add(chunk.len()) > limit {
            return Err(unavailable());
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| unavailable())
}
fn cache_digest(fingerprint: &hmac::Key, raw: &str, client_ip: Option<&str>) -> [u8; 32] {
    let mut identity = raw.as_bytes().to_vec();
    identity.push(0);
    if let Some(ip) = client_ip {
        identity.extend_from_slice(ip.as_bytes());
    }
    let tag = hmac::sign(fingerprint, &identity);
    let mut digest = [0u8; 32];
    digest.copy_from_slice(tag.as_ref());
    digest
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
        let boot = random_hex()?;
        let shared = Arc::new(Shared {
            config: config.clone(),
            token,
            boot: boot.clone(),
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
            last_catalog: std::sync::RwLock::new(None),
            catalog_applier: Mutex::new(None),
            governor: Arc::new(Default::default()),
            control_status: Mutex::new(control::ControlStatus {
                schema_version: 1,
                sequence: 0,
                node_id: config.node_id.clone(),
                boot,
                environment: config.environment.clone(),
                node_group: config.node_group.clone(),
                desired_version: None,
                applied_version: None,
                desired_revision: 0,
                applied_revision: 0,
                state: "pending".into(),
                error_code: None,
                last_sync_ms: 0,
                last_applied_ms: 0,
                capabilities: vec![
                    "billing-v3".into(),
                    "metering-typed-budget-v1".into(),
                    "metering-rerank-search-v1".into(),
                    "metering-rerank-tokens-v1".into(),
                    "metering-text-tokens-v1".into(),
                    "metering-image-count-v1".into(),
                    "metering-tts-characters-v1".into(),
                    "metering-asr-duration-v1".into(),
                    "metering-video-duration-v1".into(),
                    "metering-image-pixels-v1".into(),
                    "metering-modality-tokens-v1".into(),
                    "metering-realtime-tokens-v1".into(),
                    "metering-veo-duration-v1".into(),
                    "metering-tts-characters-ws-v1".into(),
                    "metering-asr-duration-ws-v1".into(),
                    "metering-jev-input-v1".into(),
                    "metering-clairic-input-v1".into(),
                    "metering-speech-tokens-ws-v1".into(),
                    "metering-video-mixed-v1".into(),
                    "metering-video-total-v1".into(),
                    "metering-video-reference-v1".into(),
                    "metering-video-tokens-v1".into(),
                    "delegation-v1".into(),
                    "runtime_limits".into(),
                    "provider_quotas".into(),
                    "model_capabilities".into(),
                    "supplier_binding".into(),
                    "channel_drain".into(),
                    "credential_versions".into(),
                    "control_status".into(),
                ],
                credential_versions: HashMap::new(),
            }),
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
    /// Last catalog the portal pushed; hosts merge it into fresh TOML loads.
    pub fn last_catalog(&self) -> Option<Arc<crate::config::Catalog>> {
        self.shared
            .last_catalog
            .read()
            .ok()
            .and_then(|guard| guard.clone())
    }
    /// Installs the host hook fired after every successful catalog fetch.
    /// The initial fetch races hook installation; hosts re-apply the stored
    /// catalog when wiring the hook.
    pub fn set_catalog_applier(&self, apply: CatalogApplier) {
        if let Ok(mut slot) = self.shared.catalog_applier.lock() {
            *slot = Some(apply);
        }
        self.worker.unpark();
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
        client_protocol: &str,
        path: &str,
        peer: Option<std::net::SocketAddr>,
    ) -> Result<Ticket> {
        self.authenticate_binding(headers, Some(client_protocol), Some(path), peer)
            .await
    }
    pub(crate) async fn authenticate_catalog(
        self: &Arc<Self>,
        headers: &http::HeaderMap,
        peer: Option<std::net::SocketAddr>,
    ) -> Result<Ticket> {
        // The models catalog is protocol-agnostic: Bearer only.
        self.authenticate_binding(headers, None, None, peer).await
    }
    async fn authenticate_binding(
        self: &Arc<Self>,
        headers: &http::HeaderMap,
        client_protocol: Option<&str>,
        path: Option<&str>,
        peer: Option<std::net::SocketAddr>,
    ) -> Result<Ticket> {
        if !self.shared.healthy.load(Acquire) || self.shared.stop.load(Acquire) {
            return Err(unavailable());
        }
        // Credential presentation follows the entry's protocol dialect;
        // Authorization: Bearer everywhere, native headers per protocol.
        let raw = crate::access::client_credential(headers, client_protocol.unwrap_or(""))
            .filter(|s| s.len() >= 16 && s.len() <= 256)
            .ok_or_else(|| policy(http::StatusCode::UNAUTHORIZED, "invalid_credentials"))?;
        // IP-dependent permissions must never reuse another peer's cached resolve.
        // Only transport/host metadata is trusted; forwarded headers are deliberately ignored.
        let client_ip = peer.map(|p| p.ip().to_string());
        let digest = cache_digest(&self.shared.fingerprint, raw, client_ip.as_deref());
        let shard = digest[0] as usize % 16;
        let cached = || {
            if raw.starts_with("rd_") || raw.starts_with("rds_") {
                return None;
            }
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
                let mut epoch = self.shared.cache_epoch.load(Acquire);
                let mut verified_from = Instant::now();
                let mut lookup = serde_json::json!({"key":raw});
                if let Some(ip) = &client_ip {
                    lookup["client_ip"] = serde_json::json!(ip);
                }
                // Negotiate scope fields via control snapshots. Legacy portals retain their strict resolve schema.
                if self.last_catalog().is_some_and(|c| c.control.is_some())
                    || self.shared.config.environment != "default"
                    || self.shared.config.node_group != "default"
                {
                    lookup["node_id"] = serde_json::json!(self.shared.config.node_id);
                    lookup["environment"] = serde_json::json!(self.shared.config.environment);
                    lookup["node_group"] = serde_json::json!(self.shared.config.node_group);
                }
                lookup["billing_schema"] = serde_json::json!(3);
                lookup["delegation_schema"] = serde_json::json!(1);
                lookup["node_id"] = serde_json::json!(self.shared.config.node_id);
                lookup["boot"] = serde_json::json!(self.shared.boot);
                lookup["metering_profiles"] = serde_json::json!(BASE_PROFILES);
                let previous_profiles = lookup["metering_profiles"].clone();
                lookup["metering_profiles"]
                    .as_array_mut()
                    .ok_or_else(unavailable)?
                    .extend(extended::PROFILES.iter().map(|p| serde_json::json!(p)));
                let mut value = request(&self.client, &self.shared, "resolve", Some(&lookup)).await;
                // The previous v3 Portal supports JEV, Clairic, speech and video. Retry
                // resolution with that set before dropping to the original base profiles.
                // No grant or inference has been dispatched during negotiation.
                if matches!(&value, Err(Error::Policy{status,..}) if *status==http::StatusCode::BAD_REQUEST)
                {
                    lookup["metering_profiles"]
                        .as_array_mut()
                        .ok_or_else(unavailable)?
                        .retain(|p| {
                            !matches!(
                                p.as_str(),
                                Some(
                                    "moderation-request-v1"
                                        | "rerank-tokens-v1"
                                        | "rerank-search-v1"
                                )
                            )
                        });
                    value = request(&self.client, &self.shared, "resolve", Some(&lookup)).await;
                }
                // Older v3 servers accept only the base set. Keep delegation on this retry.
                if matches!(&value, Err(Error::Policy{status,..}) if *status==http::StatusCode::BAD_REQUEST)
                {
                    lookup["metering_profiles"] = previous_profiles;
                    value = request(&self.client, &self.shared, "resolve", Some(&lookup)).await;
                }
                if matches!(&value, Err(Error::Policy{status,..}) if *status==http::StatusCode::BAD_REQUEST)
                {
                    lookup
                        .as_object_mut()
                        .ok_or_else(unavailable)?
                        .remove("delegation_schema");
                    lookup
                        .as_object_mut()
                        .ok_or_else(unavailable)?
                        .remove("boot");
                    if self.last_catalog().is_none_or(|c| c.control.is_none())
                        && self.shared.config.environment == "default"
                        && self.shared.config.node_group == "default"
                    {
                        lookup
                            .as_object_mut()
                            .ok_or_else(unavailable)?
                            .remove("node_id");
                    }
                    value = request(&self.client, &self.shared, "resolve", Some(&lookup)).await;
                }
                if matches!(&value, Err(Error::Policy{status,..}) if *status==http::StatusCode::BAD_REQUEST)
                {
                    lookup
                        .as_object_mut()
                        .ok_or_else(unavailable)?
                        .remove("metering_profiles");
                    value = request(&self.client, &self.shared, "resolve", Some(&lookup)).await;
                }
                if matches!(&value, Err(Error::Policy{status,..}) if *status==http::StatusCode::BAD_REQUEST)
                {
                    lookup
                        .as_object_mut()
                        .ok_or_else(unavailable)?
                        .remove("billing_schema");
                    value = request(&self.client, &self.shared, "resolve", Some(&lookup)).await;
                }
                // A change notification can race the initial read. Refresh a root
                // credential once before issuing any permit, grant or upstream
                // request. Never replay delegated proofs or cache a stale result.
                let current_epoch = self.shared.cache_epoch.load(Acquire);
                if current_epoch != epoch && raw.starts_with("rk_") && value.is_ok() {
                    epoch = current_epoch;
                    verified_from = Instant::now();
                    value = request(&self.client, &self.shared, "resolve", Some(&lookup)).await;
                }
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
                    || b.models.len() > 4096
                    || b.routes.len() > 256
                    || b.version == 0
                {
                    return Err(unavailable());
                }
                for p in [&b.runtime_policy.key, &b.runtime_policy.tenant]
                    .into_iter()
                    .flatten()
                {
                    p.limits.validate()?;
                    if p.revision == 0 {
                        return Err(unavailable());
                    }
                }
                for model in &mut b.models {
                    if let Some(profile) = &model.metering_profile
                        && extended::PROFILES.contains(&profile.as_str())
                        && lookup["metering_profiles"]
                            .as_array()
                            .is_none_or(|a| !a.iter().any(|p| p == profile))
                    {
                        return Err(unavailable());
                    }
                    model.compile()?;
                    if !model.byok
                        && model
                            .pricing
                            .as_ref()
                            .is_none_or(|p| p.currency != b.currency)
                    {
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
                // Subscription entitlements and their prices may change between
                // requests even when the published sales revision stays the same.
                if b.sales_revision.is_none() && weight <= byte_limit {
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
        // An empty route allowlist is unrestricted: the binding may call every route.
        if path.is_some_and(|path| {
            !binding.routes.is_empty() && !binding.routes.iter().any(|r| r == path)
        }) {
            return Err(denied());
        }
        let runtime_scopes = control::runtime_scopes(&binding);
        let identity_permit = if path.is_some() && !runtime_scopes.is_empty() {
            Some(Arc::new(Mutex::new(self.shared.governor.acquire(
                runtime_scopes.clone(),
                true,
                false,
                true,
                0,
                self.shared.config.cache_capacity,
            )?)))
        } else {
            None
        };
        let admission = if binding.delegation.is_some() && path.is_some() {
            Some(
                self.admission(
                    raw,
                    path.ok_or_else(denied)?,
                    client_protocol.ok_or_else(denied)?,
                    client_ip.as_deref(),
                )
                .await?,
            )
        } else {
            None
        };
        Ok(Ticket {
            sales: None,
            sales_stop: binding.sales_revision.map(|_| {
                admission
                    .as_ref()
                    .map(|a| a.stop.clone())
                    .unwrap_or_default()
            }),
            verified_input: None,
            window: None,
            admission,
            runtime_scopes,
            identity_permit,
            runtime_channel: None,
            runtime_permit: None,
            runtime_bounds: None,
            task_delivery: None,
            task_id: None,
            measurements: None,
            portal: self.clone(),
            binding,
            authorization: raw.to_string(),
            client_ip,
            reservation: None,
            usage: BillingRecord::default(),
            charge_peta: None,
            invalidated: false,
            dispatched: false,
            supplier_id: None,
            upstream_model: None,
            upstream_request_id: None,
        })
    }
    #[allow(clippy::too_many_arguments)]
    async fn grant(
        self: &Arc<Self>,
        binding: &Binding,
        raw: &str,
        minimum: u128,
        tokens: u64,
        quoted: &Model,
        bounds: Option<&funding::Bounds>,
        admission: Option<&delegation::Admission>,
        sales: Option<&sales::Lease>,
    ) -> Result<Arc<Grant>> {
        let metered = quoted.metered_plan.is_some();
        let single = metered || admission.is_some() || bounds.is_some() || sales.is_some();
        let pool = if metered
            && quoted.metering_profile.as_deref() == Some("text-tokens-v1")
            && bounds.is_none()
            && admission.is_none()
            && sales.is_none()
            && minimum > 0
            && tokens > 0
        {
            self.shared.config.v3_pool_size
        } else {
            1
        };
        let batch = if metered
            && pool == 1
            && sales.is_none()
            && admission.is_none()
            && !quoted.portal_video_task()
            && bounds.is_none_or(|b| b.step.is_none())
        {
            self.shared.config.v3_grant_batch
        } else {
            1
        };
        let request_key = if let Some(lease) = sales {
            format!("sales:{}", lease.id)
        } else if let Some(a) = admission {
            format!("admission:{}", a.id)
        } else if let Some(b) = bounds {
            format!(
                "text:{}:{}:{}:{}:{}:{:?}",
                binding.key_id, quoted.model, quoted.price_version, b.input, b.output, b.step
            )
        } else if metered {
            format!(
                "{}:{}:{}",
                binding.key_id, quoted.model, quoted.price_version
            )
        } else {
            binding.key_id.clone()
        };
        let find = || {
            self.shared.grants.lock().ok().and_then(|g| {
                g.get(&binding.key_id).and_then(|list| {
                    list.iter()
                        .find(|g| {
                            g.wire.account_id == binding.account_id
                                && !g.claimed.load(Acquire)
                                && (if single {
                                    ((pool > 1 && g.wire.pool_size.is_some())
                                        || (batch > 1 && g.wire.pool_size.is_none()))
                                        && g.wire.models.len() == 1
                                        && g.wire.models.first().is_some_and(|m| {
                                            m.model == quoted.model
                                                && m.price_version == quoted.price_version
                                                && m.metered_plan == quoted.metered_plan
                                                && m.metering_profile == quoted.metering_profile
                                                && m.text_reservation.as_ref() == bounds
                                        })
                                } else {
                                    g.wire.meter_budget.is_none()
                                        && g.wire.models.iter().any(|m| {
                                            m.model == quoted.model && m.text_reservation.is_none()
                                        })
                                })
                                && g.wire.expires_at_ms > millis()
                                && !g.returning.load(Acquire)
                                && !g.retire.load(Acquire)
                                && g.credit
                                    .lock()
                                    .is_ok_and(|c| c.money >= minimum && c.tokens >= tokens)
                                && (!single
                                    || if g.wire.pool_size.is_some() {
                                        // Claim while the grant map is locked. Refunds never mint new slots.
                                        g.free_slots
                                            .fetch_update(AcqRel, Acquire, |n| n.checked_sub(1))
                                            .is_ok()
                                    } else {
                                        !g.claimed.swap(true, AcqRel)
                                    })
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
                if !single {
                    for grant in list {
                        if grant.wire.meter_budget.is_none() && !grant.claimed.load(Acquire) {
                            grant.retire.store(true, Release);
                        }
                    }
                }
                if !single
                    && list
                        .iter()
                        .filter(|g| g.wire.meter_budget.is_none() && !g.claimed.load(Acquire))
                        .count()
                        >= 16
                {
                    return Err(unavailable());
                }
            }
        }
        let amount = if single {
            minimum
        } else {
            parse_money(&self.shared.config.grant_amount)?.max(minimum)
        };
        let mut body = {
            let mut requests = self
                .shared
                .grant_requests
                .lock()
                .map_err(|_| unavailable())?;
            if requests.len() >= self.shared.config.cache_capacity
                && !requests.contains_key(&request_key)
            {
                return Err(unavailable());
            }
            if let Some(prior) = requests.get(&request_key) {
                prior.clone()
            } else {
                let mut template = serde_json::json!({
                    "node_id":self.shared.config.node_id,
                    "boot":self.shared.boot,
                    "request_id":uuid()?,
                    "amount":decimal(amount),
                    "tokens":(if single {tokens} else {self.shared.config.grant_tokens.max(tokens)}).to_string(),
                    "minimum_amount":decimal(minimum),
                    "minimum_tokens":tokens.to_string(),
                    "event_id_format":"grant-v1"
                });
                if pool > 1 {
                    template["pool_size"] = serde_json::json!(pool);
                    if self.shared.config.v3_pool_finalize {
                        template["pool_finalize"] = serde_json::json!(true);
                    }
                }
                let n = batch.min(
                    self.shared
                        .config
                        .max_grants
                        .saturating_sub(self.shared.grant_slots.load(Acquire)),
                );
                if n > 1 {
                    template["prefetch_ids"] =
                        serde_json::json!((1..n).map(|_| uuid()).collect::<Result<Vec<_>>>()?);
                }
                requests.insert(request_key.clone(), template.clone());
                template
            }
        };
        let requested = 1 + body["prefetch_ids"].as_array().map_or(0, Vec::len);
        self.shared
            .grant_slots
            .fetch_update(AcqRel, Acquire, |n| {
                n.checked_add(requested)
                    .filter(|v| *v <= self.shared.config.max_grants)
            })
            .map_err(|_| unavailable())?;
        let mut slot = GrantSlot {
            count: requested,
            shared: self.shared.clone(),
            keep: false,
            weight: 0,
        };
        body.as_object_mut()
            .ok_or_else(unavailable)?
            .insert("key".into(), serde_json::Value::String(raw.into()));
        if let Some(lease) = sales {
            body["sales_lease"] = serde_json::json!(lease.id);
            body["request_model"] =
                serde_json::json!({"model":quoted.model,"price_version":quoted.price_version});
        }
        if let Some(a) = admission {
            body["admission_id"] = serde_json::json!(a.id);
            body["request_model"] =
                serde_json::json!({"model":quoted.model,"price_version":quoted.price_version});
        }
        if metered {
            body["metered_model"] =
                serde_json::json!({"model":quoted.model,"price_version":quoted.price_version});
        }
        if let Some(b) = bounds {
            body["text_reservation"] = serde_json::json!(b);
        }
        let value = match request(&self.client, &self.shared, "grants", Some(&body)).await {
            Ok(value) => value,
            Err(e) => {
                // Keep the identical request and batch IDs for an ambiguous response.
                if matches!(&e,Error::Policy{status,..} if status.is_client_error()) {
                    self.shared
                        .grant_requests
                        .lock()
                        .map_err(|_| unavailable())?
                        .remove(&request_key);
                }
                return Err(e);
            }
        };
        let mut wire: GrantWire =
            serde_json::from_value(value.clone()).map_err(|_| unavailable())?;
        let mut ids = std::mem::take(&mut wire.prefetched);
        ids.insert(0, wire.grant_id.clone());
        if ids.len() > requested
            || ids.iter().collect::<HashSet<_>>().len() != ids.len()
            || ids.iter().any(|id| id.is_empty() || id.contains(':'))
        {
            return Err(unavailable());
        }
        self.shared
            .grant_slots
            .fetch_sub(requested - ids.len(), Release);
        slot.count = ids.len();
        let weight = serde_json::to_vec(&value)
            .map_err(|_| unavailable())?
            .len()
            .saturating_mul(2)
            .saturating_add(512);
        self.shared
            .grant_bytes
            .fetch_update(AcqRel, Acquire, |n| {
                n.checked_add(weight.saturating_mul(slot.count))
                    .filter(|v| *v <= self.shared.config.grant_max_bytes)
            })
            .map_err(|_| {
                self.shared.healthy.store(false, Release);
                unavailable()
            })?;
        slot.weight = weight * slot.count;
        self.shared
            .grant_requests
            .lock()
            .map_err(|_| unavailable())?
            .remove(&request_key);
        let size = wire.pool_size.unwrap_or(1);
        if (wire.pool_finalize
            && (!self.shared.config.v3_pool_finalize || wire.pool_size.is_none()))
            || size == 0
            || size > pool
            || (wire.pool_size.is_some() && (pool == 1 || ids.len() != 1))
        {
            return Err(unavailable());
        }
        if wire.account_id != binding.account_id
            || wire.key_id != binding.key_id
            || wire.models.len() > 4096
        {
            return Err(unavailable());
        }
        for m in &mut wire.models {
            m.compile()?;
            if m.pricing
                .as_ref()
                .is_none_or(|p| p.currency != binding.currency)
            {
                return Err(unavailable());
            }
        }
        if bounds.is_some()
            && (wire.models.len() != 1
                || wire.models[0].text_reservation.as_ref() != bounds
                || wire.money_peta != minimum.to_string()
                || wire.tokens != tokens.to_string())
        {
            return Err(unavailable());
        }
        if metered
            && (wire.models.len() != 1
                || wire.models[0].model != quoted.model
                || wire.models[0].price_version != quoted.price_version
                || wire.models[0].metering_profile != quoted.metering_profile
                || wire.models[0].metered_plan != quoted.metered_plan
                || wire.models[0].kind != quoted.kind
                || wire.models[0].metered_plan.as_ref().is_none_or(|p| {
                    p.budget().ok() != wire.meter_budget
                        || (bounds.is_none()
                            && (p
                                .upper_bound()
                                .ok()
                                .and_then(|n| n.checked_mul(size as u128))
                                .map(|n| n.to_string())
                                .as_deref()
                                != Some(wire.money_peta.as_str())
                                || p.token_bound()
                                    .ok()
                                    .and_then(|n| n.checked_mul(size as u64))
                                    .map(|n| n.to_string())
                                    .as_deref()
                                    != Some(wire.tokens.as_str())))
                }))
        {
            return Err(unavailable());
        }
        let money = wire.money_peta.parse().map_err(|_| unavailable())?;
        let tokens = wire.tokens.parse().map_err(|_| unavailable())?;
        let mut grants = self.shared.grants.lock().map_err(|_| unavailable())?;
        let list = grants.entry(binding.key_id.clone()).or_default();
        let offset = list.len();
        for (i, id) in ids.into_iter().enumerate() {
            wire.grant_id = id;
            list.push(Arc::new(Grant {
                free_slots: AtomicUsize::new(size - 1),
                claimed: AtomicBool::new(i == 0 && single && wire.pool_size.is_none()),
                // Bound speculative and partially used credit. Active reservations delay returns.
                idle_until: (i > 0 || wire.pool_size.is_some())
                    .then(|| Instant::now() + Duration::from_secs(5)),
                wire: wire.clone(),
                weight,
                credit: Mutex::new(Credit {
                    money,
                    tokens,
                    uses: 0,
                }),
                active: AtomicUsize::new(0),
                returning: AtomicBool::new(false),
                retire: AtomicBool::new(false),
            }));
        }
        slot.keep = true;
        Ok(list[offset].clone())
    }
}
struct GrantSlot {
    count: usize,
    shared: Arc<Shared>,
    keep: bool,
    weight: usize,
}
impl Drop for GrantSlot {
    fn drop(&mut self) {
        if !self.keep {
            self.shared.grant_slots.fetch_sub(self.count, Release);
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
    credit_id: Option<String>,
    grant: Arc<Grant>,
    model: Model,
    money: u128,
    tokens: u64,
    output_cap: u64,
    sequence: u64,
    occurred: u64,
}
pub(crate) struct Ticket {
    sales: Option<sales::Lease>,
    sales_stop: Option<tokio_util::sync::CancellationToken>,
    verified_input: Option<u64>,
    window: Option<StreamWindow>,
    admission: Option<Arc<delegation::Admission>>,
    runtime_scopes: Vec<control::Scope>,
    identity_permit: Option<Arc<Mutex<control::Permit>>>,
    runtime_channel: Option<Arc<control::Channel>>,
    runtime_permit: Option<control::Permit>,
    runtime_bounds: Option<(Option<u64>, u64)>,
    portal: Arc<Portal>,
    binding: Arc<Binding>,
    authorization: String,
    client_ip: Option<String>,
    reservation: Option<Reservation>,
    usage: BillingRecord,
    measurements: Option<Vec<Measurement>>,
    task_delivery: Option<Delivery>,
    task_id: Option<String>,
    charge_peta: Option<u128>,
    invalidated: bool,
    dispatched: bool,
    supplier_id: Option<String>,
    upstream_model: Option<String>,
    upstream_request_id: Option<String>,
}
impl Ticket {
    pub(crate) fn delegation_stop(&self) -> Option<tokio_util::sync::CancellationToken> {
        self.admission
            .as_ref()
            .map(|a| a.stop.clone())
            .or_else(|| self.sales_stop.clone())
    }
    pub(crate) fn durable(&self) -> bool {
        self.portal.shared.config.durable_request
            || self.admission.is_some()
            || self.sales_stop.is_some()
            || self.windowed()
    }
    pub(crate) fn bind_supplier(&mut self, url: &str, model: &str) {
        self.supplier_id = self
            .runtime_channel
            .as_ref()
            .and_then(|c| c.supplier_id.clone())
            .or_else(|| self.portal.shared.config.supplier_routes.get(url).cloned());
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
        // Empty allowlists are unrestricted (portal-resolved bindings only).
        self.binding.routes.is_empty() || self.binding.routes.iter().any(|r| r == path)
    }
    pub(crate) fn allows_model(&self, model: &str) -> bool {
        self.binding.models.iter().any(|m| m.model == model)
    }
    pub(crate) fn allows_channel(&self, model: &str, byok: bool) -> bool {
        self.allows_model(model) && self.model_byok(model) == byok
    }
    /// Whether the resolved model is BYOK-flagged: such channels must skip
    /// prepaid admission entirely and pair only with BYOK deployments.
    pub(crate) fn model_byok(&self, model: &str) -> bool {
        self.binding
            .models
            .iter()
            .any(|m| m.model == model && m.byok)
    }
    pub(crate) fn metered(&self) -> bool {
        self.reservation.is_some()
    }
    pub(crate) fn usage(&self) -> &BillingRecord {
        &self.usage
    }
    pub(crate) fn usage_complete(&self) -> bool {
        self.charge_peta.is_some()
    }
    pub(crate) fn new_attempt(&self) -> Self {
        Self {
            admission: self.admission.clone(),
            sales: None,
            sales_stop: self.sales_stop.clone(),
            verified_input: None,
            window: None,
            runtime_scopes: self.runtime_scopes.clone(),
            identity_permit: self.identity_permit.clone(),
            runtime_channel: self.runtime_channel.clone(),
            runtime_permit: None,
            runtime_bounds: None,
            portal: self.portal.clone(),
            binding: self.binding.clone(),
            authorization: self.authorization.clone(),
            client_ip: self.client_ip.clone(),
            task_delivery: None,
            task_id: None,
            measurements: None,
            reservation: None,
            usage: BillingRecord::default(),
            charge_peta: None,
            invalidated: false,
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
        _client: &str,
        stream: bool,
    ) -> Result<()> {
        if self.reservation.is_some() {
            return Err(unavailable());
        }
        let name = metering.unwrap_or(effective);
        if !self.allows_model(name) {
            return Err(denied());
        }
        // This method is platform-funded admission only. The shared engine
        // authorizes BYOK separately; reaching this with a BYOK grant must fail
        // closed rather than silently funding a static channel for free.
        if self.model_byok(name) {
            return Err(denied());
        }
        let facts = crate::access::inspect_chain(chain, |v| {
            metering::inspect_request(
                self.binding.models.iter().find(|m| m.model == name),
                adapter,
                v,
                stream,
                effective,
            )
        })?;
        if !facts.model_matches {
            return Err(policy(
                http::StatusCode::BAD_REQUEST,
                "unsupported_funded_request",
            ));
        }
        if let Some(model) = self.binding.models.iter().find(|m| m.model == name)
            && model.metered_plan.is_some()
        {
            match model.metering_profile.as_deref() {
                Some("text-tokens-v1") => {}
                Some("modality-tokens-v1") if matches!(adapter.name(), "openai" | "gemini") => {}
                _ => return Err(denied()),
            }
        }
        self.reserve_model(name, false, facts.output_cap).await
    }
    async fn reserve_model(
        &mut self,
        name: &str,
        media: bool,
        requested_cap: Option<u64>,
    ) -> Result<()> {
        if self.dispatched || self.reservation.is_some() || !self.allows_channel(name, false) {
            return Err(denied());
        }
        // One financial attempt per central permit. Do not retry/fail over a
        // delegated dispatch or silently create a second task under one grant.
        if self
            .admission
            .as_ref()
            .is_some_and(|a| a.used.swap(true, AcqRel))
        {
            return Err(policy(
                http::StatusCode::CONFLICT,
                "delegation_single_attempt",
            ));
        }
        let quoted = self
            .binding
            .models
            .iter()
            .find(|m| m.model == name)
            .ok_or_else(denied)?;
        let bounds = if media {
            None
        } else {
            self.text_bounds(quoted, requested_cap)?
        };
        let (initial, tokens, _) = match &bounds {
            Some(b) => b.initial(quoted)?,
            None => quoted.reservation_bound(media, requested_cap)?,
        };
        let credit_id = if bounds.as_ref().is_some_and(|b| b.step.is_some()) {
            Some(random_hex()?)
        } else {
            None
        };
        self.sales_permit(name, Some(tokens)).await?;
        let quoted = self
            .binding
            .models
            .iter()
            .find(|m| m.model == name)
            .ok_or_else(denied)?;
        let grant = self
            .portal
            .grant(
                &self.binding,
                &self.authorization,
                initial,
                tokens,
                quoted,
                bounds.as_ref(),
                self.admission.as_deref(),
                self.sales.as_ref(),
            )
            .await?;
        let model = grant
            .wire
            .models
            .iter()
            .find(|m| m.model == name)
            .cloned()
            .ok_or_else(denied)?;
        if quoted.metered_plan.is_some() != model.metered_plan.is_some() {
            return Err(unavailable());
        }
        if bounds != model.text_reservation {
            return Err(unavailable());
        }
        let (money, tokens, output_cap) = match &bounds {
            Some(b) => b.initial(&model)?,
            None => model.reservation_bound(media, requested_cap)?,
        };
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
            if let Some(size) = grant.wire.pool_size {
                credit.uses += 1;
                if credit.uses == size {
                    grant.retire.store(true, Release);
                }
            } else if model.metered_plan.is_some()
                || self.admission.is_some()
                || bounds.is_some()
                || self.sales.is_some()
            {
                grant.retire.store(true, Release);
            }
            credit.money -= money;
            credit.tokens -= tokens;
            grant.active.fetch_add(1, AcqRel);
            sequence
        };
        let video_task = model.portal_video_task();
        self.reservation = Some(Reservation {
            credit_id,
            grant,
            model,
            money,
            tokens,
            output_cap,
            sequence,
            occurred: millis(),
        });
        // tasks/prepare writes the sole UNKNOWN intent transactionally. A second
        // generic intent could be replayed before the task exists after a crash.
        if self.durable() && !video_task {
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
        self.invalidated = true;
        self.charge_peta = None;
    }
    /// The accepted grant owns the only sales contract for this attempt.
    /// Delivery and retries reuse the resulting amount without rating again.
    fn finalize_evidence(&mut self, values: Option<Vec<Measurement>>) -> Result<()> {
        if self.invalidated {
            return Err(denied());
        }
        if self.charge_peta.is_some() {
            if self.measurements == values {
                return Ok(());
            }
            self.invalidate_usage();
            return Err(Error::Protocol("conflicting terminal measurements".into()));
        }
        let Some(r) = &self.reservation else {
            return Ok(());
        };
        self.measurements = values;
        let price = r.model.compiled.as_ref().ok_or_else(unavailable)?;
        match price.settle(&self.usage, self.measurements.as_deref(), r.money) {
            Ok(Some(charge)) => {
                self.charge_peta = Some(charge.peta);
                Ok(())
            }
            _ => {
                self.invalidated = true;
                if r.model.metered_plan.is_some() {
                    Ok(())
                } else {
                    Err(Error::Protocol("invalid funded usage".into()))
                }
            }
        }
    }
    pub(crate) fn observe(&mut self, record: &BillingRecord, complete: bool) -> Result<()> {
        let result = self.observe_inner(record, complete);
        if result.is_err() {
            self.invalidate_usage();
        }
        result
    }
    fn observe_inner(&mut self, record: &BillingRecord, complete: bool) -> Result<()> {
        if let Some((input, output)) = self.runtime_bounds
            && (input.is_some_and(|bound| record.input_tokens.is_some_and(|v| v > bound))
                || record.output_tokens.is_some_and(|v| v > output))
        {
            return Err(Error::Protocol(
                "provider violated runtime token bounds".into(),
            ));
        }
        let Some(r) = &self.reservation else {
            return Ok(());
        };
        if self.invalidated {
            return Ok(());
        }
        if self.charge_peta.is_some() {
            if &self.usage == record {
                return Ok(());
            }
            return Err(Error::Protocol("conflicting terminal usage".into()));
        }
        let v3 = r.model.metered_plan.is_some();
        if record.provider_details.as_ref().is_some_and(|d| d.invalid) {
            // Do not promote a malformed snapshot to a reconciliation floor.
            self.invalidate_usage();
            return Ok(());
        }
        let media_usage = record.units.is_some() || record.tier.is_some();
        let token_usage = record.input_tokens.is_some() || record.output_tokens.is_some();
        if self.usage.regresses(record)
            || record.input_tokens.is_some_and(|n| {
                n > r
                    .model
                    .text_reservation
                    .as_ref()
                    .map(|b| b.input)
                    .or(r.model.max_input_tokens)
                    .unwrap_or(u64::MAX)
            })
            || record.output_tokens.is_some_and(|n| n > r.output_cap)
            || (media_usage && token_usage)
            || record.units.is_some_and(|n| n > r.model.media_budget_units)
        {
            if v3 {
                return Err(denied());
            }
            return Err(Error::Protocol(
                "provider exceeded or regressed funded usage".into(),
            ));
        }
        self.usage = record.clone();
        if !complete {
            return Ok(());
        }
        if v3 {
            let measurements = match r.model.metering_profile.as_deref() {
                Some("modality-tokens-v1") => crate::billing::rating::modality_tokens(record).ok(),
                Some("text-tokens-v1") => r
                    .model
                    .compiled
                    .as_ref()
                    .ok_or_else(unavailable)?
                    .text_measurements(record)?,
                _ => return Ok(()),
            };
            self.finalize_evidence(measurements)?;
        } else if (record.units.is_some() && record.tier.is_some())
            || (record.input_tokens.is_some() && record.output_tokens.is_some())
        {
            self.finalize_evidence(None)?;
        }
        Ok(())
    }
    fn delivery(&self, r: &Reservation, recovering: bool) -> Result<(Delivery, u128, u64)> {
        let cost = if recovering || !self.dispatched {
            None
        } else {
            self.charge_peta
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
                if let Some(plan) = &r.model.metered_plan {
                    // Only the priced token lanes consume a v3 grant, including
                    // operations whose legacy BillingRecord carries no counters.
                    let used = self
                        .measurements
                        .as_ref()
                        .ok_or_else(unavailable)?
                        .iter()
                        .filter(|m| {
                            m.unit == "token" && plan.components.iter().any(|c| c.meter == m.meter)
                        })
                        .try_fold(0u64, |sum, m| {
                            sum.checked_add(m.quantity.as_deref()?.parse::<u64>().ok()?)
                        })
                        .ok_or_else(unavailable)?;
                    r.tokens.checked_sub(used).ok_or_else(unavailable)?
                } else if r.model.media {
                    // max_units occupied the generic reservation-bound slot,
                    // but authoritative media settlement never spends tokens.
                    r.tokens
                } else {
                    r.tokens
                        .saturating_sub(self.usage.total_tokens().unwrap_or(r.tokens))
                },
            ),
            _ => (0, 0),
        };
        let record = Record {
            event_id: funded_event_id(&self.portal.shared.boot, &r.grant.wire.grant_id, r.sequence),
            model: r.model.model.clone(),
            price_version: r.model.price_version.clone(),
            outcome: outcome.into(),
            occurred_at_ms: r.occurred,
            measurements: if outcome == "FINAL" {
                self.measurements.clone()
            } else if outcome == "UNKNOWN"
                && self.supplier_id.is_some()
                && r.model.metering_profile.as_deref() == Some("text-tokens-v1")
            {
                Some(metering::progress(
                    &self.usage,
                    r.model
                        .text_reservation
                        .as_ref()
                        .map_or(r.output_cap, |b| b.output),
                ))
            } else {
                None
            },
            input_tokens: if r.model.metered_plan.is_some() {
                None
            } else {
                self.usage.input_tokens.map(|n| n.to_string())
            },
            output_tokens: if r.model.metered_plan.is_some() {
                None
            } else {
                self.usage.output_tokens.map(|n| n.to_string())
            },
            cached_tokens: if r.model.metered_plan.is_some() {
                None
            } else {
                self.usage.cached_input_tokens.map(|n| n.to_string())
            },
            cache_write_tokens: if r.model.metered_plan.is_some() {
                None
            } else {
                self.usage
                    .cache_creation_input_tokens
                    .map(|n| n.to_string())
            },
            units: if r.model.metered_plan.is_some() {
                None
            } else {
                self.usage.units.map(|n| n.to_string())
            },
            tier: if r.model.metered_plan.is_some() {
                None
            } else {
                self.usage.tier.clone()
            },
            cache_writes: if r.model.metered_plan.is_some() {
                None
            } else {
                self.usage.cache_write_ttls.as_ref().map(|writes| {
                    writes
                        .iter()
                        .map(|w| CacheWriteWire {
                            ttl_seconds: w.ttl_seconds,
                            tokens: w.tokens.to_string(),
                        })
                        .collect()
                })
            },
            charge_peta: if outcome == "FINAL" {
                cost.map(|n| n.to_string())
            } else {
                None
            },
            reserved_peta: r.money.to_string(),
            reserved_tokens: r.tokens.to_string(),
            channel_code: self
                .runtime_channel
                .as_ref()
                .filter(|c| c.report_channel)
                .map(|c| c.provider.clone()),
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
        let final_delivery = if let Some(delivery) = &self.task_delivery {
            Ok((delivery.clone(), 0, 0))
        } else {
            self.delivery(&r, false)
        };
        let Ok((delivery, money, tokens)) = final_delivery else {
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
    #[tokio::test]
    async fn billing_schema_negotiation_falls_back_to_a_strict_legacy_portal() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let negotiated = Arc::new(AtomicUsize::new(0));
        let legacy = Arc::new(AtomicUsize::new(0));
        let (n, l) = (negotiated.clone(), legacy.clone());
        let server = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let (n, l) = (n.clone(), l.clone());
                tokio::spawn(async move {
                    let mut bytes = Vec::new();
                    let mut buffer = [0; 4096];
                    let header_end = loop {
                        let count = stream.read(&mut buffer).await.unwrap();
                        if count == 0 {
                            return;
                        }
                        bytes.extend_from_slice(&buffer[..count]);
                        assert!(bytes.len() < 65536);
                        if let Some(i) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                            break i + 4;
                        }
                    };
                    let header = String::from_utf8_lossy(&bytes[..header_end]).to_string();
                    let length = header
                        .lines()
                        .find_map(|line| {
                            let (key, value) = line.split_once(':')?;
                            key.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    while bytes.len() < header_end + length {
                        let count = stream.read(&mut buffer).await.unwrap();
                        if count == 0 {
                            return;
                        }
                        bytes.extend_from_slice(&buffer[..count]);
                    }
                    let (status, body) = if header.starts_with("POST /api/billing/gateway/resolve ")
                    {
                        let input: serde_json::Value =
                            serde_json::from_slice(&bytes[header_end..header_end + length])
                                .unwrap();
                        if input.get("billing_schema").is_some() {
                            let attempt = n.fetch_add(1, Relaxed);
                            let profiles = input["metering_profiles"].as_array();
                            match attempt {
                                0 => assert!(
                                    extended::PROFILES
                                        .iter()
                                        .all(|p| profiles.unwrap().iter().any(|v| v == p))
                                ),
                                1 => {
                                    let profiles = profiles.unwrap();
                                    assert_eq!(profiles.len(), 18);
                                    assert!(profiles.iter().any(|v| v == "jev-input-v1"));
                                    assert!(profiles.iter().any(|v| v == "video-tokens-v1"));
                                    assert!(!profiles.iter().any(|v| v == "moderation-request-v1"));
                                }
                                2 | 3 => assert_eq!(profiles.unwrap().len(), 11),
                                _ => assert!(profiles.is_none()),
                            }
                            assert_eq!(input.get("delegation_schema").is_some(), attempt < 3);
                            (
                                "400 Bad Request",
                                serde_json::json!({"message":"unknown field billing_schema"}),
                            )
                        } else {
                            l.fetch_add(1, Relaxed);
                            (
                                "200 OK",
                                serde_json::json!({"key_id":"1","tenant_id":"1","account_id":"account","currency":"USD","version":1,"routes":[],"models":[],"valid_for_ms":1000}),
                            )
                        }
                    } else if header.contains("/catalog?") {
                        (
                            "200 OK",
                            serde_json::json!({"version":"12345678","providers":[],"models":[]}),
                        )
                    } else {
                        ("200 OK", serde_json::json!({"cursor":"0","events":[]}))
                    };
                    let body = body.to_string();
                    let response = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    stream.write_all(response.as_bytes()).await.unwrap();
                });
            }
        });
        let (mut config, directory) = config_at_temp();
        config.url = format!("http://{address}");
        let portal = Portal::prepare(&config, "x".repeat(32), &Mutex::new(None)).unwrap();
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::AUTHORIZATION,
            "Bearer legacy-test-key-long-enough".parse().unwrap(),
        );
        let ticket = portal
            .authenticate(&headers, "openai", "/v1/chat/completions", None)
            .await
            .unwrap();
        assert_eq!(ticket.identity(), (1, 1));
        assert_eq!(negotiated.load(Relaxed), 5);
        assert_eq!(legacy.load(Relaxed), 1);
        drop(ticket);
        portal.stop();
        for _ in 0..100 {
            if portal.shared.closed.load(Acquire) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(portal.shared.closed.load(Acquire));
        server.abort();
        drop(portal);
        std::fs::remove_dir_all(directory).unwrap();
    }
    #[tokio::test]
    async fn stale_root_resolve_is_refreshed_once_without_caching_sales_or_replaying_delegation() {
        use http_body_util::Full;
        use hyper::{server::conn::http1, service::service_fn};
        use hyper_util::rt::TokioIo;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut config, directory) = config_at_temp();
        config.url = format!("http://{}", listener.local_addr().unwrap());
        let portal = Portal::prepare(&config, "x".repeat(32), &Mutex::new(None)).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let (state, total) = (portal.shared.clone(), calls.clone());
        let server = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let (shared, count) = (state.clone(), total.clone());
                let service = service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                    let body = if req.uri().path().ends_with("/resolve") {
                        let version = count.fetch_add(1, Relaxed) + 1;
                        if version == 1 || version >= 4 {
                            shared.cache_epoch.fetch_add(1, AcqRel);
                        }
                        serde_json::json!({"key_id":"1","tenant_id":"1","account_id":"account",
                            "currency":"USD","version":version,"routes":[],"models":[],
                            "sales_revision":1,"valid_for_ms":60000})
                    } else if req.uri().path().ends_with("/catalog") {
                        serde_json::json!({"version":"12345678","providers":[],"models":[]})
                    } else {
                        serde_json::json!({"cursor":"0","events":[]})
                    };
                    async move {
                        Ok::<_, std::convert::Infallible>(hyper::Response::new(Full::new(
                            bytes::Bytes::from(body.to_string()),
                        )))
                    }
                });
                tokio::spawn(http1::Builder::new().serve_connection(TokioIo::new(stream), service));
            }
        });
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::AUTHORIZATION,
            "Bearer rk_1.test-fixture-long-enough".parse().unwrap(),
        );
        for expected in [2, 3] {
            let ticket = portal.authenticate_catalog(&headers, None).await.unwrap();
            assert_eq!(ticket.binding.version, expected);
        }
        // Two consecutive invalidations must fail closed, without looping.
        assert!(portal.authenticate_catalog(&headers, None).await.is_err());
        assert_eq!(calls.load(Relaxed), 5);
        headers.insert(
            http::header::AUTHORIZATION,
            "Bearer rd_1.test-fixture-long-enough".parse().unwrap(),
        );
        assert!(portal.authenticate_catalog(&headers, None).await.is_err());
        assert_eq!(calls.load(Relaxed), 6);
        portal.stop();
        for _ in 0..100 {
            if portal.shared.closed.load(Acquire) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(portal.shared.closed.load(Acquire));
        server.abort();
        drop(portal);
        std::fs::remove_dir_all(directory).unwrap();
    }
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
    fn repeated_delivery_and_ack_are_idempotent_and_conflicts_stop_recovery() {
        for acked in [false, true] {
            let (config, directory) = config_at_temp();
            let (mut journal, _) = Journal::open(&config).unwrap();
            let mut d = Delivery {
                id: "fixed".into(),
                path: "settle".into(),
                body: serde_json::json!({"node_id":config.node_id,"records":[{"event_id":"fixed","outcome":"FINAL","charge_peta":"100"}]}),
            };
            let pending = WalRecord::Pending {
                delivery: d.clone(),
            };
            journal.append(&pending, config.max_journal_bytes).unwrap();
            if acked {
                journal
                    .append(
                        &WalRecord::Ack { id: d.id.clone() },
                        config.max_journal_bytes,
                    )
                    .unwrap();
            }
            journal.append(&pending, config.max_journal_bytes).unwrap();
            drop(journal);
            let (mut journal, queue) = Journal::open(&config).unwrap();
            assert_eq!(queue.len(), usize::from(!acked));
            d.body["records"][0]["charge_peta"] = "101".into();
            journal
                .append(
                    &WalRecord::Pending { delivery: d },
                    config.max_journal_bytes,
                )
                .unwrap();
            drop(journal);
            assert!(Journal::open(&config).is_err());
            std::fs::remove_dir_all(directory).unwrap();
        }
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
    fn stream_credit_is_opt_in_bounded_and_same_origin() {
        let mut c = PortalConfig::default();
        assert!(c.stream_windows.is_empty());
        assert_eq!(c.v3_grant_batch, 1);
        assert!(!c.request_output_bound);
        let endpoint = "https://model.example/v1/messages";
        for (url, step, ok) in [
            ("https://model.example/credit", 4, true),
            ("https://model.example/credit", 0, false),
            ("https://other.example/credit", 4, false),
            ("https://model.example/credit?secret=x", 4, false),
            ("https://model.example:8443/credit", 4, false),
            (endpoint, 4, false),
        ] {
            c.stream_windows.insert(
                endpoint.into(),
                StreamWindow {
                    step,
                    ack_url: url.into(),
                },
            );
            assert_eq!(c.validate().is_ok(), ok);
        }
        c.stream_windows.clear();
        for size in [0, 1, 16, 17] {
            c.v3_grant_batch = size;
            assert_eq!(c.validate().is_ok(), (1..=16).contains(&size));
        }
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
