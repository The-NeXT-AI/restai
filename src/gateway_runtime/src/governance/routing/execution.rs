//! Compiled model/deployment selection. No locks, allocation or I/O in selection.
//! Fallback is BEFORE dispatch only: an ambiguous paid request is never replayed.
use crate::{
    Error, Result,
    access::{Gcra, RateConfig},
    config::{Config, Route},
    plugin::Registry,
};
use serde::Serialize;
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed},
    },
    time::Instant,
};

use super::{
    Candidate, DeploymentConfig, DeploymentSelector, DeploymentTokenLimit, QuotaConfig,
    RoutingConfig,
};

struct QuotaState {
    config: QuotaConfig,
    epoch: Instant,
    inflight: AtomicUsize,
    rate: Option<Gcra>,
    tokens: Option<crate::access::limits::TokenWindow>,
}
struct QuotaPermit(Arc<QuotaState>);
impl Drop for QuotaPermit {
    fn drop(&mut self) {
        self.0.inflight.fetch_sub(1, Relaxed);
    }
}
impl QuotaState {
    fn now(&self) -> u64 {
        self.epoch
            .elapsed()
            .as_nanos()
            .min(u128::from(u64::MAX - 2)) as u64
            + 2
    }
    fn acquire(self: &Arc<Self>) -> Option<QuotaPermit> {
        let mut used = self.inflight.load(Relaxed);
        for _ in 0..16 {
            if used >= self.config.max_inflight {
                return None;
            }
            match self
                .inflight
                .compare_exchange_weak(used, used + 1, Relaxed, Relaxed)
            {
                Ok(_) => return Some(QuotaPermit(self.clone())),
                Err(v) => used = v,
            }
        }
        None
    }
}
#[derive(Debug, Clone, Serialize)]
pub struct DeploymentStatus {
    pub id: String,
    pub inflight: usize,
    pub circuit: &'static str,
    pub failures: u64,
    pub dispatched: u64,
    pub rejected: u64,
}
pub(crate) struct State {
    id: Arc<str>,
    epoch: Instant,
    inflight: AtomicUsize,
    // 0 = closed, 1 = one half-open probe, >=2 = monotonic reopen deadline.
    gate: AtomicU64,
    failures: AtomicU64,
    dispatched: AtomicU64,
    rejected: AtomicU64,
    consecutive: AtomicU64,
    rate: Option<Gcra>,
    rate_config: Option<RateConfig>,
    tokens: Option<crate::access::limits::TokenWindow>,
    token_config: Option<DeploymentTokenLimit>,
    quota: Option<Arc<QuotaState>>,
}
impl State {
    fn now(&self) -> u64 {
        self.epoch
            .elapsed()
            .as_nanos()
            .min(u128::from(u64::MAX - 2)) as u64
            + 2
    }
    fn status(&self) -> DeploymentStatus {
        let gate = self.gate.load(Relaxed);
        DeploymentStatus {
            id: self.id.to_string(),
            inflight: self.inflight.load(Relaxed),
            circuit: if gate == 0 {
                "closed"
            } else if gate == 1 || self.now() >= gate {
                "half_open"
            } else {
                "open"
            },
            failures: self.failures.load(Relaxed),
            dispatched: self.dispatched.load(Relaxed),
            rejected: self.rejected.load(Relaxed),
        }
    }
}
// Candidates share state across workers, but only publication pins debt in the
// bank. Abandoned preparations leave weak entries that are pruned on the next
// prepare, so a rejected snapshot cannot reserve an ID or policy forever.
struct BankEntry<T> {
    prepared: Weak<T>,
    published: Option<Arc<T>>,
}
impl<T> BankEntry<T> {
    fn new(state: &Arc<T>) -> Self {
        Self {
            prepared: Arc::downgrade(state),
            published: None,
        }
    }
    fn publish(&mut self, state: &Arc<T>) {
        if self.published.is_none() {
            self.published = Some(state.clone());
        }
    }
}
#[derive(Default)]
pub(crate) struct StateBank {
    states: Mutex<HashMap<String, BankEntry<State>>>,
    quotas: Mutex<HashMap<String, BankEntry<QuotaState>>>,
}
impl StateBank {
    pub(crate) fn commit(&self, routing: &PreparedRouting) {
        // Publication is infallible and happens only after the complete candidate
        // (all CLI workers, or the embed generation) has been accepted.
        let mut quotas = self.quotas.lock().expect("quota states poisoned");
        let mut states = self.states.lock().expect("deployment states poisoned");
        for d in &routing.deployments {
            states
                .get_mut(&d.config.id)
                .expect("prepared deployment")
                .publish(&d.state);
            if let Some(q) = &d.state.quota {
                quotas
                    .get_mut(&q.config.id)
                    .expect("prepared quota")
                    .publish(q);
            }
        }
    }

