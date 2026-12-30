//! Durable local or PostgreSQL escrow with a bounded asynchronous writer.
//! Each node owns its journal. Only committed credit reaches request admission.
mod backend;
#[cfg(feature = "postgres-ledger")]
mod postgres;
#[cfg(all(test, feature = "postgres-ledger"))]
mod postgres_ledger;
mod reconciliation;
use backend::Backend;
type Database = Option<(super::PostgresLedger, String)>;
pub(crate) mod video;
#[cfg(test)]
mod video_tests;
use super::{AccountConfig, AccountingConfig, Rejection};
use crate::{Error, Result};
use arc_swap::ArcSwapOption;
use crossbeam_queue::ArrayQueue;
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use std::{
    cell::RefCell,
    collections::HashMap,
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, Read, Write},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{
            AtomicBool, AtomicU64, AtomicUsize,
            Ordering::{AcqRel, Acquire, Relaxed, Release},
        },
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use video::{VideoCommand, VideoEvent};
pub use video::{VideoJob, VideoModelConfig};
pub const QUANTUM: u128 = 1_000_000;
// Seal admission and count active/queued/persisting completions in one atomic word.
// A stop flag checked separately cannot prevent an already-prechecked caller from
// reserving after the writer has reclaimed TLS credits and closed the journal.
const ADMISSION_CLOSED: usize = 1usize << (usize::BITS - 1);
const PENDING_MASK: usize = !ADMISSION_CLOSED;
static INSTANCE: AtomicU64 = AtomicU64::new(1);
fn quanta(peta: u128) -> std::result::Result<u64, Rejection> {
    u64::try_from(peta.div_ceil(QUANTUM)).map_err(|_| Rejection::Unavailable)
}
fn day_month() -> (u64, u64) {
    let day = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        / 86400;
    // Gregorian civil calendar, independent of local timezone. UTC budget periods.
    let z = day as i64 + 719468;
    let era = z / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let mut y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = mp + if mp < 10 { 3 } else { -9 };
    if m <= 2 {
        y += 1;
    }
    (day, (y * 12 + m - 1) as u64)
}
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct TokenCounts {
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub cached: Option<u64>,
    pub created: Option<u64>,
}
impl TokenCounts {
    pub(crate) fn from_record(r: &crate::billing::BillingRecord) -> Self {
        Self {
            input: r.input_tokens,
            output: r.output_tokens,
            cached: r.cached_input_tokens,
            created: r.cache_creation_input_tokens,
        }
    }
    pub(crate) fn total(self) -> Option<u64> {
        self.input?.checked_add(self.output?)
    }
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Unsent,
    Final,
    Unknown,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompletionRecord {
    /// Only opted-in, correlated local text requests can be resolved by an audit feed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reconcile_output_cap: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub funded_input: Option<std::num::NonZeroU64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rating: Option<Box<super::RatingEvidence>>,
    /// Immutable modality price snapshot and observed usage, including unresolved sessions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub realtime: Option<Box<crate::websocket::BillingEvidence>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speech: Option<Box<super::SpeechEvidence>>,
    pub boot: [u8; 16],
    pub sequence: u64,
    pub grant_id: u64,
    pub tenant_id: u64,
    pub credential_id: u64,
    pub account_id: u64,
    pub model_index: u32,
    pub price_version: u64,
    pub reserved_quanta: u64,
    pub reserved_tokens: u64,
    /// Exact 10^-15 currency units. Serialized as decimal text by the writer.
    #[serde(with = "optional_decimal")]
    pub charge_peta: Option<u128>,
    pub usage: TokenCounts,
    pub outcome: Outcome,
}
mod optional_decimal {
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(v: &Option<u128>, s: S) -> Result<S::Ok, S::Error> {
        match v {
            Some(n) => s.serialize_some(&n.to_string()),
            None => s.serialize_none(),
        }
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u128>, D::Error> {
        Option::<String>::deserialize(d)?
            .map(|s| s.parse().map_err(serde::de::Error::custom))
            .transpose()
    }
}
#[derive(Debug, Clone, Default)]
pub struct AccountingStatus {
    pub pending: usize,
    pub closed: bool,
    pub healthy: bool,
    pub settled: u64,
    /// Local/Postgres: unresolved non-video records as of the last ledger sync.
    /// Portal: unknown settlements acknowledged for this process.
    pub unknown: u64,
    pub boot: [u8; 16],
    pub video_tasks: u64,
    pub video_unsettled: u64,
    pub video_settled: u64,
}
struct Grant {
    id: u64,
    index: usize,
    account: u64,
    day: u64,
    month: u64,
    money: AtomicU64,
    tokens: AtomicU64,
    token_limited: bool,
    retired: AtomicBool,
    active: AtomicUsize,
}
struct Account {
    config: AccountConfig,
    current: ArcSwapOption<Grant>,
    needed: AtomicU64,
    needed_tokens: AtomicU64,
    queued: AtomicBool,
    // Last observed hard ceilings, only used to classify a failed reservation.
    balance_left: AtomicU64,
    budget_left: AtomicU64,
}
struct Shared {
    #[cfg(test)]
    fail_flush: AtomicBool,
    id: u64,
    boot: [u8; 16],
    sequence: AtomicU64,
    config: AccountingConfig,
    shared_balance: bool,
    accounts: Vec<Account>,
    refills: ArrayQueue<usize>,
    queue: ArrayQueue<CompletionRecord>,
    video_queue: ArrayQueue<VideoCommand>,
    pending: AtomicUsize,
    healthy: AtomicBool,
    stop: AtomicBool,
    closed: AtomicBool,
    settled: AtomicU64,
    unknown: AtomicU64,
    video_tasks: AtomicU64,
    video_unsettled: AtomicU64,
    video_settled: AtomicU64,
}
/// Owner stops the writer; queued records are drained, never sent through tracing.
pub(crate) struct Accounting {
    shared: Arc<Shared>,
    writer: thread::Thread,
}
impl Drop for Accounting {
    fn drop(&mut self) {
        self.stop();
    }
}
impl Accounting {
    #[cfg(test)]
    pub(crate) fn start(config: &AccountingConfig) -> Result<Arc<Self>> {
        Self::start_with(config, None)
    }
    pub(crate) fn start_with(config: &AccountingConfig, database: Database) -> Result<Arc<Self>> {
        let mut boot = [0; 16];
        SystemRandom::new()
            .fill(&mut boot)
            .map_err(|_| Error::Config("cannot generate accounting boot ID".into()))?;
        let shared = Arc::new(Shared {
            #[cfg(test)]
            fail_flush: AtomicBool::new(false),
            id: INSTANCE.fetch_add(1, Relaxed),
            boot,
            sequence: AtomicU64::new(1),
            config: config.clone(),
            shared_balance: database.is_some(),
            accounts: config
                .accounts
                .iter()
                .cloned()
                .map(|config| Account {
                    config,
                    current: ArcSwapOption::empty(),
                    needed: AtomicU64::new(0),
                    needed_tokens: AtomicU64::new(0),
                    queued: AtomicBool::new(false),
                    balance_left: AtomicU64::new(u64::MAX),
                    budget_left: AtomicU64::new(u64::MAX),
                })
                .collect(),
            refills: ArrayQueue::new(config.accounts.len()),
            queue: ArrayQueue::new(config.max_pending),
            video_queue: ArrayQueue::new(config.max_pending),
            pending: AtomicUsize::new(0),
            healthy: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            settled: AtomicU64::new(0),
            unknown: AtomicU64::new(0),
            video_tasks: AtomicU64::new(0),
            video_unsettled: AtomicU64::new(0),
            video_settled: AtomicU64::new(0),
        });
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let worker = shared.clone();
        let handle = thread::Builder::new()
            .name("restai-accounting".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    writer(worker.clone(), tx, database)
                }));
                if result.is_err() {
                    worker.healthy.store(false, Release);
                }
                worker.closed.store(true, Release);
            })?;
        let owner = Arc::new(Self {
            shared,
            writer: handle.thread().clone(),
        });
        drop(handle);
        rx.recv()
            .map_err(|_| Error::Config("accounting writer failed to start".into()))??;
        Ok(owner)
    }
    pub(crate) fn stop(&self) {
        // Linearize against slot admission before the writer may reclaim grants.
        self.shared.pending.fetch_or(ADMISSION_CLOSED, AcqRel);
        self.shared.stop.store(true, Release);
        self.writer.unpark();
    }
    pub(crate) fn status(&self) -> AccountingStatus {
        AccountingStatus {
            closed: self.shared.closed.load(Acquire),
            pending: self.shared.pending.load(Acquire) & PENDING_MASK,
            healthy: self.shared.healthy.load(Acquire),
            settled: self.shared.settled.load(Relaxed),
            unknown: self.shared.unknown.load(Acquire),
            boot: self.shared.boot,
            video_tasks: self.shared.video_tasks.load(Relaxed),
            video_unsettled: self.shared.video_unsettled.load(Relaxed),
            video_settled: self.shared.video_settled.load(Relaxed),
        }
    }
    pub(crate) fn reserve(
        self: &Arc<Self>,
        index: usize,
        money_peta: u128,
        tokens: u64,
    ) -> std::result::Result<Reservation, Rejection> {
        let s = &self.shared;
        if !s.healthy.load(Acquire) || s.stop.load(Acquire) {
            return Err(Rejection::Unavailable);
        }
        let account = s.accounts.get(index).ok_or(Rejection::Forbidden)?;
        let account_id = account.config.id;
        let grant = match account.current.load_full() {
            Some(grant) => grant,
            None => {
                LOCAL.with(|local| {
                    local.borrow_mut().remove(&(s.id, account_id));
                });
                account.needed_tokens.fetch_max(tokens, Relaxed);
                let need = quanta(money_peta)?.max(1);
                request_refill(s, index, need);
                return Err(blocked(account, need));
            }
        };
        if grant.retired.load(Acquire) {
            return Err(Rejection::GrantNotReady);
        }
        // UTC validity checked once at admission; never per SSE event.
        let (day, month) = day_month();
        if grant.day != day || grant.month != month {
            request_refill(s, index, 1);
            return Err(Rejection::GrantNotReady);
        }
        let money = quanta(money_peta)?;
        let token_cost = if grant.token_limited { tokens } else { 0 };
        reserve_completion_slot(s)?;
        let result = LOCAL.with(|local| {
            let mut table = local.borrow_mut();
            let key = (s.id, account_id);
            if table.get(&key).is_some_and(|c| c.grant.id != grant.id) {
                table.remove(&key);
            }
            if !table.contains_key(&key) {
                if table.len() >= 256
                    && let Some(k) = table.keys().next().copied()
                {
                    table.remove(&k);
                }
                table.insert(
                    key,
                    LocalCredit {
                        grant: grant.clone(),
                        money: 0,
                        tokens: 0,
                        next_sequence: 0,
                        sequence_end: 0,
                    },
                );
            }
            let local = table.get_mut(&key).expect("inserted local credit");
            let block = if s.shared_balance {
                1
            } else {
                u64::from(s.config.credit_block_requests)
            };
            if local.money < money {
                let need = money - local.money;
                let amount = take_block(&grant.money, need, money.saturating_mul(block))?;
                local.money += amount;
            }
            if local.tokens < token_cost {
                let need = token_cost - local.tokens;
                let amount = take_block(&grant.tokens, need, token_cost.saturating_mul(block))
                    .map_err(|_| Rejection::TokenQuota)?;
                local.tokens += amount;
            }
            if local.next_sequence == local.sequence_end {
                let start = s
                    .sequence
                    .fetch_update(Relaxed, Relaxed, |n| n.checked_add(1024))
                    .map_err(|_| Rejection::Unavailable)?;
                local.next_sequence = start;
                local.sequence_end = start + 1024;
            }
            let sequence = local.next_sequence;
            local.next_sequence += 1;
            local.money -= money;
            local.tokens -= token_cost;
            Ok(sequence)
        });
        let sequence = match result {
            Ok(sequence) => sequence,
            Err(e) => {
                // Include this worker's unused slice in the refill calculation.
                // Otherwise a token miss can strand money and vice versa.
                LOCAL.with(|local| {
                    local.borrow_mut().remove(&(s.id, account_id));
                });
                s.pending.fetch_sub(1, Release);
                account.needed_tokens.fetch_max(tokens, Relaxed);
                request_refill(s, index, money.max(1));
                return Err(if matches!(e, Rejection::GrantNotReady) {
                    blocked(account, money.max(1))
                } else {
                    e
                });
            }
        };
        grant.active.fetch_add(1, Relaxed);
        Ok(Reservation {
            ceiling: money_peta,
            accounting: self.clone(),
            grant,
            record: Some(CompletionRecord {
                reconcile_output_cap: None,
                funded_input: None,
                rating: None,
                realtime: None,
                speech: None,
                boot: s.boot,
                sequence,
                grant_id: 0,
                tenant_id: 0,
                credential_id: 0,
                account_id,
                model_index: 0,
                price_version: 0,
                reserved_quanta: money,
                reserved_tokens: token_cost,
                charge_peta: None,
                usage: TokenCounts::default(),
                outcome: Outcome::Unsent,
            }),
        })
    }
}
#[inline]
fn reserve_completion_slot(s: &Shared) -> std::result::Result<(), Rejection> {
    let mut pending = s.pending.load(Relaxed);
    for _ in 0..16 {
        if pending & ADMISSION_CLOSED != 0 || pending >= s.config.max_pending {
            return Err(Rejection::Unavailable);
        }
        match s
            .pending
            .compare_exchange_weak(pending, pending + 1, Relaxed, Relaxed)
        {
            Ok(_) => return Ok(()),
            Err(v) => pending = v,
        }
    }
    Err(Rejection::Contended)
}
fn blocked(account: &Account, need: u64) -> Rejection {
    if need > account.balance_left.load(Acquire) {
        Rejection::InsufficientBalance
    } else if need > account.budget_left.load(Acquire) {
        Rejection::SpendBudget
    } else {
        Rejection::GrantNotReady
    }
}
fn request_refill(s: &Shared, index: usize, minimum: u64) {
    let account = &s.accounts[index];
    account.needed.fetch_max(minimum, Relaxed);
    if !account.queued.swap(true, AcqRel) && s.refills.push(index).is_err() {
        account.queued.store(false, Relaxed);
    }
}
fn take_block(pool: &AtomicU64, minimum: u64, desired: u64) -> std::result::Result<u64, Rejection> {
    if minimum == 0 {
        return Ok(0);
    }
    let mut old = pool.load(Relaxed);
    for _ in 0..16 {
        if old < minimum {
            return Err(Rejection::GrantNotReady);
        }
        let take = old.min(desired.max(minimum));
        match pool.compare_exchange_weak(old, old - take, Relaxed, Relaxed) {
            Ok(_) => return Ok(take),
            Err(v) => old = v,
        }
    }
    Err(Rejection::Contended)
}
struct LocalCredit {
    grant: Arc<Grant>,
    money: u64,
    tokens: u64,
    next_sequence: u64,
    sequence_end: u64,
}
impl Drop for LocalCredit {
    fn drop(&mut self) {
        self.grant.money.fetch_add(self.money, Relaxed);
        self.grant.tokens.fetch_add(self.tokens, Relaxed);
    }
}
thread_local! {static LOCAL:RefCell<HashMap<(u64,u64),LocalCredit>>=RefCell::new(HashMap::new());}
pub(crate) struct Reservation {
    ceiling: u128,
    accounting: Arc<Accounting>,
    grant: Arc<Grant>,
    record: Option<CompletionRecord>,
}
impl Reservation {
    pub(crate) fn record_mut(&mut self) -> &mut CompletionRecord {
        self.record.as_mut().expect("live reservation")
    }
    pub(crate) fn dispatched(&mut self) {
        if self.record_mut().outcome == Outcome::Unsent {
            self.record_mut().outcome = Outcome::Unknown;
        }
    }
    pub(crate) fn ceiling(&self) -> u128 {
        self.ceiling
    }
    pub(crate) fn final_usage(
        &mut self,
        usage: TokenCounts,
        cost: u128,
    ) -> std::result::Result<(), Rejection> {
        self.commit(Some(usage), cost)
    }
    /// Every local session/request has exactly one owner and one queue slot.
    /// Check the exact price before rounding once at the account boundary.
    pub(super) fn commit(
        &mut self,
        usage: Option<TokenCounts>,
        cost: u128,
    ) -> std::result::Result<(), Rejection> {
        let ceiling = self.ceiling;
        let record = self.record_mut();
        if record.outcome != Outcome::Unknown
            || cost > ceiling
            || quanta(cost)? > record.reserved_quanta
            || record
                .speech
                .as_ref()
                .is_some_and(|e| !e.policy.token_priced())
                != usage.is_none()
            || match usage {
                None => record.reserved_tokens != 0,
                Some(tokens) => tokens
                    .total()
                    .is_none_or(|n| record.reserved_tokens != 0 && n > record.reserved_tokens),
            }
        {
            return Err(Rejection::Unavailable);
        }
        record.usage = usage.unwrap_or_default();
        record.outcome = Outcome::Final;
        record.charge_peta = Some(cost);
        Ok(())
    }
}
impl Drop for Reservation {
    fn drop(&mut self) {
        if let Some(mut record) = self.record.take() {
            record.grant_id = self.grant.id;
            // pending includes active, queued and persisting records, so capacity is reserved.
            if self.accounting.shared.queue.push(record).is_err() {
                self.accounting.shared.healthy.store(false, Release);
            }
        }
    }
}
fn is_zero(n: &u64) -> bool {
    *n == 0
}
#[derive(Serialize, Deserialize)]
#[serde(tag = "event", deny_unknown_fields)]
enum Event {
    Resolution {
        resolution: Box<reconciliation::Resolution>,
    },
    Video {
        change: Box<VideoEvent>,
    },
    Account {
        config: AccountConfig,
    },
    PriceBook {
        boot: [u8; 16],
        models: Vec<super::ModelConfig>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tariffs: Vec<super::FundedTariff>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        speech_models: Vec<super::SpeechModelConfig>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        video_models: Vec<super::VideoModelConfig>,
    },
    Grant {
        id: u64,
        boot: [u8; 16],
        account: u64,
        day: u64,
        month: u64,
        money: u64,
        tokens: u64,
    },
    Topup {
        id: u64,
        money: u64,
        #[serde(default, skip_serializing_if = "is_zero")]
        tokens: u64,
    },
    #[cfg(feature = "postgres-ledger")]
    Credit {
        account: u64,
        money: u64,
        reference: String,
    },
    Return {
        id: u64,
        money: u64,
        tokens: u64,
    },
    Batch {
        id: u64,
        records: Vec<CompletionRecord>,
    },
}
#[derive(Clone, Copy)]
struct RootGrant {
    account: u64,
    boot: [u8; 16],
    day: u64,
    month: u64,
    money: u64,
    tokens: u64,
    returned: u64,
    returned_tokens: u64,
    spent: u64,
    spent_tokens: u64,
    unknown: u64,
    unknown_tokens: u64,
}
impl RootGrant {
    fn valid_balance(&self) -> bool {
        u128::from(self.returned) + u128::from(self.spent) + u128::from(self.unknown)
            <= u128::from(self.money)
            && u128::from(self.returned_tokens)
                + u128::from(self.spent_tokens)
                + u128::from(self.unknown_tokens)
                <= u128::from(self.tokens)
    }
}
// A grant's contribution to its account and original UTC periods. `u128`
// keeps sums exact even for historical token balances from different grants.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct BalanceTotals {
    frozen: u128,
    spent: u128,
    tokens: u128,
}
impl BalanceTotals {
    fn grant(g: RootGrant) -> Self {
        Self {
            frozen: u128::from(g.money - g.returned),
            spent: u128::from(g.spent),
            tokens: u128::from(g.tokens - g.returned_tokens),
        }
    }
    fn update<K: std::hash::Hash + Eq>(map: &mut HashMap<K, Self>, key: K, old: Self, new: Self) {
        let mut entry = match map.entry(key) {
            std::collections::hash_map::Entry::Occupied(entry) => entry,
            std::collections::hash_map::Entry::Vacant(entry) => entry.insert_entry(Self::default()),
        };
        let value = entry.get_mut();
        value.frozen = value.frozen - old.frozen + new.frozen;
        value.spent = value.spent - old.spent + new.spent;
        value.tokens = value.tokens - old.tokens + new.tokens;
        if *value == Self::default() {
            entry.remove();
        }
    }
}

