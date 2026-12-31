use super::*;
use crate::routing::{
    Capability, Decision, ModelRoute, PlanBuilder, PlanCandidate, PlanInput, PolicyScope,
    RejectKind, TrafficEvent, TrafficPolicy, TrafficStage,
};
use http::StatusCode;
use serde::Deserialize;
use smallvec::SmallVec;
use std::{
    hash::BuildHasher,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::mpsc::SyncSender,
};

pub(crate) const NAME: &str = "restai.tiered_v1";
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Options {
    tiers: Vec<Tier>,
    affinity_ttl_secs: Option<u64>,
    plugin: Option<Plugin>,
    #[serde(default)]
    on_temporary_429: RetryMode,
}
#[derive(Deserialize, Default, PartialEq)]
#[serde(rename_all = "snake_case")]
enum RetryMode {
    #[default]
    SameDeployment,
    NextDeployment,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Tier {
    members: Vec<String>,
    balance: Balance,
}
#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Balance {
    Weighted,
    LeastInflight,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Plugin {
    name: String,
    api_version: u8,
    timeout_ms: Option<u64>,
    capabilities: Vec<Capability>,
    #[serde(default)]
    on_error: OnError,
    #[serde(default)]
    options: serde_json::Value,
}
#[derive(Default, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum OnError {
    #[default]
    Reject,
    Builtin,
}
fn bad(s: &str) -> Error {
    Error::Config(format!("tiered routing: {s}"))
}
fn failure(reason: &'static str) -> Error {
    Error::Policy {
        status: StatusCode::SERVICE_UNAVAILABLE,
        reason,
        retry_after: None,
    }
}

pub(crate) fn validate(
    c: &Config,
    r: &Registry,
    m: &ModelRoute,
    opts: &serde_json::Value,
) -> Result<()> {
    let route = c
        .routes
        .iter()
        .find(|route| route.path == m.path)
        .ok_or_else(|| bad("unknown path"))?;
    // Use the same codec checks as the inference engine. Operation routes,
    // sockets and stateful interaction handles have separate ownership rules.
    let inference = |name: &str| -> Result<bool> {
        let adapter = r.adapter(name)?;
        Ok(adapter.operation().is_none()
            && adapter.websocket_protocol().is_none()
            && name != "gemini-interactions")
    };
    if !inference(&route.client_protocol)?
        || route.byok
        || (route.portal_models && !c.portal_catalog_applied)
        || c.request_fields.contains_key(&m.path)
        || r.server_tools()
            .is_some_and(|tools| tools.routes.iter().any(|t| t.path == m.path))
        || (c.federation.is_some()
            && matches!(
                m.path.as_str(),
                crate::config::federation::CHAT | crate::config::federation::RESPONSES
            ))
    {
        return Err(bad(
            "requires a local inference route without server tools or field rules",
        ));
    }
    let (options, _) = parse(r, m, opts)?;
    let cross = options.on_temporary_429 == RetryMode::NextDeployment;
    if route.portal_models && (options.plugin.is_some() || options.affinity_ttl_secs.is_some()) {
        return Err(bad(
            "catalog tiers cannot install plugins or enable affinity",
        ));
    }
    if cross && (c.access.is_some() || c.portal.is_some()) {
        return Err(bad(
            "cross-deployment retry cannot transfer accounting tickets",
        ));
    }
    // A retry reuses fully encoded bytes. An arbitrary HTTP policy may have
    // signed them or attached a bearer scoped to exactly one deployment.
    if cross
        && r.http_policy(&m.path)
            .is_some_and(|p| !p.allow_deployment_replay())
    {
        return Err(bad(
            "cross-deployment retry requires a replay-safe HTTP policy",
        ));
    }
    let mut meter = None;
    let mut encoding = None;
    let mut quotas = HashSet::new();
    for id in &m.deployments {
        let d = c
            .routing
            .deployments
            .iter()
            .find(|d| d.id == *id)
            .ok_or_else(|| bad("unknown deployment"))?;
        if !inference(&d.protocol)?
            || d.peer_id().is_some()
            || (d.byok && (cross || route.portal_models))
            || reqwest::Url::parse(&d.url)
                .is_ok_and(|u| u.path().starts_with(crate::config::federation::PREFIX))
        {
            return Err(bad("incompatible tiered deployment or credential scope"));
        }
        let billing = d.metering_model.as_ref().or(d.model.as_ref());
        if meter.replace(billing).is_some_and(|old| old != billing) {
            return Err(bad("inconsistent metering model"));
        }
        if cross {
            let wire = (&d.protocol, &d.model);
            if encoding.replace(wire).is_some_and(|old| old != wire) {
                return Err(bad("retry requires identical wire protocols and models"));
            }
            quotas.insert(
                d.quota
                    .as_ref()
                    .ok_or_else(|| bad("retry requires explicit quota domains"))?,
            );
        }
    }
    if cross && quotas.len() < 2 {
        return Err(bad("retry requires independent quota domains"));
    }
    Ok(())
}
fn parse(r: &Registry, m: &ModelRoute, value: &serde_json::Value) -> Result<(Options, Vec<u8>)> {
    let options: Options =
        serde_json::from_value(value.clone()).map_err(|e| bad(&e.to_string()))?;
    if options
        .affinity_ttl_secs
        .is_some_and(|v| !(1..=86400).contains(&v))
    {
        return Err(bad("affinity TTL must be 1..86400 seconds"));
    }
    if !(1..=8).contains(&options.tiers.len()) {
        return Err(bad("expected 1..8 tiers"));
    }
    let mut tiers = vec![u8::MAX; m.deployments.len()];
    for (t, tier) in options.tiers.iter().enumerate() {
        if tier.members.is_empty() {
            return Err(bad("empty tier"));
        }
        for id in &tier.members {
            let i = m
                .deployments
                .iter()
                .position(|s| s == id)
                .ok_or_else(|| bad("unknown tier member"))?;
            if tiers[i] != u8::MAX {
                return Err(bad("duplicate tier member"));
            }
            tiers[i] = t as u8;
        }
    }
    if tiers.contains(&u8::MAX) {
        return Err(bad("incomplete tier partition"));
    }
    if let Some(p) = &options.plugin {
        let f = r
            .traffic
            .get(&p.name)
            .ok_or_else(|| bad("unregistered traffic policy"))?;
        if p.api_version != 1
            || p.timeout_ms.is_some_and(|v| !(1..=60000).contains(&v))
            || !p.capabilities.contains(&Capability::Order)
            || p.capabilities
                .iter()
                .enumerate()
                .any(|(i, c)| !f.capabilities().contains(c) || p.capabilities[..i].contains(c))
            || (p.on_error == OnError::Builtin
                && p.capabilities
                    .iter()
                    .any(|c| !matches!(c, Capability::Order | Capability::Observe)))
        {
            return Err(bad(
                "unsupported plugin version, capability or error fallback",
            ));
        }
    }
    Ok((options, tiers))
}