    fn get(&self, c: &DeploymentConfig, routing: &RoutingConfig) -> Result<Arc<State>> {
        let quota = if let Some(id) = &c.quota {
            let config = routing
                .quotas
                .iter()
                .find(|q| q.id == *id)
                .expect("validated quota");
            let mut quotas = self
                .quotas
                .lock()
                .map_err(|_| Error::Config("quota states poisoned".into()))?;
            quotas.retain(|_, entry| entry.prepared.strong_count() != 0);
            if let Some(q) = quotas.get(id).and_then(|entry| entry.prepared.upgrade()) {
                if q.config != *config {
                    return Err(Error::Config(
                        "shared upstream quota changes require a new instance".into(),
                    ));
                }
                Some(q.clone())
            } else {
                if quotas.len() >= 4096 {
                    return Err(Error::Config("upstream quota capacity exhausted".into()));
                }
                let state = Arc::new(QuotaState {
                    config: config.clone(),
                    epoch: Instant::now(),
                    inflight: AtomicUsize::new(0),
                    rate: config.rate.as_ref().map(Gcra::new).transpose()?,
                    tokens: config
                        .tokens_per_minute
                        .map(crate::access::limits::TokenWindow::new),
                });
                quotas.insert(id.clone(), BankEntry::new(&state));
                Some(state)
            }
        } else {
            None
        };
        let mut map = self
            .states
            .lock()
            .map_err(|_| Error::Config("deployment states poisoned".into()))?;
        map.retain(|_, entry| entry.prepared.strong_count() != 0);
        if let Some(s) = map.get(&c.id).and_then(|entry| entry.prepared.upgrade()) {
            // Keep debt across workers/reloads; changing the rate cannot mint a new burst.
            if s.rate_config != c.rate
                || s.token_config != c.tokens
                || s.quota.as_ref().map(|q| q.config.id.as_str()) != c.quota.as_deref()
            {
                return Err(Error::Config(
                    "deployment rate changes require a new instance".into(),
                ));
            }
            return Ok(s);
        }
        if map.len() >= 4096 {
            return Err(Error::Config(
                "live deployment state capacity exhausted".into(),
            ));
        }
        let state = Arc::new(State {
            id: c.id.as_str().into(),
            epoch: Instant::now(),
            inflight: AtomicUsize::new(0),
            gate: AtomicU64::new(0),
            failures: AtomicU64::new(0),
            dispatched: AtomicU64::new(0),
            rejected: AtomicU64::new(0),
            consecutive: AtomicU64::new(0),
            rate: c.rate.as_ref().map(Gcra::new).transpose()?,
            rate_config: c.rate.clone(),
            tokens: c
                .tokens
                .as_ref()
                .map(|t| crate::access::limits::TokenWindow::new(t.tokens_per_minute)),
            token_config: c.tokens.clone(),
            quota,
        });
        map.insert(c.id.clone(), BankEntry::new(&state));
        Ok(state)
    }
}
struct Deployment {
    route: usize,
    config: DeploymentConfig,
    state: Arc<State>,
}
enum Strategy {
    Weighted,
    LeastInflight,
    Priority,
    Custom(Arc<dyn DeploymentSelector>),
}
struct Group {
    model_label: Arc<str>,
    deployments: Vec<usize>,
    strategy: Strategy,
    sequence: AtomicU64,
    total_weight: u64,
}
pub(crate) struct PreparedRouting {
    deployments: Vec<Deployment>,
    groups: HashMap<usize, HashMap<String, Group>>,
    paths: HashSet<usize>,
    token_paths: HashSet<usize>,
}
pub(crate) struct Selection {
    pub model: Arc<str>,
    pub route: usize,
    pub lease: Lease,
}
pub(crate) struct Lease {
    state: Arc<State>,
    threshold: u32,
    cooldown_ms: u64,
    probe: bool,
    dispatched: bool,
    outcome: Option<bool>,
    token_hold: Option<(u32, u64)>,
    output_cap: u64,
    final_tokens: Option<u64>,
    observed_input: Option<u64>,
    observed_output: Option<u64>,
    quota_permit: Option<QuotaPermit>,
    quota_hold: Option<(u32, u64)>,
}
impl Lease {
    pub(crate) fn requires_metering(&self) -> bool {
        self.state.token_config.is_some()
    }
    pub(crate) fn reserve_tokens(
        &mut self,
        chain: &crate::buffer::BufferChain,
        adapter: &dyn crate::protocol::ProtocolAdapter,
        model: &str,
        stream: bool,
    ) -> Result<()> {
        let Some(config) = &self.state.token_config else {
            return Ok(());
        };
        let facts = crate::access::inspect_chain(chain, |v| {
            adapter.inspect_metered_request(v, stream, model)
        })?;
        if !facts.model_matches || facts.output_cap > config.max_output_tokens {
            return Err(Error::Invalid(
                "deployment token capability exceeded".into(),
            ));
        }
        if self.token_hold.is_none() || self.output_cap != facts.output_cap {
            return Err(Error::Invalid(
                "deployment output cap changed after routing".into(),
            ));
        }
        Ok(())
    }
    pub(crate) fn invalidate_usage(&mut self) {
        self.final_tokens = None;
    }
    pub(crate) fn observe(
        &mut self,
        record: &crate::billing::BillingRecord,
        complete: bool,
    ) -> Result<()> {
        let Some(config) = &self.state.token_config else {
            return Ok(());
        };
        if matches!((self.observed_input,record.input_tokens),(Some(a),Some(b))if b<a)
            || matches!((self.observed_output,record.output_tokens),(Some(a),Some(b))if b<a)
        {
            self.final_tokens = None;
            return Err(Error::Protocol("deployment usage regressed".into()));
        }
        self.observed_input = record.input_tokens.or(self.observed_input);
        self.observed_output = record.output_tokens.or(self.observed_output);
        if record
            .input_tokens
            .is_some_and(|n| n > config.max_input_tokens)
            || record.output_tokens.is_some_and(|n| n > self.output_cap)
        {
            self.final_tokens = None;
            return Err(Error::Protocol(
                "provider violated deployment token bound".into(),
            ));
        }
        if complete {
            self.final_tokens = record.total_tokens();
        }
        Ok(())
    }

