//! Compiled model/deployment selection. No locks, allocation or I/O in selection.
//! Fallback is BEFORE dispatch only: an ambiguous paid request is never replayed.
#[path = "tiered.rs"]
pub(crate) mod tiered;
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
    limited_until: AtomicU64,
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
    metrics: Arc<tiered::Metrics>,
    feedback: tiered::FeedbackBank,
    affinity: std::sync::OnceLock<Arc<tiered::Affinity>>,
    generation: AtomicU64,
    buckets: std::collections::hash_map::RandomState,
    binding: super::binding::BindingBank,
    states: Mutex<HashMap<String, BankEntry<State>>>,
    quotas: Mutex<HashMap<String, BankEntry<QuotaState>>>,
}
impl StateBank {
    pub(crate) fn commit(&self, routing: &PreparedRouting) {
        if let Some(b) = &routing.bindings {
            self.binding.commit(b, routing.binding_epoch);
        }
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
        let state = Arc::new(State {
            id: c.id.as_str().into(),
            epoch: Instant::now(),
            inflight: AtomicUsize::new(0),
            gate: AtomicU64::new(0),
            limited_until: AtomicU64::new(0),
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
impl Deployment {
    // Only a scheduling hint. The authoritative checks and reservations
    // still happen together in admit(), including the half-open probe.
    fn has_capacity(&self) -> bool {
        let state = &self.state;
        let gate = state.gate.load(Relaxed);
        (gate == 0 || (gate >= 2 && state.now() >= gate))
            && state.inflight.load(Relaxed) < self.config.max_inflight
            && state
                .quota
                .as_ref()
                .is_none_or(|q| q.inflight.load(Relaxed) < q.config.max_inflight)
    }
}
enum Strategy {
    Tiered(Arc<tiered::Compiled>),
    Weighted,
    LeastInflight,
    Priority,
    Custom(Arc<dyn DeploymentSelector>),
    Fixed(usize),
    Plugin(Arc<dyn super::RoutingStrategy>),
}
pub(super) struct Group {
    peer_group: bool,
    model_label: Arc<str>,
    /// Wildcard ("*") rule: the group serves any model without an explicit
    /// rule, so selections keep the caller's model instead of the label.
    wildcard: bool,
    deployments: Vec<usize>,
    strategy: Strategy,
    sequence: AtomicU64,
    total_weight: u64,
    pub(super) scope: Option<u64>,
    targets: HashMap<u64, usize>,
    records: HashMap<usize, super::binding_store::Record>,
    migrate_circuit: bool,
    migrate_invalid: bool,
    retry: Option<crate::config::inference_retry::RetryOverride>,
}
pub(crate) struct PreparedRouting {
    metrics: Arc<tiered::Metrics>,
    tiered_enabled: bool,
    deployments: Vec<Deployment>,
    pub(super) bindings: Option<Arc<super::binding::Bindings>>,
    legacy_identity: Option<(u64, u64)>,
    binding_epoch: u64,
    pub(super) groups: HashMap<usize, HashMap<String, Group>>,
    paths: HashSet<usize>,
    token_paths: HashSet<usize>,
}
pub(crate) struct Selection {
    pub schedule: Option<tiered::Schedule>,
    pub model: Arc<str>,
    pub route: usize,
    pub lease: Lease,
}
pub(crate) struct Lease {
    state: Arc<State>,
    byok: bool,
    threshold: u32,
    cooldown_ms: u64,
    probe: bool,
    dispatched: bool,
    temporary_limit: bool,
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
        // Caller caps are optional elsewhere; the deployment token limit is
        // the verified bound here.
        let cap = facts.output_cap.unwrap_or(config.max_output_tokens);
        if !facts.model_matches || cap > config.max_output_tokens {
            return Err(Error::Invalid(
                "deployment token capability exceeded".into(),
            ));
        }
        if self.token_hold.is_none() || self.output_cap != cap {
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
    pub(crate) fn credential_rejected(&mut self) {
        self.outcome = Some(false);
    }
    pub(crate) fn rejected(
        &mut self,
        status: http::StatusCode,
        retry_after: Option<&http::HeaderValue>,
    ) {
        if status.as_u16() == 429 && !self.byok {
            let delay = crate::config::inference_retry::retry_after(retry_after)
                .unwrap_or_default()
                .as_millis()
                .min(3_600_000) as u64;
            self.cooldown_ms = self.cooldown_ms.max(delay);
            self.outcome = Some(false);
            self.open();
        } else {
            self.outcome = Some(!status.is_server_error());
        }
    }
    pub(crate) fn complete_rate_limit_rejection(&mut self) -> std::time::Duration {
        // Only a classified pre-generation rejection can release this token reservation.
        self.final_tokens = Some(0);
        let remaining = std::time::Duration::from_nanos(
            self.state
                .gate
                .load(Relaxed)
                .saturating_sub(self.state.now()),
        );
        if self.byok {
            remaining
        } else {
            // Dropping a failed probe can extend the circuit from the current time.
            remaining.max(std::time::Duration::from_millis(self.cooldown_ms))
        }
    }
    pub(crate) fn mark_temporary(&mut self) {
        self.temporary_limit = !self.byok;
        if self.temporary_limit {
            self.state
                .limited_until
                .fetch_max(self.state.gate.load(Relaxed), Relaxed);
        }
    }
    fn open(&self) {
        let until = self
            .state
            .now()
            .saturating_add(self.cooldown_ms * 1_000_000);
        self.state.gate.fetch_max(until, Relaxed);
        if self.temporary_limit {
            self.state.limited_until.fetch_max(until, Relaxed);
        }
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
    #[cfg(all(test, feature = "protocol-openai"))]
    pub(crate) fn prepare(
        c: &Config,
        registry: &Registry,
        bank: &StateBank,
    ) -> Result<(Self, Vec<Route>)> {
        Self::prepare_resolved(c, registry, bank, None)
    }
    pub(crate) fn prepare_resolved(
        c: &Config,
        registry: &Registry,
        bank: &StateBank,
        secrets: Option<&crate::config::secrets::ResolvedSecrets>,
    ) -> Result<(Self, Vec<Route>)> {
        let bindings = c
            .routing
            .binding
            .as_ref()
            .map(|b| bank.binding.prepare(b))
            .transpose()?;
        let legacy_identity = match (&bindings, secrets, c.gateway_api_key_env.as_deref()) {
            (Some(b), Some(secrets), Some(reference)) => {
                let fingerprint = b.store.fingerprint_secret(&secrets.get(reference)?);
                Some((
                    0,
                    b.store
                        .prepare_call(super::binding_store::Op::Identity { fingerprint })?,
                ))
            }
            _ => None,
        };
        // Reap dead generations once per preparation, not once per deployment.
        bank.states
            .lock()
            .map_err(|_| Error::Config("deployment states poisoned".into()))?
            .retain(|_, entry| entry.prepared.strong_count() != 0);
        let by_id: HashMap<_, _> = c
            .routing
            .deployments
            .iter()
            .map(|d| (d.id.as_str(), d))
            .collect();
        let mut deployments = Vec::new();
        let mut expanded = Vec::new();
        let mut indices = HashMap::new();
        let mut groups: HashMap<usize, HashMap<String, Group>> = HashMap::new();
        let mut paths = HashSet::new();
        let mut token_paths = HashSet::new();
        let mut tiered_enabled = false;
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
                    let d = by_id[id.as_str()];
                    let mut route = c.routes[base].clone();
                    route.upstream_protocol = d.protocol.clone();
                    route.upstream_url = d.url.clone();
                    route.upstream_model = d.model.clone();
                    route.api_key_env = d.api_key_env.clone();
                    route.byok = d.byok;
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
            let policy = c.routing.policies.iter().find(|p| p.name == rule.strategy);
            let selector = policy.map_or(rule.strategy.as_str(), |p| p.selector.as_str());
            let strategy = match selector {
                tiered::NAME => {
                    tiered_enabled = true;
                    Strategy::Tiered(tiered::Compiled::compile(
                        c,
                        registry,
                        bank,
                        rule,
                        &policy.expect("tiered policy").options,
                    )?)
                }
                "weighted" => Strategy::Weighted,
                "least_inflight" => Strategy::LeastInflight,
                "priority" => Strategy::Priority,
                "fixed" => {
                    let id = policy
                        .and_then(|p| p.options.get("deployment"))
                        .and_then(serde_json::Value::as_str)
                        .expect("validated fixed");
                    Strategy::Fixed(
                        rule.deployments
                            .iter()
                            .position(|d| d == id)
                            .expect("validated member"),
                    )
                }
                _ if policy.is_some() && registry.selector(selector).is_err() => Strategy::Plugin(
                    registry
                        .strategy(selector)?
                        .prepare(&policy.expect("policy").options)?,
                ),
                _ => Strategy::Custom(registry.selector(selector)?),
            };
            let mut targets = HashMap::new();
            let mut records = HashMap::new();
            let scope = if policy.is_some_and(|p| p.binding.is_some()) {
                let b = bindings.as_ref().expect("validated binding store");
                // Full public names live in the database; numeric IDs are never hashes.
                let auth = if c.access.is_some() {
                    "access"
                } else if c.portal.is_some() {
                    "portal"
                } else if c.gateway_api_key_env.is_some() {
                    "gateway"
                } else {
                    "host"
                };
                let name = format!(
                    "{}:{}:{}:{}",
                    b.config.namespace.len(),
                    b.config.namespace,
                    auth,
                    rule.model
                );
                let mut definition = ring::digest::Context::new(&ring::digest::SHA256);
                definition.update(b"restai-model-scope-v1");
                definition.update(rule.model.as_bytes());
                let scope = b.store.prepare_call(super::binding_store::Op::Scope {
                    name,
                    definition: definition.finish().as_ref().try_into().expect("digest"),
                })?;
                for (position, index) in members.iter().enumerate() {
                    let d = &deployments[*index];
                    let deployment =
                        ring::digest::digest(&ring::digest::SHA256, d.config.id.as_bytes())
                            .as_ref()
                            .try_into()
                            .expect("digest");
                    let mut revision = revision(&d.config);
                    if let (Some(secrets), Some(reference)) =
                        (secrets, d.config.api_key_env.as_deref())
                    {
                        let fingerprint = b.store.fingerprint_secret(&secrets.get(reference)?);
                        let mut h = ring::digest::Context::new(&ring::digest::SHA256);
                        h.update(&revision);
                        h.update(&fingerprint);
                        revision = h.finish().as_ref().try_into().expect("digest");
                    }
                    let target = b.store.prepare_call(super::binding_store::Op::Target {
                        deployment,
                        revision,
                    })?;
                    targets.insert(target, position);
                    records.insert(
                        *index,
                        super::binding_store::Record {
                            handle: super::binding_cache::BindingHandle { target, version: 0 },
                            deployment,
                            revision,
                        },
                    );
                }
                Some(scope)
            } else {
                None
            };
            groups.entry(base).or_default().insert(
                rule.model.clone(),
                Group {
                    peer_group: members
                        .iter()
                        .any(|i| deployments[*i].config.peer_id().is_some()),
                    model_label: rule.model.as_str().into(),
                    wildcard: rule.model == "*",
                    retry: rule.retry,
                    deployments: members,
                    strategy,
                    sequence: AtomicU64::new(0),
                    total_weight,
                    scope,
                    targets,
                    records,
                    migrate_circuit: policy
                        .is_some_and(|p| p.migrate_on.iter().any(|r| r == "circuit_open")),
                    migrate_invalid: policy
                        .is_some_and(|p| p.migrate_on.iter().any(|r| r == "deployment_invalid")),
                },
            );
            paths.insert(base);
        }
        // Worker HashMap iteration is randomized: epoch must depend on sorted records.
        let mut revisions: Vec<_> = groups
            .values()
            .flat_map(|v| v.values())
            .flat_map(|g| g.records.values().map(|r| (r.deployment, r.revision)))
            .collect();
        revisions.sort();
        let mut epoch = ring::digest::Context::new(&ring::digest::SHA256);
        epoch.update(&serde_json::to_vec(&c.routing)?);
        for (deployment, revision) in revisions {
            epoch.update(&deployment);
            epoch.update(&revision);
        }
        let binding_epoch =
            u64::from_le_bytes(epoch.finish().as_ref()[..8].try_into().expect("digest"));
        Ok((
            Self {
                deployments,
                bindings,
                legacy_identity,
                binding_epoch,
                groups,
                paths,
                token_paths,
                tiered_enabled,
                metrics: bank.metrics.clone(),
            },
            expanded,
        ))
    }
    // Expanded routes are appended in deployment order after the base routes.
    fn deployment_for_route(&self, route: usize) -> Option<&Deployment> {
        let base = self.deployments.first()?.route;
        self.deployments.get(route.checked_sub(base)?)
    }
    pub(crate) fn deployment_id(&self, route: usize) -> Option<&str> {
        self.deployment_for_route(route)
            .map(|d| d.config.id.as_str())
    }
    pub(crate) fn metering_model(&self, route: usize) -> Option<&str> {
        self.deployment_for_route(route)
            .and_then(|d| d.config.metering_model.as_deref())
    }
    pub(crate) fn has_token_limits(&self, index: usize) -> bool {
        self.token_paths.contains(&index)
    }
    /// Read-only metadata projection: does not consume inference RPM/TPM,
    /// advance weighted selection or acquire a financial/deployment lease.
    /// Exact model rules first; a per-path wildcard ("*") rule, if present,
    /// serves every model without an explicit rule.
    fn group_for<'a>(models: &'a HashMap<String, Group>, model: &str) -> Option<&'a Group> {
        models.get(model).or_else(|| models.get("*"))
    }
    pub(crate) fn exact_candidates(
        &self,
        index: usize,
        model: &str,
    ) -> impl Iterator<Item = usize> + '_ {
        self.groups
            .get(&index)
            .and_then(|models| models.get(model))
            .into_iter()
            .flat_map(|group| match group.strategy {
                Strategy::Fixed(index) => &group.deployments[index..=index],
                _ => &group.deployments[..],
            })
            .map(|id| self.deployments[*id].route)
    }
    pub(crate) fn count_candidates(
        &self,
        index: usize,
        model: &str,
    ) -> impl Iterator<Item = usize> + '_ {
        self.groups
            .get(&index)
            .and_then(|models| Self::group_for(models, model))
            .into_iter()
            .flat_map(|group| group.deployments.iter())
            .map(|id| self.deployments[*id].route)
    }
    pub(crate) fn retry_override(
        &self,
        index: usize,
        model: &str,
    ) -> Option<crate::config::inference_retry::RetryOverride> {
        Self::group_for(self.groups.get(&index)?, model)?.retry
    }
    pub(crate) fn has_path(&self, index: usize) -> bool {
        self.paths.contains(&index)
    }
    pub(crate) fn peer_group(&self, index: usize, model: &str) -> bool {
        self.groups
            .get(&index)
            .and_then(|g| g.get(model))
            .is_some_and(|g| g.peer_group)
    }
    #[cfg(all(test, feature = "protocol-openai"))]
    pub(crate) fn select(&self, index: usize, model: &str) -> Result<Selection> {
        self.select_with(index, model, Some(8), |_| true)
    }
    #[cfg(all(test, feature = "protocol-openai"))]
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
            .and_then(|models| Self::group_for(models, model))
            .ok_or(Error::Policy {
                status: http::StatusCode::NOT_FOUND,
                reason: "unknown_model",
                retry_after: None,
            })?;
        let order = self.rank(group, model, None, &eligible)?;
        self.admit(
            group,
            model,
            order.indices(),
            output_cap,
            &eligible,
            &mut |_| Ok(Some(())),
        )
        .map(|v| v.0)
    }
    fn rank(
        &self,
        group: &Group,
        model: &str,
        identity: Option<(u64, u64)>,
        eligible: &impl Fn(usize) -> bool,
    ) -> Result<super::CandidateOrder> {
        let mut order = super::CandidateOrder::default();
        let sequence = group.sequence.fetch_add(1, Relaxed);
        // Exclude missing or unauthorized peer-group members before computing
        // relative weights. Static groups keep their original ranking.
        let mut positions = smallvec::SmallVec::<[usize; 64]>::new();
        let n = if group.peer_group {
            positions.extend(
                group
                    .deployments
                    .iter()
                    .enumerate()
                    .filter_map(|(i, id)| eligible(self.deployments[*id].route).then_some(i)),
            );
            if positions.is_empty() {
                return Ok(order);
            }
            positions.len()
        } else {
            group.deployments.len()
        };
        let position = |i: usize| if group.peer_group { positions[i] } else { i };
        let deployment = |i: usize| &self.deployments[group.deployments[position(i)]];
        let first = match &group.strategy {
            Strategy::Tiered(_) => return Err(binding_unavailable("tiered_requires_request")),
            Strategy::Priority => 0,
            Strategy::Weighted => {
                let mut weights = smallvec::SmallVec::<[u64; 64]>::new();
                let total = if group.peer_group {
                    weights.extend((0..n).map(|i| {
                        let d = deployment(i);
                        if d.has_capacity() {
                            u64::from(d.config.weight)
                        } else {
                            0
                        }
                    }));
                    weights.iter().sum()
                } else {
                    group.total_weight
                };
                // If all candidates look busy, let admission produce the
                // usual capacity error or take a slot just released.
                let mut ticket = sequence % total.max(1);
                let mut first = 0;
                for i in 0..n {
                    let w = if group.peer_group {
                        weights[i]
                    } else {
                        u64::from(deployment(i).config.weight)
                    };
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
                        let d = deployment(*i);
                        (d.state.inflight.load(Relaxed) as u128 * 1_000_000)
                            / u128::from(d.config.weight)
                    })
                    .unwrap_or(0)
            }
            Strategy::Fixed(index) => {
                order.push(*index)?;
                return Ok(order);
            }
            Strategy::Plugin(plugin) => {
                let positions: smallvec::SmallVec<[usize; 64]> = group
                    .deployments
                    .iter()
                    .enumerate()
                    .filter(|(_, i)| eligible(self.deployments[**i].route))
                    .map(|(p, _)| p)
                    .collect();
                let candidates: smallvec::SmallVec<[super::RoutingCandidate<'_>; 64]> = positions
                    .iter()
                    .map(|p| {
                        let d = &self.deployments[group.deployments[*p]];
                        super::RoutingCandidate {
                            id: &d.config.id,
                            weight: d.config.weight,
                            inflight: d.state.inflight.load(Relaxed),
                            max_inflight: d.config.max_inflight,
                            protocol: &d.config.protocol,
                        }
                    })
                    .collect();
                let mut ranked = super::CandidateOrder::default();
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    plugin.rank(
                        &super::RoutingContext {
                            model,
                            identity,
                            sequence,
                        },
                        &candidates,
                        &mut ranked,
                    )
                }))
                .map_err(|_| binding_unavailable("routing_policy_error"))?
                .map_err(|_| binding_unavailable("routing_policy_error"))?;
                for index in ranked.indices() {
                    if *index >= positions.len() {
                        return Err(binding_unavailable("routing_policy_error"));
                    }
                    order.push(positions[*index])?;
                }
                return Ok(order);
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
        for offset in 0..n {
            order.push(position((first + offset) % n))?;
        }
        Ok(order)
    }
    fn admit<P>(
        &self,
        group: &Group,
        requested: &str,
        order: &[usize],
        output_cap: Option<u64>,
        eligible: &impl Fn(usize) -> bool,
        origin: &mut impl FnMut(usize) -> Result<Option<P>>,
    ) -> Result<(Selection, P)> {
        let tiered = matches!(group.strategy, Strategy::Tiered(_));
        let mut blocked = tiered::Blocked::default();
        let mut authorized = false;
        let mut token_limited = false;
        for index in order {
            let d = &self.deployments[group.deployments[*index]];
            if !eligible(d.route) {
                if tiered {
                    blocked.skip(&self.metrics, 8, None)
                }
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
                if tiered {
                    blocked.gate(&self.metrics, s, gate, now)
                }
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
                if tiered {
                    blocked.skip(&self.metrics, 1, None)
                }
                if probe {
                    let _ = s.gate.compare_exchange(1, now, Relaxed, Relaxed);
                }
                s.rejected.fetch_add(1, Relaxed);
                continue;
            }
            let mut lease = Lease {
                state: s.clone(),
                byok: d.config.byok,
                threshold: d.config.failure_threshold,
                cooldown_ms: d.config.cooldown_ms,
                probe,
                dispatched: false,
                temporary_limit: false,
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
                    if tiered {
                        blocked.skip(&self.metrics, 2, None)
                    }
                    s.rejected.fetch_add(1, Relaxed);
                    drop(lease);
                    continue;
                };
                lease.quota_permit = Some(permit);
            }
            let Some(permit) = origin(d.route)? else {
                if tiered {
                    blocked.skip(&self.metrics, 3, None)
                }
                drop(lease);
                continue;
            };
            if let Some(e) = s.rate.as_ref().and_then(|r| r.admit(now).err()) {
                if tiered {
                    blocked.skip(&self.metrics, 4, Some(e))
                }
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
                    Err(e) => {
                        if tiered {
                            blocked.skip(&self.metrics, 5, Some(e))
                        }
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
                    Err(e) => {
                        if tiered {
                            blocked.skip(&self.metrics, 6, Some(e))
                        }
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
                && let Some(e) = q.rate.as_ref().and_then(|r| r.admit(q.now()).err())
            {
                if tiered {
                    blocked.skip(&self.metrics, 7, Some(e))
                }
                s.rejected.fetch_add(1, Relaxed);
                drop(lease);
                continue;
            }
            // The selected origin is acquired before irreversible RPM below.
            return Ok((
                Selection {
                    schedule: None,
                    model: if group.wildcard {
                        requested.into()
                    } else {
                        group.model_label.clone()
                    },
                    route: d.route,
                    lease,
                },
                permit,
            ));
        }
        if tiered && authorized {
            return Err(blocked.error());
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
    pub(crate) fn request_identity(
        &self,
        authenticated: Option<(u64, u64)>,
        host: Option<&crate::RoutingIdentity>,
        byok: Option<&str>,
    ) -> Option<(u64, u64)> {
        let Some(b) = self.bindings.as_ref() else {
            return authenticated.or_else(|| host.map(|h| (h.tenant_id, h.credential_id)));
        };
        let identity = authenticated.or_else(|| {
            if b.config.host_managed_identity {
                host.map(|h| (h.tenant_id, h.credential_id))
            } else {
                self.legacy_identity
            }
        })?;
        Some(if let Some(key) = byok {
            b.store.byok_identity(identity, key)
        } else {
            identity
        })
    }
    pub(crate) fn admit_pinned<P>(
        &self,
        index: usize,
        model: &str,
        route: usize,
        output: Option<u64>,
        eligible: impl Fn(usize) -> bool,
        mut origin: impl FnMut(usize) -> Result<Option<P>>,
    ) -> Result<(Selection, P)> {
        let group = self
            .groups
            .get(&index)
            .and_then(|g| Self::group_for(g, model))
            .ok_or_else(|| binding_unavailable("unknown_model"))?;
        let member = group
            .deployments
            .iter()
            .position(|i| self.deployments[*i].route == route)
            .ok_or_else(|| binding_unavailable("binding_deployment_invalid"))?;
        self.admit(group, model, &[member], output, &eligible, &mut origin)
    }
    pub(crate) fn manual_requested(&self, headers: &http::HeaderMap) -> bool {
        self.tiered_enabled
            && headers.contains_key(self.manual_header().unwrap_or("x-restai-upstream"))
    }
    pub(crate) fn manual_header(&self) -> Option<&str> {
        self.bindings
            .as_ref()
            .map(|b| b.config.manual_channel_header.as_str())
    }
    pub(crate) fn binding_status(
        &self,
    ) -> Result<Option<super::binding_cache::BindingCacheStatus>> {
        self.bindings.as_ref().map(|b| b.cache.status()).transpose()
    }
    /// Includes origin admission without holding LRU or cold-path locks during dispatch.
    // Separate monomorphized eligibility/origin callbacks keep admission allocation-free.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn resolve<P>(
        &self,
        index: usize,
        model: &str,
        output_cap: Option<u64>,
        identity: Option<(u64, u64)>,
        manual: Option<&str>,
        eligible: impl Fn(usize) -> bool,
        origin: impl FnMut(usize) -> Result<Option<P>>,
    ) -> Result<(Selection, P)> {
        self.resolve_request(
            tiered::RoutingRequest {
                index,
                model,
                output_cap,
                identity,
                manual,
                ..Default::default()
            },
            eligible,
            origin,
        )
        .await
    }
    pub(crate) async fn resolve_request<P>(
        &self,
        request: tiered::RoutingRequest<'_>,
        eligible: impl Fn(usize) -> bool,
        mut origin: impl FnMut(usize) -> Result<Option<P>>,
    ) -> Result<(Selection, P)> {
        let tiered::RoutingRequest {
            index,
            model,
            output_cap,
            identity,
            manual,
            ..
        } = request;
        let group = self
            .groups
            .get(&index)
            .and_then(|g| Self::group_for(g, model))
            .ok_or(Error::Policy {
                status: http::StatusCode::NOT_FOUND,
                reason: "unknown_model",
                retry_after: None,
            })?;
        if let Some(ids) = request.order {
            if !matches!(group.strategy, Strategy::Priority)
                || group.scope.is_some()
                || manual.is_some()
                || request.manual_requested
                || ids.is_empty()
                || ids.len() > group.deployments.len()
                || ids.len() > 64
            {
                return Err(Error::Invalid("invalid credential order".into()));
            }
            let mut order = super::CandidateOrder::default();
            for id in ids {
                let position = group
                    .deployments
                    .iter()
                    .position(|d| self.deployments[*d].config.id == *id)
                    .ok_or_else(|| Error::Invalid("credential outside model group".into()))?;
                order.push(position)?;
            }
            return self.admit(
                group,
                model,
                order.indices(),
                output_cap,
                &eligible,
                &mut origin,
            );
        }
        if let Strategy::Tiered(compiled) = &group.strategy {
            if manual.is_some() || request.manual_requested {
                return Err(Error::Invalid(
                    "manual channel conflicts with tiered routing".into(),
                ));
            }
            return self
                .resolve_tiered(group, compiled, request, &eligible, &mut origin)
                .await;
        }
        let key = match (group.scope, identity) {
            (Some(scope), Some((tenant, credential))) => Some(super::binding_cache::BindingKey {
                tenant,
                credential,
                scope,
            }),
            (Some(_), None) => {
                return Err(Error::Policy {
                    status: http::StatusCode::UNAUTHORIZED,
                    reason: "binding_identity_required",
                    retry_after: None,
                });
            }
            _ => None,
        };
        let bindings = self.bindings.as_ref();
        let cached = match (bindings, key) {
            (Some(b), Some(k)) => b.touch(k)?,
            _ => None,
        };
        if let Some(id) = manual {
            let member = group
                .deployments
                .iter()
                .position(|i| self.deployments[*i].config.id == id)
                .ok_or_else(|| Error::Invalid("manual channel is outside model group".into()))?;
            if matches!(group.strategy,Strategy::Fixed(i) if i!=member) {
                return Err(Error::Policy {
                    status: http::StatusCode::FORBIDDEN,
                    reason: "fixed_channel_required",
                    retry_after: None,
                });
            }
            return self.admit(group, model, &[member], output_cap, &eligible, &mut origin);
        }
        let Some(key) = key else {
            let order = self.rank(group, model, identity, &eligible)?;
            return self.admit(
                group,
                model,
                order.indices(),
                output_cap,
                &eligible,
                &mut origin,
            );
        };
        if let Some(h) = cached {
            if let Some(d) = group.targets.get(&h.target) {
                let target = &self.deployments[group.deployments[*d]];
                if !(group.migrate_circuit && unavailable_circuit(&target.state)) {
                    let member = *d;
                    return self.admit(group, model, &[member], output_cap, &eligible, &mut origin);
                }
            } else if !group.migrate_invalid {
                return Err(binding_unavailable("binding_deployment_invalid"));
            }
        }
        // Box only the cold future: the warm request future does not carry
        // candidate arrays, SQL messages or per-key coordination state.
        let member = Box::pin(self.resolve_cold(group, model, identity, key, &eligible)).await?;
        self.admit(group, model, &[member], output_cap, &eligible, &mut origin)
    }
    #[inline(never)]
    async fn resolve_cold(
        &self,
        group: &Group,
        model: &str,
        identity: Option<(u64, u64)>,
        key: super::binding_cache::BindingKey,
        eligible: &impl Fn(usize) -> bool,
    ) -> Result<usize> {
        let b = self.bindings.as_ref().expect("compiled binding");
        let (_flight, _load) = b.flight(key).await?;
        // Cold requests always read authority after serialization. A timed-out write
        // may have committed, so cache absence must never mean authority absence.
        if let Some(h) = b.touch(key)?
            && let Some(member) = group.targets.get(&h.target)
        {
            let target = &self.deployments[group.deployments[*member]];
            if !(group.migrate_circuit && unavailable_circuit(&target.state)) {
                return Ok(*member);
            }
        }
        let old = b.read(key).await?;
        if let Some(record) = old {
            if let Some(d) = group.targets.get(&record.handle.target) {
                let target = &self.deployments[group.deployments[*d]];
                if !(group.migrate_circuit && unavailable_circuit(&target.state)) {
                    b.publish(key, record.handle)?;
                    let member = *d;
                    return Ok(member);
                }
            } else if !group.migrate_invalid {
                return Err(binding_unavailable("binding_deployment_invalid"));
            }
        }
        if !group
            .deployments
            .iter()
            .any(|i| eligible(self.deployments[*i].route))
        {
            return Err(Error::Policy {
                status: http::StatusCode::FORBIDDEN,
                reason: "no_authorized_deployment",
                retry_after: None,
            });
        }
        let order = self.rank(group, model, identity, &eligible)?;
        let chosen = order
            .indices()
            .iter()
            .map(|i| group.deployments[*i])
            .find(|i| {
                let d = &self.deployments[*i];
                eligible(d.route)
                    && !unavailable_circuit(&d.state)
                    && d.state.inflight.load(Relaxed) < d.config.max_inflight
                    && d.state
                        .quota
                        .as_ref()
                        .is_none_or(|q| q.inflight.load(Relaxed) < q.config.max_inflight)
            })
            .ok_or_else(|| binding_unavailable("no_available_deployment"))?;
        if b.active_epoch.load(std::sync::atomic::Ordering::Acquire) != self.binding_epoch {
            return Err(binding_unavailable("stale_binding_generation"));
        }
        let record = b
            .write(
                key,
                old.map(|r| r.handle.version),
                self.binding_epoch,
                group.records[&chosen],
            )
            .await?;
        if b.active_epoch.load(std::sync::atomic::Ordering::Acquire) != self.binding_epoch {
            return Err(binding_unavailable("stale_binding_generation"));
        }
        b.publish(key, record.handle)?;
        let d = group
            .targets
            .get(&record.handle.target)
            .ok_or_else(|| binding_unavailable("binding_deployment_invalid"))?;
        let member = *d;
        Ok(member)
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

fn binding_unavailable(reason: &'static str) -> Error {
    Error::Policy {
        status: http::StatusCode::SERVICE_UNAVAILABLE,
        reason,
        retry_after: Some(1),
    }
}
fn unavailable_circuit(s: &State) -> bool {
    let gate = s.gate.load(Relaxed);
    gate == 1 || (gate >= 2 && s.now() < gate)
}
fn revision(c: &DeploymentConfig) -> [u8; 32] {
    let mut h = ring::digest::Context::new(&ring::digest::SHA256);
    for s in [
        Some(c.protocol.as_str()),
        Some(c.url.as_str()),
        c.model.as_deref(),
        c.api_key_env.as_deref(),
    ] {
        let v = s.unwrap_or("");
        h.update(&(v.len() as u64).to_le_bytes());
        h.update(v.as_bytes());
    }
    h.finish().as_ref().try_into().expect("digest")
}