#[derive(Default)]
pub(super) struct Metrics {
    skips: [AtomicU64; 9],
    selected: [AtomicU64; 8],
    rejected: AtomicU64,
    errors: AtomicU64,
    fallback: AtomicU64,
    dropped: AtomicU64,
    attempts: AtomicU64,
    micros: AtomicU64,
}
pub(super) const SKIPS: [&str; 9] = [
    "circuit",
    "capacity",
    "quota_busy",
    "origin",
    "rpm",
    "tpm",
    "quota_tpm",
    "quota_rpm",
    "authorization",
];
impl PreparedRouting {
    pub(crate) fn write_routing_metrics(&self, out: &mut String) {
        use std::fmt::Write;
        if !self.tiered_enabled {
            return;
        }
        let m = &self.metrics;
        for (i, v) in m.selected.iter().enumerate() {
            let _ = writeln!(
                out,
                "restai_routing_decisions_total{{strategy=\"tiered\",tier=\"{i}\",result=\"selected\"}} {}",
                v.load(Relaxed)
            );
        }
        for (reason, n) in SKIPS.iter().zip(&m.skips) {
            let _ = writeln!(
                out,
                "restai_routing_skips_total{{reason=\"{reason}\"}} {}",
                n.load(Relaxed)
            );
        }
        let _ = writeln!(
            out,
            "restai_routing_decisions_total{{strategy=\"tiered\",tier=\"none\",result=\"rejected\"}} {}",
            m.rejected.load(Relaxed)
        );
        for (key, v) in [
            ("attempts_total", &m.attempts),
            ("plugin_errors_total", &m.errors),
            ("plugin_fallbacks_total", &m.fallback),
            ("feedback_dropped_total", &m.dropped),
            ("duration_micros_total", &m.micros),
        ] {
            let _ = writeln!(out, "restai_routing_{key} {}", v.load(Relaxed));
        }
    }
}