    pub(crate) fn id(&self) -> Arc<str> {
        self.state.id.clone()
    }
    pub(crate) fn dispatched(&mut self) {
        self.dispatched = true;
        self.state.dispatched.fetch_add(1, Relaxed);
    }
    pub(crate) fn rejected(
        &mut self,
        status: http::StatusCode,
        retry_after: Option<&http::HeaderValue>,
    ) {
        if status.as_u16() == 429 {
            let delay = retry_after
                .and_then(|v| v.to_str().ok())
                .and_then(|s| {
                    s.parse::<u64>()
                        .ok()
                        .map(|v| v.saturating_mul(1000))
                        .or_else(|| {
                            httpdate::parse_http_date(s).ok().map(|at| {
                                at.duration_since(std::time::SystemTime::now())
                                    .unwrap_or_default()
                                    .as_millis()
                                    .min(u128::from(u64::MAX))
                                    as u64
                            })
                        })
                })
                .unwrap_or(0)
                .min(3_600_000);
            self.cooldown_ms = self.cooldown_ms.max(delay);
            self.outcome = Some(false);
            self.open();
        } else {
            self.outcome = Some(!status.is_server_error());
        }
    }
    fn open(&self) {
        self.state.gate.fetch_max(
            self.state
                .now()
                .saturating_add(self.cooldown_ms * 1_000_000),
            Relaxed,
        );
    }
    pub(crate) fn finish(&mut self, phase: crate::state::Phase) {
        if self.outcome.is_none() && self.dispatched {
            self.outcome = match phase {
                crate::state::Phase::Completed => Some(true),
                crate::state::Phase::Failed => Some(false),
                _ => None,
            };
        }
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        match self.outcome {
            Some(true) => {
                if self.probe {
                    let _ = self.state.gate.compare_exchange(1, 0, Relaxed, Relaxed);
                }
                if self.state.gate.load(Relaxed) == 0 {
                    self.state.consecutive.store(0, Relaxed);
                }
            }
            Some(false) => {
                self.state.failures.fetch_add(1, Relaxed);
                let n = self.state.consecutive.fetch_add(1, Relaxed) + 1;
                if self.probe || n >= u64::from(self.threshold) {
                    self.open();
                }
            }
            None if self.probe => self.open(), // cancelled probes never wedge the circuit
            None => {}
        }
        if let (Some(window), Some((epoch, reserved))) = (&self.state.tokens, self.token_hold) {
            let refund = if !self.dispatched {
                reserved
            } else {
                self.final_tokens
                    .map_or(0, |used| reserved.saturating_sub(used))
            };
            window.refund(epoch, refund);
        }
        if let (Some(q), Some((epoch, reserved))) = (&self.state.quota, self.quota_hold)
            && let Some(window) = &q.tokens
        {
            let refund = if !self.dispatched {
                reserved
            } else {
                self.final_tokens
                    .map_or(0, |used| reserved.saturating_sub(used))
            };
            window.refund(epoch, refund);
        }
        self.state.inflight.fetch_sub(1, Relaxed);
    }
}
impl PreparedRouting {
    pub(crate) fn prepare(
        c: &Config,
        registry: &Registry,
        bank: &StateBank,
    ) -> Result<(Self, Vec<Route>)> {
        let mut deployments = Vec::new();
        let mut expanded = Vec::new();
        let mut indices = HashMap::new();
        let mut groups: HashMap<usize, HashMap<String, Group>> = HashMap::new();
        let mut paths = HashSet::new();
        let mut token_paths = HashSet::new();
        for rule in &c.routing.models {
            let base = c
                .routes
                .iter()
                .position(|r| r.path == rule.path)
                .expect("validated route");
            let mut members = Vec::new();
            let mut total_weight = 0;
            for id in &rule.deployments {
                let index = if let Some(i) = indices.get(&(base, id.clone())) {
                    *i
                } else {
                    let d = c
                        .routing
                        .deployments
                        .iter()
                        .find(|d| d.id == *id)
                        .expect("validated deployment");
                    let mut route = c.routes[base].clone();
                    route.upstream_protocol = d.protocol.clone();
                    route.upstream_url = d.url.clone();
                    route.upstream_model = d.model.clone();
                    route.api_key_env = d.api_key_env.clone();
                    let i = deployments.len();
                    deployments.push(Deployment {
                        route: c.routes.len() + expanded.len(),
                        config: d.clone(),
                        state: bank.get(d, &c.routing)?,
                    });
                    expanded.push(route);
                    indices.insert((base, id.clone()), i);
                    i
                };
                total_weight += u64::from(deployments[index].config.weight);
                members.push(index);
            }
            if members
                .iter()
                .any(|i| deployments[*i].config.tokens.is_some())
            {
                token_paths.insert(base);
            }
            let strategy = match rule.strategy.as_str() {
                "weighted" => Strategy::Weighted,
                "least_inflight" => Strategy::LeastInflight,
                "priority" => Strategy::Priority,
                _ => Strategy::Custom(registry.selector(&rule.strategy)?),
            };
            groups.entry(base).or_default().insert(
                rule.model.clone(),
                Group {
                    model_label: rule.model.as_str().into(),
                    deployments: members,
                    strategy,
                    sequence: AtomicU64::new(0),
                    total_weight,
                },
            );
            paths.insert(base);
        }
        Ok((
            Self {
                deployments,
                groups,
                paths,
                token_paths,
            },
            expanded,
        ))
    }
    pub(crate) fn metering_model(&self, route: usize) -> Option<&str> {
        self.deployments
            .iter()
            .find(|d| d.route == route)
            .and_then(|d| d.config.metering_model.as_deref())
    }
    pub(crate) fn has_token_limits(&self, index: usize) -> bool {
        self.token_paths.contains(&index)
    }
    /// Read-only metadata projection: does not consume inference RPM/TPM,
    /// advance weighted selection or acquire a financial/deployment lease.
    pub(crate) fn count_candidates(
        &self,
        index: usize,
        model: &str,
    ) -> impl Iterator<Item = usize> + '_ {
        self.groups
            .get(&index)
            .and_then(|models| models.get(model))
            .into_iter()
            .flat_map(|group| group.deployments.iter())
            .map(|id| self.deployments[*id].route)
    }
    pub(crate) fn has_path(&self, index: usize) -> bool {
        self.paths.contains(&index)
    }
    #[cfg(all(test, feature = "protocol-openai"))]
    pub(crate) fn select(&self, index: usize, model: &str) -> Result<Selection> {
        self.select_with(index, model, Some(8), |_| true)
    }
    pub(crate) fn select_with(
        &self,
        index: usize,
        model: &str,
        output_cap: Option<u64>,
        eligible: impl Fn(usize) -> bool,
    ) -> Result<Selection> {
        // Borrowed lookup: no String or composite-key allocation in the hot path.
        // The outer table is bounded by configured rules; index is resolved once.
        let group = self
            .groups
            .get(&index)
            .and_then(|models| models.get(model))
            .ok_or(Error::Policy {
                status: http::StatusCode::NOT_FOUND,
                reason: "unknown_model",
                retry_after: None,
            })?;
        let n = group.deployments.len();
        let sequence = group.sequence.fetch_add(1, Relaxed);
        let first = match &group.strategy {
            Strategy::Priority => 0,
            Strategy::Weighted => {
                let mut ticket = sequence % group.total_weight;
                let mut first = 0;
                for (i, id) in group.deployments.iter().enumerate() {
                    let w = u64::from(self.deployments[*id].config.weight);
                    if ticket < w {
                        first = i;
                        break;
                    }
                    ticket -= w;
                }
                first
            }
            Strategy::LeastInflight => {
                let offset = sequence as usize % n;
                (0..n)
                    .map(|i| (offset + i) % n)
                    .min_by_key(|i| {
                        let d = &self.deployments[group.deployments[*i]];
                        (d.state.inflight.load(Relaxed) as u128 * 1_000_000)
                            / u128::from(d.config.weight)
                    })
                    .unwrap_or(0)
            }
            Strategy::Custom(selector) => {
                let mut candidates = smallvec::SmallVec::<[Candidate<'_>; 64]>::new();
                for id in &group.deployments {
                    let d = &self.deployments[*id];
                    candidates.push(Candidate {
                        id: &d.config.id,
                        weight: d.config.weight,
                        inflight: d.state.inflight.load(Relaxed),
                    });
                }
                selector.select(&candidates, sequence) % n
            }
        };
        let mut authorized = false;
        let mut token_limited = false;
        for offset in 0..n {
            let d = &self.deployments[group.deployments[(first + offset) % n]];
            if !eligible(d.route) {
                continue;
            }
            authorized = true;
            let s = &d.state;
            let now = s.now();
            let gate = s.gate.load(Relaxed);
            let probe = if gate == 0 {
                false
            } else if gate >= 2
                && now >= gate
                && s.gate.compare_exchange(gate, 1, Relaxed, Relaxed).is_ok()
            {
                true
            } else {
                continue;
            };
            let mut acquired = false;
            let mut used = s.inflight.load(Relaxed);
            for _ in 0..16 {
                if used >= d.config.max_inflight {
                    break;
                }
                match s
                    .inflight
                    .compare_exchange_weak(used, used + 1, Relaxed, Relaxed)
                {
                    Ok(_) => {
                        acquired = true;
                        break;
                    }
                    Err(v) => used = v,
                }
            }
            if !acquired {
                if probe {
                    let _ = s.gate.compare_exchange(1, now, Relaxed, Relaxed);
                }
                s.rejected.fetch_add(1, Relaxed);
                continue;
            }
            let mut lease = Lease {
                state: s.clone(),
                threshold: d.config.failure_threshold,
                cooldown_ms: d.config.cooldown_ms,
                probe,
                dispatched: false,
                outcome: None,
                token_hold: None,
                output_cap: 0,
                final_tokens: None,
                observed_input: None,
                observed_output: None,
                quota_permit: None,
                quota_hold: None,
            };
            if let Some(q) = &s.quota {
                let Some(permit) = q.acquire() else {
                    s.rejected.fetch_add(1, Relaxed);
                    drop(lease);
                    continue;
                };
                lease.quota_permit = Some(permit);
            }
            if s.rate.as_ref().is_some_and(|r| r.admit(now).is_err()) {
                s.rejected.fetch_add(1, Relaxed);
                drop(lease);
                continue;
            }
            if let Some(config) = &s.token_config {
                let Some(cap) = output_cap.filter(|n| *n > 0 && *n <= config.max_output_tokens)
                else {
                    drop(lease);
                    token_limited = true;
                    continue;
                };
                let reserved = config
                    .max_input_tokens
                    .checked_add(cap)
                    .ok_or(Error::Limit("deployment token reservation"))?;
                match s
                    .tokens
                    .as_ref()
                    .expect("token policy")
                    .reserve(now, reserved)
                {
                    Ok(epoch) => {
                        lease.token_hold = Some((epoch, reserved));
                        lease.output_cap = cap;
                    }
                    Err(_) => {
                        s.rejected.fetch_add(1, Relaxed);
                        drop(lease);
                        token_limited = true;
                        continue;
                    }
                }
            }
            if let Some(q) = &s.quota
                && let Some(window) = &q.tokens
            {
                let reserved = lease
                    .token_hold
                    .expect("verified deployment token bounds")
                    .1;
                match window.reserve(q.now(), reserved) {
                    Ok(epoch) => lease.quota_hold = Some((epoch, reserved)),
                    Err(_) => {
                        s.rejected.fetch_add(1, Relaxed);
                        drop(lease);
                        token_limited = true;
                        continue;
                    }
                }
            }
            // Commit the shared account's irreversible RPM only after every
            // candidate-local/token check succeeds. Failed candidates release
            // their reversible leases and cannot spend a backup's shared slot.
            if let Some(q) = &s.quota
                && q.rate.as_ref().is_some_and(|r| r.admit(q.now()).is_err())
            {
                s.rejected.fetch_add(1, Relaxed);
                drop(lease);
                continue;
            }
            return Ok(Selection {
                model: group.model_label.clone(),
                route: d.route,
                lease,
            });
        }
        Err(Error::Policy {
            status: if authorized && token_limited {
                http::StatusCode::TOO_MANY_REQUESTS
            } else if authorized {
                http::StatusCode::SERVICE_UNAVAILABLE
            } else {
                http::StatusCode::FORBIDDEN
            },
            reason: if authorized && token_limited {
                "deployment_token_quota"
            } else if authorized {
                "no_available_deployment"
            } else {
                "no_authorized_deployment"
            },
            retry_after: Some(1),
        })
    }
    pub(crate) fn ready(&self) -> bool {
        self.groups.values().flat_map(|g| g.values()).all(|g| {
            g.deployments.iter().any(|i| {
                let s = &self.deployments[*i].state;
                let gate = s.gate.load(Relaxed);
                gate == 0 || (gate >= 2 && s.now() >= gate)
            })
        })
    }
    pub(crate) fn quota_status(&self) -> Vec<(String, usize)> {
        let mut seen = HashSet::new();
        self.deployments
            .iter()
            .filter_map(|d| d.state.quota.as_ref())
            .filter(|q| seen.insert(&q.config.id))
            .map(|q| (q.config.id.clone(), q.inflight.load(Relaxed)))
            .collect()
    }
    pub(crate) fn status(&self) -> Vec<DeploymentStatus> {
        let mut seen = HashSet::new();
        self.deployments
            .iter()
            .filter(|d| seen.insert(&d.config.id))
            .map(|d| d.state.status())
            .collect()
    }
}