struct Ledger {
    backend: Backend,
    #[cfg(feature = "postgres-ledger")]
    dirty: std::collections::HashSet<u64>,
    credits: HashMap<u64, u64>,
    model_versions: HashMap<(String, u64), super::ModelConfig>,
    reconciliation: reconciliation::Index,
    buffer: Vec<u8>,
    file: File,
    lock: Option<PathBuf>,
    accounts: HashMap<u64, AccountConfig>,
    grants: HashMap<u64, RootGrant>,
    totals: HashMap<u64, BalanceTotals>,
    daily: HashMap<(u64, u64), BalanceTotals>,
    monthly: HashMap<(u64, u64), BalanceTotals>,
    next_grant: u64,
    last_batch: u64,
    speech_books: HashMap<[u8; 16], Vec<super::SpeechModelConfig>>,
    tariff_books: HashMap<([u8; 16], u32), (super::FundedTariff, super::Contract)>,
    tariff_versions: HashMap<(String, u64), super::FundedTariff>,
    speech_versions: HashMap<(String, String, u64), super::SpeechModelConfig>,
    video_books: HashMap<([u8; 16], u32), (String, String, u64)>,
    video_versions: HashMap<(String, String, u64), crate::billing::video::VideoPricing>,
    video_settled: u64,
    video_jobs: HashMap<String, VideoJob>,
    video_index: HashMap<(String, String), String>,
    video_requests: HashMap<(String, u64, u64, String), String>,
}
impl Drop for Ledger {
    fn drop(&mut self) {
        if let Some(path) = &self.lock {
            let _ = std::fs::remove_file(path);
        }
    }
}
impl Ledger {
    // Check before writing a new boot and again when replaying its price book.
    // A version is scoped to the speech route or stable video deployment.
    fn media_versions(
        &mut self,
        speech: &[super::SpeechModelConfig],
        video: &[super::VideoModelConfig],
    ) -> Result<()> {
        for m in speech.iter().filter(|m| m.tariff.is_some()) {
            let key = (
                m.route.clone(),
                m.pricing.model.clone(),
                m.pricing.price_version,
            );
            if self.speech_versions.entry(key).or_insert_with(|| m.clone()) != m {
                return Err(Error::Config(
                    "speech tariff changed without a new price version".into(),
                ));
            }
        }
        for m in video.iter().filter(|m| m.pricing.tariff.is_some()) {
            let key = (
                m.backend.clone(),
                m.pricing.model.clone(),
                m.pricing.price_version,
            );
            if self
                .video_versions
                .entry(key)
                .or_insert_with(|| m.pricing.clone())
                != &m.pricing
            {
                return Err(Error::Config(
                    "video tariff changed without a new price version".into(),
                ));
            }
        }
        Ok(())
    }