type Feedback = (Arc<dyn TrafficPolicy>, TrafficEvent);
#[derive(Default)]
pub(super) struct FeedbackBank(Mutex<Option<SyncSender<Feedback>>>);
impl FeedbackBank {
    fn sender(&self) -> Result<SyncSender<Feedback>> {
        let mut guard = self.0.lock().map_err(|_| bad("feedback unavailable"))?;
        if let Some(s) = guard.as_ref() {
            return Ok(s.clone());
        }
        let (tx, rx) = std::sync::mpsc::sync_channel::<Feedback>(1024);
        std::thread::Builder::new()
            .name("restai-traffic".into())
            .spawn(move || {
                for (plugin, event) in rx {
                    if catch_unwind(AssertUnwindSafe(|| plugin.observe(&event))).is_err() {
                        tracing::warn!("traffic observer panicked")
                    }
                }
            })?;
        *guard = Some(tx.clone());
        Ok(tx)
    }
}

use crate::routing::binding_cache::{BindingCache, BindingHandle, BindingKey};

pub(super) struct Affinity {
    cache: BindingCache,
    epoch: Instant,
}
impl Affinity {
    fn now(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }
}

struct Installed {
    name: Arc<str>,
    config: Plugin,
    policy: Arc<dyn TrafficPolicy>,
    sink: Option<SyncSender<Feedback>>,
}
pub(super) struct Compiled {
    tiers: Vec<u8>,
    algorithms: Vec<Balance>,
    plugin: Option<Installed>,
    policy_name: Arc<str>,
    path: String,
    cross: bool,
    affinity: Option<(Arc<Affinity>, u64)>,
    seed: std::collections::hash_map::RandomState,
    buckets: std::collections::hash_map::RandomState,
    generation: u64,
    max_attempts: u16,
}
impl Compiled {
    pub(super) fn compile(
        c: &Config,
        r: &Registry,
        bank: &StateBank,
        m: &ModelRoute,
        value: &serde_json::Value,
    ) -> Result<Arc<Self>> {
        let (o, tiers) = parse(r, m, value)?;
        // The planner sees the largest available budget. Dispatch still
        // intersects the plan with the selected upstream protocol's own cap.
        let retries = c
            .routing
            .deployments
            .iter()
            .filter(|d| m.deployments.contains(&d.id))
            .map(|d| c.inference_retry.retry_limit(&d.protocol, m.retry))
            .max()
            .unwrap_or_default();
        let plugin = if let Some(p) = o.plugin {
            let scope = PolicyScope {
                path: &m.path,
                model: &m.model,
                deployments: &m.deployments,
                tiers: &tiers,
                capabilities: &p.capabilities,
            };
            let policy = catch_unwind(AssertUnwindSafe(|| {
                r.traffic[&p.name].prepare(&scope, &p.options)
            }))
            .map_err(|_| bad("traffic policy preparation panicked"))??;
            let sink = p
                .capabilities
                .contains(&Capability::Observe)
                .then(|| bank.feedback.sender())
                .transpose()?;
            Some(Installed {
                name: p.name.as_str().into(),
                config: p,
                policy,
                sink,
            })
        } else {
            None
        };
        let affinity = o.affinity_ttl_secs.map(|ttl| {
            let shared = bank.affinity.get_or_init(|| {
                Arc::new(Affinity {
                    epoch: Instant::now(),
                    cache: BindingCache::new(8192).expect("fixed capacity"),
                })
            });
            (shared.clone(), ttl * 1000)
        });
        Ok(Arc::new(Self {
            affinity,
            tiers,
            algorithms: o.tiers.iter().map(|t| t.balance).collect(),
            plugin,
            policy_name: m.strategy.as_str().into(),
            path: m.path.clone(),
            cross: o.on_temporary_429 == RetryMode::NextDeployment,
            seed: Default::default(),
            buckets: bank.buckets.clone(),
            generation: bank.generation.fetch_add(1, Relaxed),
            max_attempts: 1 + u16::from(retries),
        }))
    }
}

