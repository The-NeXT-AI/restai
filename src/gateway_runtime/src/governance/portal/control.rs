//! Versioned, node-scoped control policies. No credentials or writable paths on this wire.
use super::*;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct RuntimeLimits {
    pub max_reading: Option<usize>,
    pub max_inflight: Option<usize>,
    pub requests_per_minute: Option<u32>,
    pub tokens_per_minute: Option<u32>,
    pub max_input_tokens: Option<u64>,
    pub max_output_tokens: Option<u64>,
}
impl RuntimeLimits {
    pub fn validate(&self) -> Result<()> {
        if [self.max_reading, self.max_inflight]
            .into_iter()
            .flatten()
            .any(|v| !(1..=1_000_000).contains(&v))
            || [self.requests_per_minute, self.tokens_per_minute]
                .into_iter()
                .flatten()
                .any(|v| v == 0)
            || [self.max_input_tokens, self.max_output_tokens]
                .into_iter()
                .flatten()
                .any(|v| !(1..=1_000_000_000).contains(&v))
        {
            return Err(Error::Config("invalid control runtime limits".into()));
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct VersionedLimits {
    pub revision: u64,
    pub limits: RuntimeLimits,
}
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct IdentityPolicy {
    pub parent: Option<VersionedLimits>,
    pub key: Option<VersionedLimits>,
    pub tenant: Option<VersionedLimits>,
}
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ModelCapabilities {
    /// Only locally installed client protocols may be selected; None preserves local exposure.
    pub client_protocols: Option<Vec<String>>,
    pub modalities: Option<Vec<String>>,
    pub streaming: Option<bool>,
    pub tools: Option<bool>,
    pub max_input_tokens: Option<u64>,
    pub max_output_tokens: Option<u64>,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderPolicy {
    pub code: String,
    #[serde(default)]
    pub limits: RuntimeLimits,
    pub supplier_id: Option<String>,
    pub credential_version: Option<String>,
    #[serde(default = "active")]
    pub state: String,
    pub disabled_until_ms: Option<u64>,
}
fn active() -> String {
    "active".into()
}
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelPolicy {
    pub model: String,
    pub capabilities: ModelCapabilities,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelLimits {
    pub model: String,
    pub limits: RuntimeLimits,
}
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct RequestLimits {
    pub max_request_bytes: Option<usize>,
    pub max_response_bytes: Option<usize>,
    pub body_timeout_secs: Option<u64>,
    pub stream_idle_timeout_secs: Option<u64>,
    pub max_stream_secs: Option<u64>,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ControlSnapshot {
    pub revision: u64,
    pub environment: String,
    pub node_group: String,
    pub node_id: String,
    /// Explicitly NOT a distributed global limiter. Administrators allocate per-node shares.
    pub limits_scope: String,
    #[serde(default)]
    pub providers: Vec<ProviderPolicy>,
    #[serde(default)]
    pub models: Vec<ModelPolicy>,
    #[serde(default)]
    pub channels: Vec<ChannelLimits>,
    #[serde(default)]
    pub request_limits: RequestLimits,
}
fn identity(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}
impl ControlSnapshot {
    pub fn validate(&self, catalog: &crate::config::Catalog) -> Result<()> {
        if self.revision == 0
            || self.revision > 9_007_199_254_740_991
            || self.limits_scope != "per_node"
            || !identity(&self.environment)
            || !identity(&self.node_group)
            || !identity(&self.node_id)
            || self.providers.len() > 256
            || self.models.len() > 4096
            || self.channels.len() > 4096
        {
            return Err(Error::Config(
                "invalid control snapshot scope or capacity".into(),
            ));
        }
        let providers: HashSet<_> = catalog.providers.iter().map(|p| p.code.as_str()).collect();
        let models: HashSet<_> = catalog.models.iter().map(|m| m.id.as_str()).collect();
        let mut seen = HashSet::new();
        for p in &self.providers {
            p.limits.validate()?;
            if p.limits.max_reading.is_some() {
                return Err(Error::Config(
                    "provider reading limits must be identity-scoped".into(),
                ));
            }
            if !providers.contains(p.code.as_str())
                || !seen.insert(&p.code)
                || !matches!(p.state.as_str(), "active" | "draining" | "disabled")
                || p.supplier_id.as_deref().is_some_and(|s| !identity(s))
                || p.credential_version.as_ref().is_some_and(|s| {
                    s.is_empty() || s.len() > 128 || !s.bytes().all(|b| b.is_ascii_graphic())
                })
            {
                return Err(Error::Config("invalid control provider".into()));
            }
        }
        let mut seen = HashSet::new();
        for m in &self.models {
            if !models.contains(m.model.as_str()) || !seen.insert(&m.model) {
                return Err(Error::Config("invalid control model".into()));
            }
            RuntimeLimits {
                max_input_tokens: m.capabilities.max_input_tokens,
                max_output_tokens: m.capabilities.max_output_tokens,
                ..Default::default()
            }
            .validate()?;
            if m.capabilities.modalities.as_ref().is_some_and(|modes| {
                modes.len() > 5
                    || modes.iter().any(|m| {
                        !matches!(
                            m.as_str(),
                            "text" | "image" | "audio" | "video" | "document"
                        )
                    })
                    || modes.iter().collect::<HashSet<_>>().len() != modes.len()
            }) {
                return Err(Error::Config("invalid model modalities".into()));
            }
            if m.capabilities.client_protocols.as_ref().is_some_and(|ps| {
                ps.len() > 16
                    || ps.iter().any(|p| !identity(p))
                    || ps.iter().collect::<HashSet<_>>().len() != ps.len()
            }) {
                return Err(Error::Config("invalid control client protocols".into()));
            }
        }
        let mut seen = HashSet::new();
        for c in &self.channels {
            c.limits.validate()?;
            if c.limits.max_reading.is_some() {
                return Err(Error::Config(
                    "channel reading limits must be identity-scoped".into(),
                ));
            }
            if !models.contains(c.model.as_str()) || !seen.insert(&c.model) {
                return Err(Error::Config("invalid control channel".into()));
            }
        }
        let q = &self.request_limits;
        if [q.max_request_bytes, q.max_response_bytes]
            .into_iter()
            .flatten()
            .any(|v| v == 0 || v > 1024 * 1024 * 1024)
            || [
                q.body_timeout_secs,
                q.stream_idle_timeout_secs,
                q.max_stream_secs,
            ]
            .into_iter()
            .flatten()
            .any(|v| v == 0 || v > 86400)
        {
            return Err(Error::Config("invalid control request limits".into()));
        }
        Ok(())
    }
    pub fn apply_request_limits(&self, c: &mut crate::config::Config) {
        let q = &self.request_limits;
        if let Some(v) = q.max_request_bytes {
            c.max_request_bytes = c.max_request_bytes.min(v);
        }
        if let Some(v) = q.max_response_bytes {
            c.max_response_bytes = c.max_response_bytes.min(v);
        }
        if let Some(v) = q.body_timeout_secs {
            c.body_timeout_secs = c.body_timeout_secs.min(v);
        }
        if let Some(v) = q.stream_idle_timeout_secs {
            c.stream_idle_timeout_secs = c.stream_idle_timeout_secs.min(v);
        }
        if let Some(v) = q.max_stream_secs {
            c.max_stream_secs = c.max_stream_secs.min(v);
        }
    }
    pub fn permits(&self, model: &str, protocol: &str) -> bool {
        self.models
            .iter()
            .find(|m| m.model == model)
            .and_then(|m| m.capabilities.client_protocols.as_ref())
            .is_none_or(|ps| ps.iter().any(|p| p == protocol))
    }
}
#[derive(Debug, Clone)]
pub struct Channel {
    pub revision: u64,
    pub provider: String,
    pub model: String,
    pub provider_limits: RuntimeLimits,
    pub limits: RuntimeLimits,
    pub supplier_id: Option<String>,
    pub state: String,
    pub disabled_until_ms: Option<u64>,
    pub capabilities: Vec<ModelCapabilities>,
    pub key_pool: Option<crate::config::ChannelKeys>,
    pub report_channel: bool,
    unavailable: bool,
}
impl Channel {
    pub fn available(&self) -> bool {
        !self.unavailable
            && self.key_pool.as_ref().is_none_or(|keys| keys.available())
            && (self.state == "active"
                || (self.state == "disabled"
                    && self.disabled_until_ms.is_some_and(|v| v <= millis())))
    }
}
impl crate::config::Catalog {
    pub(crate) fn control_channel(&self, model: &str, anchor: &str) -> Option<Arc<Channel>> {
        let control = self.control.as_ref();
        let model_entry = self.models.iter().find(|m| m.id == model)?;
        let provider = self
            .providers
            .iter()
            .find(|p| p.code == model_entry.provider)?;
        let p = control.and_then(|c| c.providers.iter().find(|p| p.code == model_entry.provider));
        let limits = control
            .and_then(|ctl| ctl.channels.iter().find(|c| c.model == model))
            .map(|c| c.limits.clone())
            .unwrap_or_default();
        Some(Arc::new(Channel {
            revision: control.map_or(0, |c| c.revision),
            provider: model_entry.provider.clone(),
            unavailable: provider.unavailable,
            key_pool: provider.key_pool.clone(),
            report_channel: provider.report_channel,
            model: model.into(),
            provider_limits: p.map(|p| p.limits.clone()).unwrap_or_default(),
            limits,
            supplier_id: p.and_then(|p| p.supplier_id.clone()),
            state: p.map(|p| p.state.clone()).unwrap_or_else(active),
            disabled_until_ms: p.and_then(|p| p.disabled_until_ms),
            capabilities: control
                .into_iter()
                .flat_map(|c| c.models.iter())
                .filter(|m| m.model == model || m.model == anchor)
                .map(|m| m.capabilities.clone())
                .collect(),
        }))
    }
}

// A bounded, Portal-only bank. Updates keep used counts and never recreate an RPM/TPM burst.
// Fixed monotonic minute windows, not rolling RPM/TPM. Conservative token reservations are not refunded.
#[derive(Default)]
struct Bucket {
    revision: u64,
    limits: RuntimeLimits,
    reading: usize,
    inflight: usize,
    epoch: u64,
    requests: u64,
    tokens: u64,
}
#[derive(Default)]
pub(super) struct Governor {
    buckets: Mutex<HashMap<String, Bucket>>,
    epoch: std::sync::OnceLock<Instant>,
}
#[derive(Clone)]
pub(super) struct Scope {
    pub id: String,
    pub policy: VersionedLimits,
}
#[derive(Clone, Copy)]
struct Counters {
    reading: bool,
    inflight: bool,
    rate: bool,
    channel_only: bool,
}
impl Governor {
    fn now(&self) -> u64 {
        self.epoch.get_or_init(Instant::now).elapsed().as_secs() / 60
    }
    pub fn acquire(
        self: &Arc<Self>,
        scopes: Vec<Scope>,
        reading: bool,
        inflight: bool,
        rate: bool,
        tokens: u64,
        capacity: usize,
    ) -> Result<Permit> {
        self.acquire_scoped(
            scopes,
            Counters {
                reading,
                inflight,
                rate,
                channel_only: false,
            },
            tokens,
            capacity,
        )
    }
    pub(super) fn acquire_attempt(
        self: &Arc<Self>,
        scopes: Vec<Scope>,
        tokens: u64,
        capacity: usize,
    ) -> Result<Permit> {
        self.acquire_scoped(
            scopes,
            Counters {
                reading: false,
                inflight: true,
                rate: true,
                channel_only: true,
            },
            tokens,
            capacity,
        )
    }
    fn acquire_scoped(
        self: &Arc<Self>,
        scopes: Vec<Scope>,
        counters: Counters,
        tokens: u64,
        capacity: usize,
    ) -> Result<Permit> {
        let Counters {
            reading,
            inflight,
            rate,
            channel_only,
        } = counters;
        let mut bank = self.buckets.lock().map_err(|_| unavailable())?;
        let epoch = self.now();
        let missing = scopes.iter().filter(|s| !bank.contains_key(&s.id)).count();
        if bank.len().saturating_add(missing) > capacity {
            return Err(unavailable());
        }
        for scope in &scopes {
            scope.policy.limits.validate()?;
            let b = bank.entry(scope.id.clone()).or_default();
            if scope.policy.revision > b.revision {
                b.revision = scope.policy.revision;
                b.limits = scope.policy.limits.clone();
            } else if scope.policy.revision == b.revision && b.limits != scope.policy.limits {
                return Err(unavailable());
            }
            if epoch > b.epoch {
                b.epoch = epoch;
                b.requests = 0;
                b.tokens = 0;
            }
        }
        for scope in &scopes {
            let b = &bank[&scope.id];
            let count = !channel_only
                || scope.id.starts_with("provider:")
                || scope.id.starts_with("channel:");
            if (count && reading && b.limits.max_reading.is_some_and(|n| b.reading >= n))
                || (count && inflight && b.limits.max_inflight.is_some_and(|n| b.inflight >= n))
                || (count
                    && rate
                    && b.limits
                        .requests_per_minute
                        .is_some_and(|n| b.requests >= u64::from(n)))
                || b.limits
                    .tokens_per_minute
                    .is_some_and(|n| b.tokens.saturating_add(tokens) > u64::from(n))
            {
                return Err(policy(
                    http::StatusCode::TOO_MANY_REQUESTS,
                    "runtime_limit_exceeded",
                ));
            }
        }
        for scope in &scopes {
            let b = bank.get_mut(&scope.id).expect("registered scope");
            let count = !channel_only
                || scope.id.starts_with("provider:")
                || scope.id.starts_with("channel:");
            b.reading += usize::from(reading && count);
            b.inflight += usize::from(inflight && count);
            b.requests = b.requests.saturating_add(u64::from(rate && count));
            b.tokens = b.tokens.saturating_add(tokens);
        }
        Ok(Permit {
            governor: self.clone(),
            scopes,
            reading,
            inflight,
            channel_only,
        })
    }
    pub fn transition(&self, p: &mut Permit) -> Result<()> {
        let mut bank = self.buckets.lock().map_err(|_| unavailable())?;
        if p.inflight {
            return Ok(());
        }
        if p.scopes.iter().any(|s| {
            bank[&s.id]
                .limits
                .max_inflight
                .is_some_and(|v| bank[&s.id].inflight >= v)
        }) {
            return Err(policy(
                http::StatusCode::TOO_MANY_REQUESTS,
                "runtime_limit_exceeded",
            ));
        }
        for scope in &p.scopes {
            let b = bank.get_mut(&scope.id).expect("registered scope");
            if p.reading {
                b.reading -= 1;
            }
            b.inflight += 1;
        }
        p.reading = false;
        p.inflight = true;
        Ok(())
    }
}
pub(super) struct Permit {
    governor: Arc<Governor>,
    pub scopes: Vec<Scope>,
    reading: bool,
    inflight: bool,
    channel_only: bool,
}
impl Drop for Permit {
    fn drop(&mut self) {
        if let Ok(mut bank) = self.governor.buckets.lock() {
            for s in &self.scopes {
                if self.channel_only
                    && !s.id.starts_with("provider:")
                    && !s.id.starts_with("channel:")
                {
                    continue;
                }
                if let Some(b) = bank.get_mut(&s.id) {
                    b.reading -= usize::from(self.reading);
                    b.inflight -= usize::from(self.inflight);
                }
            }
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ControlStatus {
    pub schema_version: u32,
    pub sequence: u64,
    pub node_id: String,
    pub boot: String,
    pub environment: String,
    pub node_group: String,
    pub desired_version: Option<String>,
    pub applied_version: Option<String>,
    pub desired_revision: u64,
    pub applied_revision: u64,
    pub state: String,
    pub error_code: Option<String>,
    pub last_sync_ms: u64,
    pub last_applied_ms: u64,
    pub capabilities: Vec<String>,
    pub credential_versions: HashMap<String, String>,
}
impl Portal {
    pub(crate) fn control_ready(&self) -> bool {
        self.shared.control_status.lock().is_ok_and(|s| {
            s.desired_revision == 0
                || (s.state == "applied"
                    && s.desired_version == s.applied_version
                    && millis().saturating_sub(s.last_sync_ms)
                        <= self.shared.config.control_max_stale_secs * 1000)
        })
    }
    pub fn control_status(&self) -> ControlStatus {
        self.shared
            .control_status
            .lock()
            .expect("control status")
            .clone()
    }
    pub fn catalog_result(&self, catalog: &crate::config::Catalog, accepted: bool) {
        if let Ok(mut status) = self.shared.control_status.lock() {
            if status.desired_version.as_deref() != Some(&catalog.version) {
                return;
            }
            if accepted {
                status.applied_version = Some(catalog.version.clone());
                status.applied_revision = catalog.control.as_ref().map_or(0, |c| c.revision);
                status.state = "applied".into();
                status.error_code = None;
                status.last_applied_ms = millis();
                status.credential_versions = catalog
                    .control
                    .as_ref()
                    .map(|c| {
                        c.providers
                            .iter()
                            .filter_map(|p| {
                                p.credential_version
                                    .as_ref()
                                    .map(|v| (p.code.clone(), v.clone()))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
            } else {
                status.state = "rejected".into();
                status.error_code = Some("CONFIG_REJECTED".into());
            }
        }
        self.worker.unpark();
    }
}

fn check_modalities(request: &crate::protocol::GenerateRequest, allowed: &[String]) -> Result<()> {
    for part in request.messages.iter().flat_map(|m| m.content.iter()) {
        let kind = match part {
            crate::protocol::Content::Media(m) => match m.kind {
                crate::protocol::MediaKind::Image => "image",
                crate::protocol::MediaKind::Audio => "audio",
                crate::protocol::MediaKind::Video => "video",
                crate::protocol::MediaKind::Document => "document",
            },
            _ => "text",
        };
        if !allowed.iter().any(|v| v == kind) {
            return Err(policy(
                http::StatusCode::BAD_REQUEST,
                "model_modality_disabled",
            ));
        }
    }
    Ok(())
}

fn min_bound(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}
pub(super) fn runtime_scopes(binding: &Binding) -> Vec<Scope> {
    let mut scopes = Vec::new();
    if let Some(p) = &binding.runtime_policy.tenant {
        scopes.push(Scope {
            id: format!("tenant:{}", binding.tenant_id),
            policy: p.clone(),
        });
    }
    if let (Some(p), Some(d)) = (&binding.runtime_policy.parent, &binding.delegation) {
        scopes.push(Scope {
            id: format!("key:{}", d.parent_key_id),
            policy: p.clone(),
        });
    }
    if let Some(p) = &binding.runtime_policy.key {
        scopes.push(Scope {
            id: format!("key:{}", binding.key_id),
            policy: p.clone(),
        });
    }
    scopes
}
impl Ticket {
    pub(crate) fn bind_runtime_channel(&mut self, channel: Option<Arc<Channel>>) {
        self.runtime_channel = channel;
    }
    pub(crate) fn end_reading(&mut self) -> Result<()> {
        if let Some(p) = &self.identity_permit {
            let mut p = p.lock().map_err(|_| unavailable())?;
            self.portal.shared.governor.transition(&mut p)?;
        }
        Ok(())
    }
    pub(crate) fn admit_runtime(
        &mut self,
        chain: &crate::buffer::BufferChain,
        model: &str,
        metering: Option<&str>,
        adapter: &dyn crate::protocol::ProtocolAdapter,
        stream: bool,
    ) -> Result<()> {
        if self.runtime_permit.is_some() {
            return Err(unavailable());
        }
        let mut scopes = self.runtime_scopes.clone();
        let mut max_input = None;
        let mut max_output = None;
        let mut tools = true;
        for scope in &scopes {
            max_input = min_bound(max_input, scope.policy.limits.max_input_tokens);
            max_output = min_bound(max_output, scope.policy.limits.max_output_tokens);
        }
        if let Some(c) = &self.runtime_channel {
            if !c.available() {
                return Err(policy(
                    http::StatusCode::SERVICE_UNAVAILABLE,
                    "channel_unavailable",
                ));
            }
            scopes.push(Scope {
                id: format!("provider:{}", c.provider),
                policy: VersionedLimits {
                    revision: c.revision,
                    limits: c.provider_limits.clone(),
                },
            });
            scopes.push(Scope {
                id: format!("channel:{}", c.model),
                policy: VersionedLimits {
                    revision: c.revision,
                    limits: c.limits.clone(),
                },
            });
            for caps in &c.capabilities {
                if stream && caps.streaming == Some(false) {
                    return Err(policy(
                        http::StatusCode::BAD_REQUEST,
                        "model_streaming_disabled",
                    ));
                }
                tools &= caps.tools != Some(false);
                max_input = min_bound(max_input, caps.max_input_tokens);
                max_output = min_bound(max_output, caps.max_output_tokens);
            }
            max_input = min_bound(max_input, c.limits.max_input_tokens);
            max_input = min_bound(max_input, c.provider_limits.max_input_tokens);
            max_output = min_bound(max_output, c.limits.max_output_tokens);
            max_output = min_bound(max_output, c.provider_limits.max_output_tokens);
        }
        if let Some(c) = &self.runtime_channel
            && c.capabilities.iter().any(|caps| caps.modalities.is_some())
        {
            let request =
                crate::access::inspect_chain(chain, |v| adapter.decode_request(v.to_owned()))?;
            for caps in &c.capabilities {
                if let Some(allowed) = &caps.modalities {
                    check_modalities(&request, allowed)?;
                }
            }
        }
        if !tools
            && crate::access::inspect_chain(chain, |v| {
                Ok(v.at("tools").as_array().is_some_and(|a| !a.is_empty())
                    || v.at("functions").as_array().is_some_and(|a| !a.is_empty()))
            })?
        {
            return Err(policy(
                http::StatusCode::BAD_REQUEST,
                "model_tools_disabled",
            ));
        }
        let tpm = scopes
            .iter()
            .any(|s| s.policy.limits.tokens_per_minute.is_some());
        let mut tokens = 0;
        if tpm || max_input.is_some() || max_output.is_some() {
            let facts = crate::access::inspect_chain(chain, |v| {
                super::metering::inspect_request(
                    self.binding
                        .models
                        .iter()
                        .find(|m| m.model == metering.unwrap_or(model)),
                    adapter,
                    v,
                    stream,
                    model,
                )
            })?;
            if !facts.model_matches
                || facts
                    .output_cap
                    .is_some_and(|c| max_output.is_some_and(|v| c > v))
            {
                return Err(policy(
                    http::StatusCode::BAD_REQUEST,
                    "runtime_token_bounds_exceeded",
                ));
            }
            let quote = self
                .binding
                .models
                .iter()
                .find(|m| m.model == metering.unwrap_or(model));
            let input = max_input.or_else(|| quote.and_then(|m| m.max_input_tokens));
            // Caller caps stay optional: the scope or model output limit
            // bounds the charge when the request declares none.
            let cap = facts
                .output_cap
                .or(max_output)
                .or_else(|| quote.and_then(|m| m.max_output_tokens));
            if tpm && (input.is_none() || cap.is_none()) {
                return Err(policy(
                    http::StatusCode::BAD_REQUEST,
                    "runtime_token_bounds_required",
                ));
            }
            if let (Some(input), Some(cap)) = (input, cap) {
                tokens = input.checked_add(cap).ok_or_else(unavailable)?;
                self.runtime_bounds = Some((Some(input), cap));
            } else if let Some(input) = input {
                self.runtime_bounds = Some((Some(input), 0));
            } else if let Some(cap) = cap {
                self.runtime_bounds = Some((None, cap));
            }
        }
        if scopes.is_empty() {
            return Ok(());
        }
        // All scope checks and charges commit under one lock. A rejected identity TPM
        // reservation cannot consume a supplier RPM slot or leak concurrency.
        let permit = self.portal.shared.governor.acquire_attempt(
            scopes,
            tokens,
            self.portal.shared.config.cache_capacity,
        )?;
        self.runtime_permit = Some(permit);
        Ok(())
    }
}

#[cfg(test)]
#[path = "control_tests.rs"]
mod tests;