    #[cfg(test)]
    fn open(config: &AccountingConfig) -> Result<Self> {
        Self::open_with(config, None)
    }
    fn open_with(config: &AccountingConfig, database: Database) -> Result<Self> {
        let backend = Backend::open(database)?;
        let path = if config.journal.exists() {
            config.journal.canonicalize()?
        } else {
            let parent = config
                .journal
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| std::path::Path::new("."));
            parent.canonicalize()?.join(
                config
                    .journal
                    .file_name()
                    .ok_or_else(|| Error::Config("journal must name a file".into()))?,
            )
        };
        let lock = path.with_extension("accounting.lock");
        let (file, lock) = if backend.shared() {
            #[cfg(feature = "postgres-ledger")]
            {
                if lock.exists() {
                    return Err(Error::Config(
                        "database outbox conflicts with local journal".into(),
                    ));
                }
                let file = postgres::open_outbox(&path)?;
                (file, None)
            }
            #[cfg(not(feature = "postgres-ledger"))]
            unreachable!()
        } else {
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut guard = options.open(&lock).map_err(|_| {
                Error::Config(
                    "accounting journal locked; verify owner before removing stale lock".into(),
                )
            })?;
            if let Err(e) = writeln!(guard, "{}", std::process::id()).and_then(|_| guard.sync_all())
            {
                let _ = std::fs::remove_file(&lock);
                return Err(e.into());
            }
            let mut options = OpenOptions::new();
            options.read(true).append(true).create(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let file = match options.open(&path) {
                Ok(f) => f,
                Err(e) => {
                    let _ = std::fs::remove_file(&lock);
                    return Err(e.into());
                }
            };
            (file, Some(lock))
        };
        let mut ledger = Self {
            backend,
            #[cfg(feature = "postgres-ledger")]
            dirty: Default::default(),
            credits: Default::default(),
            model_versions: Default::default(),
            reconciliation: Default::default(),
            buffer: Vec::with_capacity(65536),
            file,
            lock,
            accounts: HashMap::new(),
            grants: HashMap::new(),
            totals: HashMap::new(),
            daily: HashMap::new(),
            monthly: HashMap::new(),
            next_grant: 1,
            last_batch: 0,
            speech_books: HashMap::new(),
            tariff_books: HashMap::new(),
            tariff_versions: HashMap::new(),
            speech_versions: HashMap::new(),
            video_books: HashMap::new(),
            video_versions: HashMap::new(),
            video_settled: 0,
            video_jobs: HashMap::new(),
            video_index: HashMap::new(),
            video_requests: HashMap::new(),
        };
        if ledger.backend.shared() {
            ledger.recover_database()?;
        } else {
            ledger.replay_local()?;
        }
        ledger.begin()?;
        ledger.validate_books(config)?;
        for a in &config.accounts {
            if !ledger.accounts.contains_key(&a.id) {
                ledger.begin()?;
            }
            match ledger.accounts.get(&a.id) {
                Some(old) if old != a => {
                    return Err(Error::Config(
                        "account policy/seed changed; explicit ledger migration required".into(),
                    ));
                }
                Some(_) => {}
                None => ledger.append(&Event::Account { config: a.clone() })?,
            }
        }
        ledger.finish_read()?;
        ledger.file.sync_all()?;
        #[cfg(unix)]
        {
            let parent = config
                .journal
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| std::path::Path::new("."));
            File::open(parent)?.sync_all()?;
        }
        Ok(ledger)
    }
    fn replay_local(&mut self) -> Result<()> {
        let ledger = self;
        // Runtime owns a single non-cloneable Reservation. During recovery,
        // delivery identity is independent of the containing WAL batch number.
        let mut replayed = HashMap::new();
        let mut reader = BufReader::new(ledger.file.try_clone()?);
        let mut line = Vec::new();
        loop {
            line.clear();
            let n = std::io::Read::take(reader.by_ref(), 4 * 1024 * 1024 + 1)
                .read_until(b'\n', &mut line)?;
            if n == 0 {
                break;
            }
            if n > 4 * 1024 * 1024 || line.last() != Some(&b'\n') {
                return Err(Error::Config(
                    "torn/oversized accounting journal; recovery required".into(),
                ));
            }
            let mut event: Event = serde_json::from_slice(&line)?;
            if let Event::Batch { id, records } = &mut event {
                let mut unique = Vec::with_capacity(records.len());
                for record in records.drain(..) {
                    let digest: [u8; 32] =
                        ring::digest::digest(&ring::digest::SHA256, &serde_json::to_vec(&record)?)
                            .as_ref()
                            .try_into()
                            .expect("SHA256 length");
                    match replayed.entry((record.boot, record.sequence)) {
                        std::collections::hash_map::Entry::Occupied(old)
                            if old.get() == &digest =>
                        {
                            continue;
                        }
                        std::collections::hash_map::Entry::Vacant(slot)
                            if *id > ledger.last_batch =>
                        {
                            slot.insert(digest);
                        }
                        _ => {
                            return Err(Error::Config(
                                "conflicting accounting event identity".into(),
                            ));
                        }
                    }
                    unique.push(record);
                }
                *records = unique;
            }
            ledger.apply(&event)?;
        }
        Ok(())
    }
    fn validate_books(&mut self, config: &AccountingConfig) -> Result<()> {
        let ledger = self;
        ledger.media_versions(&config.speech_models, &config.video_models)?;
        for m in &config.models {
            if ledger
                .model_versions
                .get(&(m.model.clone(), m.price_version))
                .is_some_and(|old| old != m)
            {
                return Err(Error::Config(
                    "model price changed without a new price version".into(),
                ));
            }
        }
        for t in &config.tariffs {
            if ledger
                .tariff_versions
                .get(&(t.model.clone(), t.price.version))
                .is_some_and(|prev| prev != t)
            {
                return Err(Error::Config(
                    "sale tariff changed without a new price version".into(),
                ));
            }
        }
        if ledger.video_jobs.len() > config.max_video_tasks {
            return Err(Error::Config(
                "recovered video task count exceeds configured bound".into(),
            ));
        }
        Ok(())
    }
    fn append(&mut self, e: &Event) -> Result<()> {
        self.begin()?;
        self.buffer.clear();
        serde_json::to_writer(&mut self.buffer, e)?;
        self.buffer.push(b'\n');
        if self.buffer.len() > 4 * 1024 * 1024 {
            return Err(Error::Limit("journal event bytes"));
        }
        if !self.backend.shared() {
            self.file.write_all(&self.buffer)?;
        }
        self.apply(e)?;
        self.publish(e)
    }
    fn apply(&mut self, e: &Event) -> Result<()> {
        let invalid = || Error::Config("invalid accounting journal invariant".into());
        match e {
            Event::Resolution { resolution } => self.apply_resolution(resolution)?,
            Event::Video { change } => self.apply_video(change)?,
            Event::PriceBook {
                boot,
                speech_models,
                video_models,
                models,
                tariffs,
            } => {
                self.media_versions(speech_models, video_models)?;
                // Old local journals may already contain same-version edits. Replay
                // them in order, then validate new config against the last definition.
                for m in models {
                    if self
                        .model_versions
                        .insert((m.model.clone(), m.price_version), m.clone())
                        .is_some_and(|old| old != *m)
                        && self.backend.shared()
                    {
                        return Err(Error::Config(
                            "shared model price changed without a version change".into(),
                        ));
                    }
                }
                self.reconciliation
                    .price_book(*boot, models, self.backend.shared());
                for (i, m) in video_models.iter().enumerate() {
                    m.pricing.validate()?;
                    let key = (
                        m.backend.clone(),
                        m.pricing.model.clone(),
                        m.pricing.price_version,
                    );
                    if m.pricing.tariff.is_none()
                        || self
                            .video_books
                            .insert((*boot, video::ITEMIZED | i as u32), key)
                            .is_some()
                    {
                        return Err(invalid());
                    }
                }
                for (i, t) in tariffs.iter().enumerate() {
                    if self
                        .tariff_versions
                        .insert((t.model.clone(), t.price.version), t.clone())
                        .is_some_and(|old| old != *t)
                    {
                        return Err(invalid());
                    }
                    let index = u32::try_from(models.len() + i).map_err(|_| invalid())?;
                    self.tariff_books
                        .insert((*boot, index), (t.clone(), t.compile()?));
                }
                if self
                    .speech_books
                    .get(boot)
                    .is_some_and(|old| old != speech_models)
                {
                    return Err(invalid());
                }
                for p in speech_models {
                    p.upper_bound()?;
                }
                self.speech_books.insert(*boot, speech_models.clone());
            }
            Event::Account { config } => {
                #[cfg(feature = "postgres-ledger")]
                if self.backend.shared() {
                    self.dirty.insert(config.id);
                }
                if self.accounts.insert(config.id, config.clone()).is_some() {
                    return Err(invalid());
                }
            }
            Event::Grant {
                id,
                boot,
                account,
                day,
                month,
                money,
                tokens,
            } => {
                if self.grants.contains_key(id)
                    || !self.accounts.contains_key(account)
                    || *money == 0
                {
                    return Err(invalid());
                }
                let (available, available_tokens, _) = self.available(*account, *day, *month)?;
                if *money > available || *tokens > available_tokens {
                    return Err(invalid());
                }
                self.next_grant = self.next_grant.max(id.checked_add(1).ok_or_else(invalid)?);
                self.replace_grant(
                    *id,
                    RootGrant {
                        account: *account,
                        boot: *boot,
                        day: *day,
                        month: *month,
                        money: *money,
                        tokens: *tokens,
                        returned: 0,
                        returned_tokens: 0,
                        spent: 0,
                        spent_tokens: 0,
                        unknown: 0,
                        unknown_tokens: 0,
                    },
                );
            }
            #[cfg(feature = "postgres-ledger")]
            Event::Credit {
                account,
                money,
                reference,
            } => {
                if !self.backend.shared() || *money == 0 || reference.is_empty() {
                    return Err(invalid());
                }
                let a = self.accounts.get(account).ok_or_else(invalid)?;
                let credit = self.credits.entry(*account).or_default();
                *credit = credit.checked_add(*money).ok_or_else(invalid)?;
                a.initial_quanta.checked_add(*credit).ok_or_else(invalid)?;
            }
            Event::Topup { id, money, tokens } => {
                let g = self.grants.get(id).ok_or_else(invalid)?;
                let (available, remaining, _) = self.available(g.account, g.day, g.month)?;
                if (*money == 0 && *tokens == 0)
                    || *money > available
                    || *tokens > remaining
                    || (*tokens > 0 && !self.backend.shared())
                {
                    return Err(invalid());
                }
                let mut g = *g;
                g.money = g.money.checked_add(*money).ok_or_else(invalid)?;
                g.tokens = g.tokens.checked_add(*tokens).ok_or_else(invalid)?;
                self.replace_grant(*id, g);
            }
            Event::Return { id, money, tokens } => {
                let mut g = *self.grants.get(id).ok_or_else(invalid)?;
                g.returned = g.returned.checked_add(*money).ok_or_else(invalid)?;
                g.returned_tokens = g.returned_tokens.checked_add(*tokens).ok_or_else(invalid)?;
                if !g.valid_balance() {
                    return Err(invalid());
                }
                self.replace_grant(*id, g);
            }
            Event::Batch { id, records } => {
                if *id <= self.last_batch {
                    return Ok(());
                }
                if *id != self.last_batch + 1 {
                    return Err(invalid());
                }
                for r in records {
                    if r.outcome != Outcome::Final && r.charge_peta.is_some() {
                        return Err(invalid());
                    }
                    if let Some((tariff, price)) = self.tariff_books.get(&(r.boot, r.model_index)) {
                        let account = self.accounts.get(&r.account_id).ok_or_else(invalid)?;
                        let proof = r.rating.as_deref().ok_or_else(invalid)?;
                        let cap = proof.output_cap;
                        let input = r.funded_input.map_or(tariff.max_input_tokens, |v| v.get());
                        if input > tariff.max_input_tokens {
                            return Err(invalid());
                        }
                        let max = if r.funded_input.is_some() {
                            price.text_upper_bound(input, cap)?
                        } else {
                            price.upper_bound(input, cap)?
                        };
                        let limited =
                            account.daily_tokens.is_some() || account.monthly_tokens.is_some();
                        if r.speech.is_some()
                            || r.realtime.is_some()
                            || r.price_version != tariff.price.version
                            || account.currency != tariff.price.currency
                            || cap > tariff.max_output_tokens
                            || (cap == 0) != (tariff.max_output_tokens == 0)
                            || r.reserved_tokens != if limited { input + cap } else { 0 }
                            || r.reserved_quanta != quanta(max).map_err(|_| invalid())?
                            || (r.outcome == Outcome::Final) != proof.statement.is_some()
                        {
                            return Err(invalid());
                        }
                        if r.outcome == Outcome::Final {
                            if r.usage.input.is_none_or(|n| n > input)
                                || r.usage.output.is_none_or(|n| n > cap)
                            {
                                return Err(invalid());
                            }
                            let usage = crate::billing::BillingRecord {
                                input_tokens: r.usage.input,
                                output_tokens: r.usage.output,
                                cached_input_tokens: r.usage.cached,
                                cache_creation_input_tokens: r.usage.created,
                                provider_details: proof.details.clone(),
                                modality_usage: proof.modalities.clone(),
                                ..Default::default()
                            };
                            let rated = price.settle(&usage, None, max)?.ok_or_else(invalid)?;
                            if rated.statement != proof.statement
                                || Some(rated.peta) != r.charge_peta
                            {
                                return Err(invalid());
                            }
                        }
                    } else if r.rating.is_some() {
                        return Err(invalid());
                    }
                    if (r.model_index & 0x8000_0000 != 0) != r.speech.is_some() {
                        return Err(invalid());
                    }
                    if let Some(e) = &r.speech {
                        let policy = self
                            .speech_books
                            .get(&r.boot)
                            .and_then(|p| p.get((r.model_index & 0x7fff_ffff) as usize))
                            .ok_or_else(invalid)?;
                        let account = self.accounts.get(&r.account_id).ok_or_else(invalid)?;
                        let limited =
                            account.daily_tokens.is_some() || account.monthly_tokens.is_some();
                        let tokens = policy.token_bound()?;
                        let counted = policy.token_priced() && r.outcome == Outcome::Final;
                        if &e.policy != policy
                            || r.realtime.is_some()
                            || r.price_version != policy.pricing.price_version
                            || r.reserved_tokens != if limited { tokens } else { 0 }
                            || r.usage.input.is_some() != counted
                            || r.usage.output.is_some() != counted
                            || r.usage.cached.is_some()
                            || r.usage.created.is_some()
                            || e.usage.coverage_floor == 0
                            || e.usage.coverage_floor > policy.pricing.max_units
                            || e.task_id.len() != 36
                            || !e
                                .task_id
                                .bytes()
                                .all(|b| b.is_ascii_hexdigit() || b == b'-')
                            || r.reserved_quanta
                                != quanta(policy.upper_bound()?).map_err(|_| invalid())?
                            || self
                                .accounts
                                .get(&r.account_id)
                                .is_none_or(|a| a.currency != policy.pricing.currency)
                        {
                            return Err(invalid());
                        }
                        if r.outcome == Outcome::Final {
                            // Terminal tokens are persisted once in the existing usage columns.
                            let mut proof = e.usage.clone();
                            proof.terminal_tokens = r.usage.input.zip(r.usage.output);
                            let charge = policy.settle(&proof)?;
                            if r.charge_peta != Some(charge.peta) || e.statement != charge.statement
                            {
                                return Err(invalid());
                            }
                        } else if r.charge_peta.is_some()
                            || e.statement.is_some()
                            || e.usage.complete
                            || e.usage.final_units.is_some()
                        {
                            return Err(invalid());
                        }
                    }
                    let mut g = *self.grants.get(&r.grant_id).ok_or_else(invalid)?;
                    if g.boot != r.boot || g.account != r.account_id {
                        return Err(invalid());
                    }
                    match r.outcome {
                        Outcome::Unsent => {}
                        Outcome::Unknown => {
                            self.reconciliation.track(r)?;
                            g.unknown = g
                                .unknown
                                .checked_add(r.reserved_quanta)
                                .ok_or_else(invalid)?;
                            g.unknown_tokens = g
                                .unknown_tokens
                                .checked_add(r.reserved_tokens)
                                .ok_or_else(invalid)?;
                        }
                        Outcome::Final => {
                            if let Some(evidence) = &r.realtime {
                                let p = &evidence.policy;
                                if !evidence.complete
                                    || p.price_version != r.price_version
                                    || evidence.completed_responses > p.max_responses
                                    || evidence.observed.input.total()? > p.max_input_tokens
                                    || evidence.observed.output.total()? > p.max_output_tokens
                                    || r.usage.input != Some(evidence.observed.input.total()?)
                                    || r.usage.output != Some(evidence.observed.output.total()?)
                                    || r.usage.cached != Some(evidence.observed.cached.total()?)
                                    || r.charge_peta != Some(p.pricing.cost(&evidence.observed)?)
                                {
                                    return Err(invalid());
                                }
                            }
                            let c = quanta(r.charge_peta.ok_or_else(invalid)?)
                                .map_err(|_| invalid())?;
                            if c > r.reserved_quanta {
                                return Err(invalid());
                            }
                            g.spent = g.spent.checked_add(c).ok_or_else(invalid)?;
                            if g.tokens > 0
                                && r.speech.as_ref().is_none_or(|s| s.policy.token_priced())
                            {
                                g.spent_tokens = g
                                    .spent_tokens
                                    .checked_add(r.usage.total().ok_or_else(invalid)?)
                                    .ok_or_else(invalid)?;
                            }
                        }
                    }
                    if !g.valid_balance() {
                        return Err(invalid());
                    }
                    self.replace_grant(r.grant_id, g);
                }
                self.last_batch = *id;
            }
        }
        Ok(())
    }
    // Apply the same validated transition during live writes and WAL replay.
    // Authorization and evidence still use the individual grants; these indexes
    // only replace the historical scans when checking balances.
    fn replace_grant(&mut self, id: u64, grant: RootGrant) {
        let old = self.grants.insert(id, grant);
        debug_assert!(old.is_none_or(
            |old| (old.account, old.day, old.month) == (grant.account, grant.day, grant.month)
        ));
        let old = old.map(BalanceTotals::grant).unwrap_or_default();
        let new = BalanceTotals::grant(grant);
        if old != new {
            #[cfg(feature = "postgres-ledger")]
            if self.backend.shared() {
                self.dirty.insert(grant.account);
            }
            BalanceTotals::update(&mut self.totals, grant.account, old, new);
            BalanceTotals::update(&mut self.daily, (grant.account, grant.day), old, new);
            BalanceTotals::update(&mut self.monthly, (grant.account, grant.month), old, new);
        }
    }
    fn available(&self, id: u64, day: u64, month: u64) -> Result<(u64, u64, u64)> {
        let a = self
            .accounts
            .get(&id)
            .ok_or_else(|| Error::Config("unknown ledger account".into()))?;
        let account = self.totals.get(&id).copied().unwrap_or_default();
        let day = self.daily.get(&(id, day)).copied().unwrap_or_default();
        let month = self.monthly.get(&(id, month)).copied().unwrap_or_default();
        let narrow = |value| u64::try_from(value).map_err(|_| Error::Limit("ledger overflow"));
        let total = narrow(account.frozen)?;
        let exposure = narrow(account.frozen - account.spent)?;
        let (daily, monthly) = (narrow(day.frozen)?, narrow(month.frozen)?);
        let (dt, mt) = (narrow(day.tokens)?, narrow(month.tokens)?);
        let money = (a.initial_quanta + self.credits.get(&id).copied().unwrap_or_default())
            .saturating_sub(total)
            .min(
                a.daily_spend_quanta
                    .map_or(u64::MAX, |c| c.saturating_sub(daily)),
            )
            .min(
                a.monthly_spend_quanta
                    .map_or(u64::MAX, |c| c.saturating_sub(monthly)),
            )
            .min(a.grant_quanta.saturating_sub(exposure));
        let tokens = a
            .daily_tokens
            .map_or(u64::MAX, |c| c.saturating_sub(dt))
            .min(a.monthly_tokens.map_or(u64::MAX, |c| c.saturating_sub(mt)));
        Ok((money, tokens, exposure))
    }
    fn update_blocked(&self, s: &Shared, index: usize, day: u64, month: u64) {
        let account = &s.accounts[index];
        let id = account.config.id;
        let spent = |totals: Option<&BalanceTotals>| {
            totals.map_or(0, |v| u64::try_from(v.spent).unwrap_or(u64::MAX))
        };
        let (spent, daily, monthly) = (
            spent(self.totals.get(&id)),
            spent(self.daily.get(&(id, day))),
            spent(self.monthly.get(&(id, month))),
        );
        let c = &account.config;
        let funded = c.initial_quanta + self.credits.get(&id).copied().unwrap_or_default();
        let budget = c
            .daily_spend_quanta
            .map_or(u64::MAX, |v| v.saturating_sub(daily))
            .min(
                c.monthly_spend_quanta
                    .map_or(u64::MAX, |v| v.saturating_sub(monthly)),
            );
        account
            .balance_left
            .store(funded.saturating_sub(spent), Release);
        account.budget_left.store(budget, Release);
    }
    fn allocate(
        &mut self,
        s: &Shared,
        index: usize,
        need: u64,
        token_need: u64,
    ) -> Result<Option<Arc<Grant>>> {
        let a = &s.accounts[index].config;
        let (day, month) = day_month();
        self.begin()?;
        let (mut money, mut tokens, _) = self.available(a.id, day, month)?;
        if let Some(db) = self.backend.config() {
            money = money.min(db.lease_quanta.max(need));
            tokens = tokens.min(db.lease_tokens.max(token_need));
        }
        let unit_price = s
            .config
            .speech_models
            .iter()
            .any(|p| p.pricing.currency == a.currency && !p.token_priced())
            || s.config.video_models.iter().any(|m| {
                m.pricing.currency == a.currency
                    && m.pricing
                        .tariff
                        .as_ref()
                        .is_none_or(|t| t.price.profile != super::Profile::VideoTokens)
            });
        if money == 0 || tokens == 0 && !unit_price {
            self.finish_read()?;
            return Ok(None);
        }
        let token_limited = a.daily_tokens.is_some() || a.monthly_tokens.is_some();
        let tokens = if token_limited { tokens } else { 0 };
        let id = self.next_grant;
        self.append(&Event::Grant {
            id,
            boot: s.boot,
            account: a.id,
            day,
            month,
            money,
            tokens,
        })?;
        self.file.sync_all()?;
        Ok(Some(Arc::new(Grant {
            id,
            index,
            account: a.id,
            day,
            month,
            money: AtomicU64::new(money),
            tokens: AtomicU64::new(tokens),
            token_limited,
            retired: AtomicBool::new(false),
            active: AtomicUsize::new(0),
        })))
    }
}
fn writer(s: Arc<Shared>, ready: std::sync::mpsc::SyncSender<Result<()>>, database: Database) {
    let mut ledger = match Ledger::open_with(&s.config, database) {
        Ok(l) => l,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    if let Err(e) = ledger
        .append(&Event::PriceBook {
            boot: s.boot,
            models: s.config.models.clone(),
            tariffs: s.config.tariffs.clone(),
            speech_models: s.config.speech_models.clone(),
            video_models: s
                .config
                .video_models
                .iter()
                .filter(|m| m.pricing.tariff.is_some())
                .cloned()
                .collect(),
        })
        .and_then(|_| ledger.file.sync_all().map_err(Error::from))
    {
        let _ = ready.send(Err(e));
        return;
    }
    let mut grants = HashMap::<u64, Arc<Grant>>::new();
    for i in 0..s.accounts.len() {
        if !s.config.prewarm_accounts.contains(&s.accounts[i].config.id) {
            continue;
        }
        match ledger.allocate(&s, i, 0, 0) {
            Ok(Some(g)) => {
                grants.insert(g.id, g.clone());
                s.accounts[i].current.store(Some(g));
            }
            Ok(None) => {}
            Err(e) => {
                let _ = ready.send(Err(e));
                return;
            }
        }
    }
    let mut next_check = std::time::Instant::now();
    s.unknown
        .store(ledger.reconciliation.unknown_count(), Release);
    let tasks = ledger.video_jobs.len() as u64;
    let settled = ledger
        .video_jobs
        .values()
        .filter(|j| j.charge_peta.is_some())
        .count() as u64;
    s.video_tasks.store(tasks, Relaxed);
    s.video_settled.store(settled, Relaxed);
    s.video_unsettled.store(tasks - settled, Relaxed);
    s.healthy.store(true, Release);
    if ready.send(Ok(())).is_err() {
        return;
    }
    // Itemized statements contain up to twelve bounded lines per request.
    let batch_cap = if s.config.tariffs.is_empty()
        && s.config.speech_models.iter().all(|m| m.tariff.is_none())
    {
        s.config.batch_records
    } else {
        s.config.batch_records.min(128)
    };
    let mut batch = Vec::with_capacity(batch_cap);
    loop {
        batch.clear();
        while batch.len() < batch_cap {
            match s.queue.pop() {
                Some(r) => batch.push(r),
                None => break,
            }
        }
        let result = (|| -> Result<()> {
            for _ in 0..s.config.batch_records {
                let Some(command) = s.video_queue.pop() else {
                    break;
                };
                ledger.begin()?;
                if ledger.backend.shared() {
                    let tasks = ledger.video_jobs.len() as u64;
                    s.video_tasks.store(tasks, Relaxed);
                    s.video_unsettled
                        .store(tasks - ledger.video_settled, Relaxed);
                    s.video_settled.store(ledger.video_settled, Relaxed);
                }
                ledger.process_video(command, &s, &grants)?;
                ledger.finish_read()?;
            }
            if !batch.is_empty() {
                #[cfg(test)]
                if s.fail_flush.swap(false, Relaxed) {
                    return Err(Error::Config("injected writer failure".into()));
                }
                ledger.stage_batch(&batch)?;
                ledger.begin()?;
                let event = Event::Batch {
                    id: ledger
                        .last_batch
                        .checked_add(1)
                        .ok_or(Error::Limit("ledger batch sequence exhausted"))?,
                    records: std::mem::take(&mut batch),
                };
                ledger.append(&event)?;
                ledger.ack_batch()?;
                s.unknown
                    .store(ledger.reconciliation.unknown_count(), Release);
                if let Event::Batch { records, .. } = event {
                    for r in &records {
                        if let Some(g) = grants.get(&r.grant_id) {
                            let (money, tokens) = match r.outcome {
                                Outcome::Unsent => (r.reserved_quanta, r.reserved_tokens),
                                Outcome::Unknown => (0, 0),
                                Outcome::Final => {
                                    s.settled.fetch_add(1, Relaxed);
                                    (
                                        r.reserved_quanta
                                            - quanta(r.charge_peta.expect("validated"))
                                                .map_err(|_| Error::Busy)?,
                                        if g.token_limited && r.reserved_tokens != 0 {
                                            r.reserved_tokens - r.usage.total().expect("validated")
                                        } else {
                                            0
                                        },
                                    )
                                }
                            };
                            g.money.fetch_add(money, Relaxed);
                            g.tokens.fetch_add(tokens, Relaxed);
                            g.active.fetch_sub(1, Release);
                        }
                        s.pending.fetch_sub(1, Release);
                    }
                    batch = records;
                }
            }
            let mut resolved_local = false;
            if let Some(path) = &s.config.reconciliation_file
                && (ledger.backend.shared() || ledger.reconciliation.pending_count() > 0)
                && std::time::Instant::now() >= next_check
            {
                let (resolved, paid) = ledger.reconcile(path)?;
                resolved_local = resolved > 0 && !ledger.backend.shared();
                s.settled.fetch_add(paid, Relaxed);
                next_check = std::time::Instant::now() + Duration::from_secs(1);
            }
            let stopping = s.stop.load(Acquire);
            let (day, month) = day_month();
            for g in grants.values() {
                if g.retired.load(Acquire) {
                    continue;
                }
                // Local grants take the entire remaining token budget. A resolution
                // can release part of that budget at the root. Reissue it using
                // Return + Grant, which old local readers can also replay. Check
                // again on demand for late returns from still-running requests.
                let expired = g.day != day || g.month != month;
                let account = &s.accounts[g.index];
                let reissue = !s.shared_balance
                    && !stopping
                    && !expired
                    && g.token_limited
                    && (resolved_local
                        || (account.queued.load(Acquire)
                            && account.needed_tokens.load(Relaxed) > g.tokens.load(Relaxed)))
                    && ledger.available(g.account, day, month)?.1 > 0;
                if stopping || expired || reissue {
                    g.retired.store(true, Release);
                    account.current.store(None);
                    if reissue {
                        request_refill(&s, g.index, 1);
                    }
                }
            }
            // Only known free credits are returned. Old-boot grants are NEVER reclaimed here.
            for g in grants.values() {
                if g.retired.load(Acquire) {
                    let money = g.money.swap(0, Relaxed);
                    let tokens = g.tokens.swap(0, Relaxed);
                    if money > 0 || tokens > 0 {
                        ledger.append(&Event::Return {
                            id: g.id,
                            money,
                            tokens,
                        })?;
                        ledger.file.sync_all()?;
                    }
                }
            }
            if !stopping {
                for _ in 0..s.config.batch_records {
                    let Some(index) = s.refills.pop() else { break };
                    let account = &s.accounts[index];
                    // Consume the hints even if this refill cannot be funded. A large
                    // rejected request must not set a permanent minimum for this account.
                    account.queued.swap(false, AcqRel);
                    let need = account.needed.swap(0, AcqRel);
                    let requested_tokens = account.needed_tokens.swap(0, AcqRel);
                    ledger.begin()?;
                    ledger.update_blocked(&s, index, day, month);
                    if let Some(g) = account.current.load_full() {
                        let pool = g.money.load(Relaxed);
                        let token_need = if g.token_limited && ledger.backend.shared() {
                            requested_tokens.saturating_sub(g.tokens.load(Relaxed))
                        } else {
                            0
                        };
                        let deficit = need.saturating_sub(pool);
                        if deficit > 0 || token_need > 0 {
                            let (available, remaining, _) =
                                ledger.available(g.account, day, month)?;
                            if available >= deficit && remaining >= token_need {
                                let (money, tokens) = match ledger.backend.config() {
                                    Some(db) => (
                                        if deficit > 0 {
                                            available.min(db.lease_quanta.max(deficit))
                                        } else {
                                            0
                                        },
                                        if token_need > 0 {
                                            remaining.min(db.lease_tokens.max(token_need))
                                        } else {
                                            0
                                        },
                                    ),
                                    None => (available, 0),
                                };
                                ledger.append(&Event::Topup {
                                    id: g.id,
                                    money,
                                    tokens,
                                })?;
                                ledger.file.sync_all()?;
                                g.money.fetch_add(money, Release);
                                g.tokens.fetch_add(tokens, Release);
                            }
                        }
                    } else if grants
                        .values()
                        .filter(|g| g.account == account.config.id)
                        .count()
                        < 8
                        && let Some(g) = ledger.allocate(&s, index, need, requested_tokens)?
                    {
                        grants.insert(g.id, g.clone());
                        account.current.store(Some(g));
                    }
                    ledger.finish_read()?;
                }
            }
            s.unknown
                .store(ledger.reconciliation.unknown_count(), Release);
            grants.retain(|id, g| {
                !(g.retired.load(Acquire)
                    && g.active.load(Acquire) == 0
                    && Arc::strong_count(g) == 1
                    && ledger.grants.get(id).is_some_and(|r| {
                        r.money - r.returned - r.spent == r.unknown
                            && r.tokens - r.returned_tokens - r.spent_tokens == r.unknown_tokens
                    }))
            });
            Ok(())
        })();
        if result.is_err() {
            s.healthy.store(false, Release);
            return;
        }
        if s.stop.load(Acquire) && s.pending.load(Acquire) & PENDING_MASK == 0 {
            // Admission is sealed and every admitted slot has a durable completion.
            // Unused TLS slices may still exist: reclaim from ledger evidence, not stale RAM.
            for g in grants.values() {
                if ledger.begin().is_err() {
                    s.healthy.store(false, Release);
                    return;
                }
                if let Some(root) = ledger.grants.get(&g.id) {
                    let money = root.money - root.returned - root.spent - root.unknown;
                    let tokens = root.tokens
                        - root.returned_tokens
                        - root.spent_tokens
                        - root.unknown_tokens;
                    if (money > 0 || tokens > 0)
                        && ledger
                            .append(&Event::Return {
                                id: g.id,
                                money,
                                tokens,
                            })
                            .is_err()
                    {
                        s.healthy.store(false, Release);
                        return;
                    }
                }
                if ledger.finish_read().is_err() {
                    s.healthy.store(false, Release);
                    return;
                }
            }
            if ledger.file.sync_all().is_err() {
                s.healthy.store(false, Release);
            }
            return;
        }
        if s.queue.is_empty() && s.video_queue.is_empty() {
            thread::park_timeout(Duration::from_millis(s.config.flush_interval_ms));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    static TEMP: AtomicU64 = AtomicU64::new(0);
    pub(super) fn config() -> AccountingConfig {
        AccountingConfig {
            reconciliation_file: None,
            speech_models: vec![],
            video_models: vec![],
            tariffs: Vec::new(),
            max_video_tasks: 100_000,
            prewarm_accounts: vec![1],
            journal: std::env::temp_dir().join(format!(
                "restai-ledger-unit-{}-{}.jsonl",
                std::process::id(),
                TEMP.fetch_add(1, Relaxed)
            )),
            accounts: vec![AccountConfig {
                id: 1,
                currency: "USD".into(),
                initial_quanta: 1000,
                grant_quanta: 100,
                daily_spend_quanta: None,
                monthly_spend_quanta: None,
                daily_tokens: None,
                monthly_tokens: None,
            }],
            models: vec![],
            max_pending: 8,
            batch_records: 8,
            flush_interval_ms: 1,
            credit_block_requests: 1,
        }
    }
    fn wait(mut f: impl FnMut() -> bool) {
        let start = std::time::Instant::now();
        while !f() {
            assert!(start.elapsed() < Duration::from_secs(3));
            thread::sleep(Duration::from_millis(1));
        }
    }
    #[test]
    fn indexed_balances_match_live_transitions_and_wal_replay() {
        let mut c = config();
        let a = &mut c.accounts[0];
        a.daily_spend_quanta = Some(80);
        a.monthly_spend_quanta = Some(150);
        a.daily_tokens = Some(100);
        a.monthly_tokens = Some(200);
        let other = AccountConfig { id: 2, ..a.clone() };
        c.accounts.push(other);
        let boot = [1; 16];
        let done = CompletionRecord {
            reconcile_output_cap: None,
            funded_input: None,
            rating: None,
            realtime: None,
            speech: None,
            boot,
            sequence: 1,
            grant_id: 1,
            tenant_id: 1,
            credential_id: 1,
            account_id: 1,
            model_index: 0,
            price_version: 1,
            reserved_quanta: 20,
            reserved_tokens: 10,
            charge_peta: Some(20 * QUANTUM),
            usage: TokenCounts {
                input: Some(3),
                output: Some(7),
                ..Default::default()
            },
            outcome: Outcome::Final,
        };
        let unknown = CompletionRecord {
            sequence: 2,
            reserved_quanta: 5,
            reserved_tokens: 4,
            charge_peta: None,
            usage: TokenCounts::default(),
            outcome: Outcome::Unknown,
            ..done.clone()
        };
        let mut ledger = Ledger::open(&c).unwrap();
        let completion = Event::Batch {
            id: 1,
            records: vec![done, unknown],
        };
        for e in [
            Event::Grant {
                id: 1,
                boot,
                account: 1,
                day: 10,
                month: 1,
                money: 40,
                tokens: 60,
            },
            Event::Topup {
                id: 1,
                money: 10,
                tokens: 0,
            },
            completion,
            Event::Return {
                id: 1,
                money: 20,
                tokens: 30,
            },
            Event::Grant {
                id: 2,
                boot,
                account: 1,
                day: 11,
                month: 1,
                money: 30,
                tokens: 80,
            },
            Event::Batch {
                id: 1,
                records: Vec::new(),
            }, // replayed completion is idempotent
        ] {
            ledger.append(&e).unwrap();
        }
        let assert_balances = |l: &Ledger| {
            assert_eq!(l.available(1, 10, 1).unwrap(), (50, 70, 40));
            assert_eq!(l.available(1, 11, 1).unwrap(), (50, 20, 40));
            assert_eq!(l.available(1, 31, 2).unwrap(), (60, 100, 40));
            assert_eq!(l.available(2, 10, 1).unwrap(), (80, 100, 0));
            assert_eq!(l.totals[&1].spent, 20);
        };
        assert_balances(&ledger);
        assert!(
            ledger
                .apply(&Event::Return {
                    id: 1,
                    money: 6,
                    tokens: 0
                })
                .is_err()
        );
        assert_balances(&ledger);
        drop(ledger);
        let reopened = Ledger::open(&c).unwrap();
        assert_balances(&reopened);
        drop(reopened);
        std::fs::remove_file(c.journal).unwrap();
    }
    fn text_price() -> super::super::ModelConfig {
        serde_json::from_value(serde_json::json!({
            "model":"text","price_version":1,"max_input_tokens":10,"max_output_tokens":5,
            "pricing":{"currency":"USD","input_per_million":"0.001","output_per_million":"0.002"}
        }))
        .unwrap()
    }

    #[test]
    fn legacy_same_version_edits_replay_but_only_the_last_definition_can_restart() {
        let mut cfg = config();
        cfg.models.push(text_price());
        let mut ledger = Ledger::open(&cfg).unwrap();
        // Reproduce a journal written before local model versions were checked.
        for (boot, rate) in [(1, "0.001"), (2, "0.003")] {
            cfg.models[0].pricing.input_per_million = Some(rate.into());
            ledger
                .append(&Event::PriceBook {
                    boot: [boot; 16],
                    models: cfg.models.clone(),
                    tariffs: vec![],
                    speech_models: vec![],
                    video_models: vec![],
                })
                .unwrap();
        }
        drop(ledger);
        let before = std::fs::read(&cfg.journal).unwrap();
        drop(Ledger::open(&cfg).unwrap());
        cfg.models[0] = text_price();
        assert!(Ledger::open(&cfg).is_err());
        assert_eq!(before, std::fs::read(&cfg.journal).unwrap());
        std::fs::remove_file(cfg.journal).unwrap();
    }

    #[test]
    fn partial_resolution_and_late_release_restore_only_unused_monthly_tokens() {
        let mut cfg = config();
        cfg.accounts[0].monthly_tokens = Some(30);
        cfg.models.push(text_price());
        let path = cfg.journal.with_extension("receipts");
        cfg.reconciliation_file = Some(path.clone());
        let a = Accounting::start(&cfg).unwrap();
        let mut unknown = a.reserve(0, 20 * QUANTUM, 15).unwrap();
        let in_flight = a.reserve(0, 20 * QUANTUM, 15).unwrap();
        unknown.record_mut().reconcile_output_cap = Some(5);
        unknown.record_mut().price_version = 1;
        unknown.dispatched();
        let proof = serde_json::json!([{
            "event_id": unknown.correlation().unwrap(), "receipt_id": "partial",
            "grant_id": unknown.grant.id, "account_id": 1, "model": "text",
            "currency": "USD", "price_version": 1,
            "result": {"outcome":"FINAL","input":4,"output":2,"total":6,"cached":0,"created":0}
        }]);
        drop(unknown);
        wait(|| a.status().unknown == 1);
        std::fs::write(&path, proof.to_string()).unwrap();
        wait(|| a.status().unknown == 0);
        assert_eq!(a.status().settled, 1);
        assert!(a.reserve(0, 20 * QUANTUM, 10).is_err());
        // The outstanding request belongs to the old grant. Its unused tokens
        // must combine with the nine just released by the receipt.
        drop(in_flight);
        wait(|| a.reserve(0, 20 * QUANTUM, 24).is_ok());
        wait(|| a.status().pending == 0);
        assert!(a.reserve(0, 20 * QUANTUM, 25).is_err());
        a.stop();
        wait(|| a.status().closed);
        assert!(a.status().healthy);
        wait(|| !cfg.journal.with_extension("accounting.lock").exists());
        let mut ledger = Ledger::open(&cfg).unwrap();
        let (day, month) = day_month();
        assert_eq!(ledger.reconcile(&path).unwrap(), (0, 0));
        assert_eq!(ledger.available(1, day, month).unwrap(), (100, 24, 0));
        assert_eq!(ledger.totals[&1].spent, 8);
        drop(ledger);
        std::fs::remove_file(path).unwrap();
        std::fs::remove_file(cfg.journal).unwrap();
    }

    #[test]
    fn reconciliation_conserves_grant_and_period_limits_across_wal_replay() {
        use serde_json::json;
        let mut cfg = config();
        cfg.accounts[0].daily_tokens = Some(100);
        cfg.accounts[0].monthly_spend_quanta = Some(100);
        let mut ledger = Ledger::open(&cfg).unwrap();
        let boot = [1; 16];
        ledger
            .append(&Event::PriceBook {
                boot,
                models: vec![text_price()],
                tariffs: vec![],
                speech_models: vec![],
                video_models: vec![],
            })
            .unwrap();
        ledger
            .append(&Event::Grant {
                id: 1,
                boot,
                account: 1,
                day: 1,
                month: 1,
                money: 40,
                tokens: 30,
            })
            .unwrap();
        let record = |sequence| CompletionRecord {
            reconcile_output_cap: Some(5),
            funded_input: None,
            rating: None,
            realtime: None,
            speech: None,
            boot,
            sequence,
            grant_id: 1,
            tenant_id: 1,
            credential_id: 1,
            account_id: 1,
            model_index: 0,
            price_version: 1,
            reserved_quanta: 20,
            reserved_tokens: 15,
            charge_peta: None,
            usage: TokenCounts::default(),
            outcome: Outcome::Unknown,
        };
        ledger
            .append(&Event::Batch {
                id: 1,
                records: vec![record(1), record(2)],
            })
            .unwrap();
        let path = cfg.journal.with_extension("receipts");
        let proof = |seq, id: &str, result| {
            json!({
                "event_id":format!("{:032x}:{}",u128::from_be_bytes(boot),seq),
                "receipt_id":id,"grant_id":1,"account_id":1,"model":"text","currency":"USD","price_version":1,"result":result
            })
        };
        let publish = |rows| std::fs::write(&path, serde_json::to_vec(&rows).unwrap()).unwrap();
        let paid = proof(
            1,
            "a",
            json!({"outcome":"FINAL","input":4,"output":2,"total":6,"cached":0,"created":0}),
        );
        let release = json!({"outcome":"UNSENT"});
        for page in [
            json!([paid, proof(1, "b", release.clone())]),
            json!([paid, proof(2, "a", release.clone())]),
            json!([proof(1, "a", json!({"outcome":"UNSENT","input":1}))]),
            json!([proof(
                1,
                "a",
                json!({"outcome":"FINAL","input":4,"output":2,"total":5,"cached":0,"created":0})
            )]),
        ] {
            publish(page);
            assert_eq!(ledger.reconcile(&path).unwrap(), (0, 0));
            assert_eq!(ledger.available(1, 1, 1).unwrap(), (60, 70, 40));
        }
        publish(json!([paid]));
        assert_eq!(ledger.reconcile(&path).unwrap(), (1, 1));
        assert_eq!(ledger.reconcile(&path).unwrap(), (0, 0));
        assert_eq!(ledger.available(1, 1, 1).unwrap(), (72, 79, 20));
        drop(ledger);
        let mut ledger = Ledger::open(&cfg).unwrap();
        publish(json!([proof(2, "a", release.clone())]));
        assert_eq!(ledger.reconcile(&path).unwrap(), (0, 0));
        publish(json!([proof(2, "b", release)]));
        assert_eq!(ledger.reconcile(&path).unwrap(), (1, 0));
        drop(ledger);
        let ledger = Ledger::open(&cfg).unwrap();
        assert_eq!(ledger.available(1, 1, 1).unwrap(), (92, 94, 0));
        let g = ledger.grants[&1];
        assert_eq!(
            (g.spent, g.returned, g.spent_tokens, g.returned_tokens),
            (8, 32, 6, 24)
        );
        assert_eq!((g.unknown, g.unknown_tokens), (0, 0));
        drop(ledger);
        std::fs::remove_file(path).unwrap();
        std::fs::remove_file(cfg.journal).unwrap();
    }
    #[test]
    fn cached_tokens_do_not_block_a_money_refill() {
        let mut c = config();
        c.accounts[0].daily_tokens = Some(20);
        c.credit_block_requests = 2;
        let a = Accounting::start(&c).unwrap();
        let mut r = a.reserve(0, 80 * QUANTUM, 10).unwrap();
        r.dispatched();
        r.final_usage(
            TokenCounts {
                input: Some(10),
                output: Some(0),
                ..Default::default()
            },
            80 * QUANTUM,
        )
        .unwrap();
        drop(r);
        wait(|| a.status().pending == 0);
        wait(|| a.reserve(0, 80 * QUANTUM, 10).is_ok());
        a.stop();
        wait(|| a.status().closed);
        assert!(a.status().healthy);
    }
    #[test]
    fn rejected_refill_does_not_block_a_smaller_request() {
        let mut c = config();
        c.accounts[0].initial_quanta = 150;
        let a = Accounting::start(&c).unwrap();
        let mut r = a.reserve(0, 80 * QUANTUM, 1).unwrap();
        r.dispatched();
        r.final_usage(
            TokenCounts {
                input: Some(1),
                output: Some(0),
                ..Default::default()
            },
            80 * QUANTUM,
        )
        .unwrap();
        drop(r);
        wait(|| a.status().pending == 0);
        assert!(a.reserve(0, 100 * QUANTUM, 1).is_err());
        wait(|| {
            matches!(
                a.reserve(0, 100 * QUANTUM, 1),
                Err(Rejection::InsufficientBalance)
            )
        });
        wait(|| match a.reserve(0, 60 * QUANTUM, 1) {
            Ok(_) => true,
            Err(Rejection::GrantNotReady) => false,
            Err(e) => panic!("unexpected rejection: {e:?}"),
        });
        wait(|| a.status().pending == 0);
        assert!(a.reserve(0, 71 * QUANTUM, 1).is_err());
        a.stop();
        wait(|| a.status().closed);
        assert!(a.status().healthy);
    }
    #[test]
    fn precision_and_conservative_rounding() {
        for n in 0..10000u128 {
            let q = quanta(n * 1234567).unwrap();
            assert!(u128::from(q) * QUANTUM >= n * 1234567);
            assert!(u128::from(q) * QUANTUM - n * 1234567 < QUANTUM);
        }
    }
    #[test]
    fn memory_record_is_bounded() {
        assert!(std::mem::size_of::<CompletionRecord>() <= 256);
    }
    #[test]
    fn exclusive_journal_and_unknown_hold_survive_new_boot() {
        let c = config();
        let a = Accounting::start(&c).unwrap();
        assert!(Accounting::start(&c).is_err());
        let boot = a.status().boot;
        let mut r = a.reserve(0, 90 * QUANTUM, 10).unwrap();
        r.dispatched();
        drop(r);
        wait(|| a.status().pending == 0);
        assert_eq!(a.status().unknown, 1);
        drop(a);
        wait(|| !c.journal.with_extension("accounting.lock").exists());
        let b = Accounting::start(&c).unwrap();
        assert_ne!(b.status().boot, boot);
        assert_eq!(b.status().unknown, 1);
        assert!(b.reserve(0, 11 * QUANTUM, 1).is_err());
        assert!(b.reserve(0, 10 * QUANTUM, 1).is_ok());
        drop(b);
    }
    #[test]
    fn unsent_refund_and_persisted_final_charge() {
        let c = config();
        let a = Accounting::start(&c).unwrap();
        drop(a.reserve(0, 100 * QUANTUM, 1).unwrap());
        wait(|| a.status().pending == 0);
        let mut r = a.reserve(0, 100 * QUANTUM, 1).unwrap();
        r.dispatched();
        r.final_usage(
            TokenCounts {
                input: Some(1),
                output: Some(0),
                ..Default::default()
            },
            7 * QUANTUM,
        )
        .unwrap();
        drop(r);
        wait(|| a.status().pending == 0);
        let text = std::fs::read_to_string(&c.journal).unwrap();
        assert!(text.contains("\"charge_peta\":\"7000000\""));
        assert_eq!(a.status().settled, 1);
    }
    #[test]
    fn stopping_seals_slots_for_already_prechecked_admissions() {
        let c = config();
        let a = Accounting::start(&c).unwrap();
        let reservation = a.reserve(0, 100 * QUANTUM, 1).unwrap();
        // Simulate a second caller passing the early check and loading the old
        // slot count, then pausing while shutdown seals the same atomic word.
        assert!(a.shared.healthy.load(Acquire));
        assert!(!a.shared.stop.load(Acquire));
        let stale_pending = a.shared.pending.load(Relaxed);
        a.stop();
        a.stop(); // Sealing is idempotent and does not change the pending count.
        assert!(
            a.shared
                .pending
                .compare_exchange(stale_pending, stale_pending + 1, Relaxed, Relaxed)
                .is_err()
        );
        assert!(matches!(
            reserve_completion_slot(&a.shared),
            Err(Rejection::Unavailable)
        ));
        assert_eq!(a.status().pending, 1);
        assert!(!a.status().closed);
        drop(reservation);
        wait(|| a.status().closed);
        assert_eq!(a.status().pending, 0);
        assert!(a.status().healthy);
        assert!(matches!(
            reserve_completion_slot(&a.shared),
            Err(Rejection::Unavailable)
        ));
        // A graceful restart may reuse returned funds, but the old TLS cache
        // must never be able to reserve those same funds again.
        let b = Accounting::start(&c).unwrap();
        assert!(b.reserve(0, 100 * QUANTUM, 1).is_ok());
        assert!(matches!(
            a.reserve(0, QUANTUM, 1),
            Err(Rejection::Unavailable)
        ));
    }
    #[test]
    fn concurrent_stop_drains_all_admitted_slots() {
        let c = config();
        let a = Accounting::start(&c).unwrap();
        let first = a.reserve(0, QUANTUM, 1).unwrap();
        let barrier = std::sync::Barrier::new(9);
        thread::scope(|scope| {
            for _ in 0..8 {
                let a = &a;
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    for _ in 0..128 {
                        if let Ok(r) = a.reserve(0, QUANTUM, 1) {
                            drop(r);
                        }
                    }
                });
            }
            barrier.wait();
            a.stop();
        });
        // Hold one admitted slot across stop, so writer shutdown cannot race
        // ahead of this assertion even if no other thread wins admission.
        assert!(a.status().pending >= 1);
        assert!(!a.status().closed);
        drop(first);
        wait(|| a.status().closed);
        assert_eq!(a.status().pending, 0);
        assert!(a.status().healthy);
    }
    #[test]
    fn torn_journal_fails_closed() {
        let c = config();
        std::fs::write(&c.journal, b"{\"event\":").unwrap();
        assert!(Accounting::start(&c).is_err());
    }
}

#[cfg(test)]
mod recovery_tests {
    use super::*;
    static TEMP: AtomicU64 = AtomicU64::new(0);
    fn config() -> AccountingConfig {
        AccountingConfig {
            reconciliation_file: None,
            speech_models: vec![],
            video_models: vec![],
            tariffs: Vec::new(),
            max_video_tasks: 100_000,
            prewarm_accounts: vec![1],
            journal: std::env::temp_dir().join(format!(
                "restai-recovery-{}-{}.jsonl",
                std::process::id(),
                TEMP.fetch_add(1, Relaxed)
            )),
            accounts: vec![AccountConfig {
                id: 1,
                currency: "USD".into(),
                initial_quanta: 1000,
                grant_quanta: 100,
                daily_spend_quanta: None,
                monthly_spend_quanta: None,
                daily_tokens: None,
                monthly_tokens: None,
            }],
            models: vec![],
            max_pending: 128,
            batch_records: 128,
            flush_interval_ms: 1,
            credit_block_requests: 1,
        }
    }
    fn wait(mut f: impl FnMut() -> bool) {
        let start = std::time::Instant::now();
        while !f() {
            assert!(start.elapsed() < Duration::from_secs(3));
            thread::sleep(Duration::from_millis(1));
        }
    }
    #[test]
    fn spent_grants_refill_without_reusing_or_rotating_identity() {
        let c = config();
        let a = Accounting::start(&c).unwrap();
        for _ in 0..30 {
            let mut reservation = None;
            wait(|| match a.reserve(0, 10 * QUANTUM, 1) {
                Ok(r) => {
                    reservation = Some(r);
                    true
                }
                Err(Rejection::GrantNotReady) => false,
                Err(e) => panic!("{e:?}"),
            });
            let mut r = reservation.unwrap();
            r.dispatched();
            r.final_usage(
                TokenCounts {
                    input: Some(1),
                    output: Some(0),
                    ..Default::default()
                },
                10 * QUANTUM,
            )
            .unwrap();
            drop(r);
            wait(|| a.status().pending == 0);
        }
        let log = std::fs::read_to_string(&c.journal).unwrap();
        assert_eq!(log.matches("\"event\":\"Grant\"").count(), 1);
        assert!(log.matches("\"event\":\"Topup\"").count() >= 2);
        assert_eq!(a.status().settled, 30);
    }
    #[test]
    fn multiple_threads_cannot_duplicate_account_grants() {
        let c = config();
        let a = Accounting::start(&c).unwrap();
        let successes = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..32 {
                let a = &a;
                let successes = &successes;
                scope.spawn(move || {
                    if let Ok(mut r) = a.reserve(0, 10 * QUANTUM, 1) {
                        r.dispatched();
                        successes.fetch_add(1, Relaxed);
                    }
                });
            }
        });
        wait(|| a.status().pending == 0);
        assert!(successes.load(Relaxed) <= 10);
        assert_eq!(a.status().unknown, successes.load(Relaxed) as u64);
    }
    #[test]
    fn writer_failure_stops_paid_admission_and_preserves_exposure() {
        let c = config();
        let a = Accounting::start(&c).unwrap();
        let mut r = a.reserve(0, 10 * QUANTUM, 1).unwrap();
        r.dispatched();
        a.shared.fail_flush.store(true, Relaxed);
        drop(r);
        wait(|| !a.status().healthy);
        assert!(matches!(
            a.reserve(0, QUANTUM, 1),
            Err(Rejection::Unavailable)
        ));
        assert_eq!(a.status().pending, 1);
    }
    #[test]
    fn unknown_money_is_not_released_by_period_rollover() {
        let c = config();
        let mut l = Ledger::open(&c).unwrap();
        l.append(&Event::Grant {
            id: 1,
            boot: [1; 16],
            account: 1,
            day: 0,
            month: 0,
            money: 100,
            tokens: 0,
        })
        .unwrap();
        assert_eq!(l.available(1, 1, 1).unwrap().0, 0);
    }
    #[test]
    #[ignore = "subprocess helper, invoked only by parent crash-recovery test"]
    fn crash_writer_child() {
        let path =
            std::env::var_os("RESTAI_TEST_CRASH_JOURNAL").expect("parent must supply test journal");
        let mut c = config();
        c.journal = path.into();
        let a = Accounting::start(&c).unwrap();
        let mut r = a.reserve(0, 90 * QUANTUM, 1).unwrap();
        r.dispatched();
        std::mem::forget(r);
        std::mem::forget(a);
        std::process::exit(0);
    }
    #[test]
    fn process_exit_with_unreported_usage_quarantines_old_boot_grant() {
        let c = config();
        let module = module_path!()
            .split_once("::")
            .expect("crate-qualified module")
            .1;
        let test = format!("{module}::crash_writer_child");
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test.as_str(), "--ignored", "--nocapture"])
            .env("RESTAI_TEST_CRASH_JOURNAL", &c.journal)
            .spawn()
            .unwrap();
        let pid = child.id();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        let lock = c.journal.with_extension("accounting.lock");
        assert_eq!(
            std::fs::read_to_string(&lock).unwrap().trim(),
            pid.to_string()
        );
        // Only this parent test removes the stale lock after joining its known child.
        std::fs::remove_file(lock).unwrap();
        let a = Accounting::start(&c).unwrap();
        assert!(matches!(
            a.reserve(0, QUANTUM, 1),
            Err(Rejection::GrantNotReady)
        ));
    }
}