#[derive(Default, Clone, Copy)]
pub(crate) struct RoutingRequest<'a> {
    pub index: usize,
    pub model: &'a str,
    pub output_cap: Option<u64>,
    pub identity: Option<(u64, u64)>,
    pub manual: Option<&'a str>,
    pub stream: bool,
    pub manual_requested: bool,
    pub session: Option<&'a str>,
    pub observer: Option<&'a Arc<dyn crate::Observer>>,
    pub order: Option<&'a [String]>,
}
pub(crate) struct Schedule {
    observer: Option<Arc<dyn crate::Observer>>,
    compiled: Arc<Compiled>,
    metrics: Arc<Metrics>,
    model: Arc<str>,
    seq: u64,
    start: Instant,
    attempt_start: Option<Instant>,
    attempt: u16,
    position: Option<u8>,
    target: Option<Arc<str>>,
    session: Option<BindingKey>,
    skipped: u8,
    pub(crate) max_attempts: u16,
    remaining: Vec<usize>,
}

impl Schedule {
    pub(crate) fn cross(&self) -> bool {
        self.compiled.cross
    }
    fn planning_budget(&self) -> std::time::Duration {
        let ms = self
            .compiled
            .plugin
            .as_ref()
            .and_then(|p| p.config.timeout_ms)
            .unwrap_or(1000);
        std::time::Duration::from_millis(ms).saturating_sub(self.start.elapsed())
    }
    fn event(&self, stage: TrafficStage, outcome: &'static str, at: Instant) {
        let plugin = self.compiled.plugin.as_ref();
        let feedback = plugin.and_then(|p| p.sink.as_ref().map(|tx| (p, tx)));
        if feedback.is_none() && self.observer.is_none() {
            return;
        }
        let event = TrafficEvent {
            policy: plugin.map_or_else(|| self.compiled.policy_name.clone(), |p| p.name.clone()),
            model: self.model.clone(),
            generation: self.compiled.generation,
            sequence: self.seq,
            stage,
            deployment: self.target.clone(),
            tier: self.position.map(|i| self.compiled.tiers[i as usize]),
            outcome,
            attempt: self.attempt,
            skipped: self.skipped,
            elapsed: at.elapsed(),
        };
        if let Some(o) = &self.observer {
            let _ = catch_unwind(AssertUnwindSafe(|| o.on_traffic(&event)));
        }
        if let Some((p, tx)) = feedback
            && tx.try_send((p.policy.clone(), event)).is_err()
        {
            self.metrics.dropped.fetch_add(1, Relaxed);
        }
    }
    pub(crate) fn dispatched(&mut self) {
        self.metrics.attempts.fetch_add(1, Relaxed);
        self.attempt += 1;
        self.attempt_start = Some(Instant::now())
    }
    pub(crate) fn end_attempt(&mut self, outcome: &'static str) {
        if let Some(start) = self.attempt_start.take() {
            self.event(TrafficStage::AttemptEnd, outcome, start)
        }
    }
    pub(crate) fn finish(&mut self, phase: crate::state::Phase, complete: bool) {
        let outcome = match phase {
            crate::state::Phase::Completed => "completed",
            crate::state::Phase::Failed => "failed",
            _ => "cancelled",
        };
        if (complete || phase == crate::state::Phase::Completed)
            && self.attempt > 0
            && let (Some((affinity, _)), Some(key), Some(target)) =
                (&self.compiled.affinity, self.session, &self.target)
        {
            let _ = affinity.cache.publish_and_touch(
                key,
                BindingHandle {
                    target: self.compiled.buckets.hash_one(target),
                    version: affinity.now(),
                },
            );
        }
        self.end_attempt(if complete { "completed" } else { outcome });
        self.event(TrafficStage::RequestEnd, outcome, self.start)
    }
}

type Pending = futures_util::future::BoxFuture<'static, Result<(Decision, PlanBuilder)>>;
enum PlanResult {
    Ready(Decision),
    Pending(Pending),
}
#[derive(Clone, Copy)]
struct Ranked<'a> {
    candidate: PlanCandidate<'a>,
    index: usize,
    key: f64,
    tie: u64,
}

impl PreparedRouting {
    fn propose(
        &self,
        g: &Group,
        run: &Schedule,
        req: RoutingRequest<'_>,
        eligible: &impl Fn(usize) -> bool,
        order: &mut SmallVec<[usize; 64]>,
        out: &mut PlanBuilder,
    ) -> Result<PlanResult> {
        let c = &run.compiled;
        let mut rows = SmallVec::<[Ranked<'_>; 64]>::new();
        let mut authorized = false;
        for (i, &id) in g.deployments.iter().enumerate() {
            let d = &self.deployments[id];
            if !eligible(d.route) {
                self.metrics.skips[8].fetch_add(1, Relaxed);
                continue;
            }
            authorized = true;
            if d.config.tokens.as_ref().is_some_and(|t| {
                !req.output_cap
                    .is_some_and(|n| n > 0 && n <= t.max_output_tokens)
            }) {
                continue;
            }
            let tier = c.tiers[i];
            let inflight = d.state.inflight.load(Relaxed);
            let weight = d.config.weight;
            let gate = d.state.gate.load(Relaxed);
            let circuit = if gate == 0 {
                "closed"
            } else if gate == 1 || gate <= d.state.now() {
                "half_open"
            } else {
                "open"
            };
            let key = match c.algorithms[tier as usize] {
                Balance::Weighted => {
                    let bits = c.seed.hash_one((run.seq, i)) >> 12;
                    let u = (bits as f64 + 0.5) / (1u64 << 52) as f64;
                    -u.ln() / f64::from(weight)
                }
                Balance::LeastInflight => 0.,
            };
            let n = g.deployments.len() as u64;
            rows.push(Ranked {
                candidate: PlanCandidate {
                    id: &d.config.id,
                    tier,
                    protocol: &d.config.protocol,
                    weight,
                    inflight,
                    max_inflight: d.config.max_inflight,
                    circuit,
                },
                index: i,
                key,
                tie: (i as u64 + n - run.seq % n) % n,
            });
        }
        if !authorized {
            return Err(Error::Policy {
                status: StatusCode::FORBIDDEN,
                reason: "no_authorized_deployment",
                retry_after: None,
            });
        }
        if rows.is_empty() {
            return Err(Error::Invalid(
                "no compatible deployment output limit".into(),
            ));
        }
        rows.sort_unstable_by(|a, b| {
            let (x, y) = (a.candidate, b.candidate);
            x.tier
                .cmp(&y.tier)
                .then_with(|| match c.algorithms[x.tier as usize] {
                    Balance::Weighted => a.key.total_cmp(&b.key),
                    Balance::LeastInflight => ((x.inflight as u128 + 1) * u128::from(y.weight))
                        .cmp(&((y.inflight as u128 + 1) * u128::from(x.weight))),
                })
                .then(a.tie.cmp(&b.tie))
        });
        // Soft affinity moves a successful target only within its original tier.
        // The policy still has the final say and can remove it.
        if let (Some((affinity, ttl)), Some(key)) = (&c.affinity, run.session)
            && let Ok(Some(h)) = affinity.cache.lookup_and_touch(key)
            && affinity.now().saturating_sub(h.version) < *ttl
            && let Some(i) = rows
                .iter()
                .position(|r| c.buckets.hash_one(r.candidate.id) == h.target)
        {
            let first = rows.partition_point(|r| r.candidate.tier < rows[i].candidate.tier);
            rows[first..=i].rotate_right(1);
        }
        order.extend(rows.iter().map(|r| r.index));
        let Some(p) = &c.plugin else {
            return Ok(PlanResult::Ready(Decision::UseDefault));
        };
        let scope = req
            .identity
            .zip(req.session.filter(|s| !s.is_empty() && s.len() <= 256));
        let hash = if let Some(s) = scope {
            c.buckets.hash_one((&p.config.name, &c.path, req.model, s))
        } else {
            c.seed.hash_one(run.seq)
        };
        let candidates = rows
            .iter()
            .map(|r| r.candidate)
            .collect::<SmallVec<[_; 64]>>();
        let input = PlanInput {
            path: &c.path,
            model: req.model,
            bucket: (hash % 10000) as u16,
            session_bucket: scope.is_some(),
            remaining_ms: run.planning_budget().as_micros().div_ceil(1000) as u64,
            stream: req.stream,
            max_attempts: c.max_attempts,
            candidates: &candidates,
        };
        catch_unwind(AssertUnwindSafe(|| {
            if let Some(job) = p.policy.deferred(&input) {
                return Ok(PlanResult::Pending(job));
            }
            p.policy.plan(&input, out).map(PlanResult::Ready)
        }))
        .unwrap_or_else(|_| Err(Error::Plugin("policy panic".into())))
    }

    fn check_plan(
        run: &mut Schedule,
        order: &mut SmallVec<[usize; 64]>,
        out: &PlanBuilder,
        decision: Decision,
    ) -> Result<()> {
        let invalid = || failure("invalid_routing_plan");
        let c = &run.compiled;
        let can = |cap| {
            c.plugin
                .as_ref()
                .is_some_and(|p| p.config.capabilities.contains(&cap))
        };
        if out.invalid {
            return Err(invalid());
        }
        let indices = out.order.indices();
        if let Some(limit) = out.attempts {
            if !can(Capability::RetryLimit) {
                return Err(invalid());
            }
            run.max_attempts = run.max_attempts.min(limit);
        }
        match decision {
            Decision::Reject(kind) => {
                if !indices.is_empty() || out.attempts.is_some() || !can(Capability::Reject) {
                    return Err(invalid());
                }
                return Err(match kind {
                    RejectKind::Maintenance => failure("routing_maintenance"),
                    RejectKind::Throttled => Error::Policy {
                        status: StatusCode::TOO_MANY_REQUESTS,
                        reason: "routing_throttled",
                        retry_after: Some(1),
                    },
                });
            }
            Decision::UseDefault if indices.is_empty() => return Ok(()),
            Decision::UseDefault => return Err(invalid()),
            Decision::Apply => {}
        }
        if indices.is_empty() || (indices.len() != order.len() && !can(Capability::Subset)) {
            return Err(invalid());
        }
        let mut result = SmallVec::<[usize; 64]>::new();
        let mut mask = 0u8;
        let mut prev = 0;
        for &i in indices {
            let pos = *order.get(i).ok_or_else(invalid)?;
            let tier = c.tiers[pos];
            if tier < prev {
                return Err(invalid());
            }
            prev = tier;
            mask |= 1 << tier;
            result.push(pos);
        }
        if order
            .iter()
            .any(|&i| c.tiers[i] < prev && mask & (1 << c.tiers[i]) == 0)
        {
            return Err(invalid());
        }
        *order = result;
        Ok(())
    }

    pub(super) async fn resolve_tiered<P>(
        &self,
        g: &Group,
        c: &Arc<Compiled>,
        req: RoutingRequest<'_>,
        eligible: &impl Fn(usize) -> bool,
        origin: &mut impl FnMut(usize) -> Result<Option<P>>,
    ) -> Result<(Selection, P)> {
        use futures_util::FutureExt;
        let session = req
            .identity
            .zip(req.session.filter(|s| !s.is_empty() && s.len() <= 256))
            .map(|((tenant, credential), id)| BindingKey {
                tenant,
                credential,
                scope: c.buckets.hash_one((&c.path, req.model, id)),
            });
        let mut run = Schedule {
            observer: req.observer.filter(|o| o.traffic_enabled()).cloned(),
            session,
            compiled: c.clone(),
            metrics: self.metrics.clone(),
            model: if g.wildcard {
                req.model.into()
            } else {
                g.model_label.clone()
            },
            seq: g.sequence.fetch_add(1, Relaxed),
            start: Instant::now(),
            attempt_start: None,
            attempt: 0,
            position: None,
            target: None,
            skipped: 0,
            max_attempts: c.max_attempts,
            remaining: Vec::new(),
        };
        let mut order = SmallVec::<[usize; 64]>::new();
        let mut out = PlanBuilder::default();
        let plan = match self.propose(g, &run, req, eligible, &mut order, &mut out) {
            Ok(PlanResult::Pending(job)) => match tokio::time::timeout(
                run.planning_budget(),
                AssertUnwindSafe(job).catch_unwind(),
            )
            .await
            {
                Ok(Ok(Ok((d, b)))) => {
                    out = b;
                    Ok(d)
                }
                _ => Err(failure("routing_policy_error")),
            },
            Ok(PlanResult::Ready(d)) => Ok(d),
            Err(e) if order.is_empty() => Err(e),
            Err(_) => Err(failure("routing_policy_error")),
        };
        // A synchronous Rust callback cannot be preempted. Discard late results.
        let plan = if c.plugin.is_some() && !order.is_empty() && run.planning_budget().is_zero() {
            Err(failure("routing_policy_error"))
        } else {
            plan
        };
        let result = (|| {
            match plan {
                Ok(d) => Self::check_plan(&mut run, &mut order, &out, d)?,
                Err(_)
                    if !order.is_empty()
                        && !out.invalid
                        && c.plugin
                            .as_ref()
                            .is_some_and(|p| p.config.on_error == OnError::Builtin) =>
                {
                    self.metrics.fallback.fetch_add(1, Relaxed);
                }
                Err(e) => return Err(e),
            }
            self.admit(g, req.model, &order, req.output_cap, eligible, origin)
        })();
        self.metrics
            .micros
            .fetch_add(run.start.elapsed().as_micros() as u64, Relaxed);
        match result {
            Ok((mut selection, permit)) => {
                let rank = order
                    .iter()
                    .position(|&i| self.deployments[g.deployments[i]].route == selection.route)
                    .expect("admitted candidate");
                let pos = order[rank];
                run.skipped = rank as u8;
                run.position = Some(pos as u8);
                run.target = Some(selection.lease.id());
                self.metrics.selected[c.tiers[pos] as usize].fetch_add(1, Relaxed);
                if c.cross && run.max_attempts > 1 {
                    run.remaining.extend_from_slice(&order[rank + 1..]);
                }
                run.event(TrafficStage::Decision, "selected", run.start);
                selection.schedule = Some(run);
                Ok((selection, permit))
            }
            Err(e) => {
                let reason = match &e {
                    Error::Policy { reason, .. } => *reason,
                    _ => "rejected",
                };
                if matches!(reason, "routing_policy_error" | "invalid_routing_plan") {
                    self.metrics.errors.fetch_add(1, Relaxed);
                }
                self.metrics.rejected.fetch_add(1, Relaxed);
                run.event(TrafficStage::Decision, reason, run.start);
                run.event(TrafficStage::RequestEnd, reason, run.start);
                Err(e)
            }
        }
    }

    pub(crate) fn next_domain<P>(
        &self,
        index: usize,
        model: &str,
        run: &mut Schedule,
        output: Option<u64>,
        eligible: impl Fn(usize) -> bool,
        mut origin: impl FnMut(usize) -> Result<Option<P>>,
    ) -> Result<(Selection, P)> {
        let g = self
            .groups
            .get(&index)
            .and_then(|groups| Self::group_for(groups, model))
            .ok_or_else(|| failure("no_retry_target"))?;
        let remaining = &mut run.remaining;
        let deployment = |i: usize| &self.deployments[g.deployments[i]];
        let previous = &deployment(run.position.expect("selected") as usize)
            .config
            .quota;
        remaining.retain(|&i| deployment(i).config.quota != *previous);
        if remaining.is_empty() {
            return Err(failure("no_retry_target"));
        }
        let (s, p) = self.admit(g, model, remaining, output, &eligible, &mut origin)?;
        let rank = remaining
            .iter()
            .position(|&i| deployment(i).route == s.route)
            .expect("admitted");
        run.position = Some(remaining[rank] as u8);
        run.target = Some(s.lease.id());
        run.skipped = rank as u8;
        remaining.drain(..=rank);
        Ok((s, p))
    }
}

#[derive(Default)]
pub(super) struct Blocked {
    busy: bool,
    unknown: bool,
    earliest: Option<u64>,
}
impl Blocked {
    pub(super) fn skip(
        &mut self,
        m: &Metrics,
        index: usize,
        cause: Option<crate::access::Rejection>,
    ) {
        use crate::access::Rejection;
        m.skips[index].fetch_add(1, Relaxed);
        match cause {
            Some(Rejection::Rate { retry_after }) => {
                self.earliest = Some(self.earliest.map_or(retry_after, |v| v.min(retry_after)))
            }
            Some(Rejection::TokenQuota) => self.unknown = true,
            _ => {
                self.busy = true;
                self.unknown = true
            }
        }
    }
    pub(super) fn gate(&mut self, m: &Metrics, state: &State, gate: u64, now: u64) {
        if gate > now {
            self.busy |= state.limited_until.load(Relaxed) < gate;
            self.skip(
                m,
                0,
                Some(crate::access::Rejection::Rate {
                    retry_after: (gate - now).div_ceil(1_000_000_000),
                }),
            )
        } else {
            self.skip(m, 0, None)
        }
    }
    pub(super) fn error(self) -> Error {
        let (status, reason) = if self.busy {
            (StatusCode::SERVICE_UNAVAILABLE, "no_available_deployment")
        } else {
            (StatusCode::TOO_MANY_REQUESTS, "deployment_rate_limited")
        };
        Error::Policy {
            status,
            reason,
            retry_after: if self.unknown { None } else { self.earliest },
        }
    }
}
