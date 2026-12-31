use crate::{
    AuthPolicy, EnvSecrets, GatewayBody, GatewayConfig, HostContext, InstanceLimits, Observer,
    SecretProvider, TaskStatus,
    config::secrets::ResolvedSecrets,
    gateway::engine::{PreparedGateway, Resources},
    integrations::tasks::{Activity, Kind, Tasks},
};
use crate::{Error, Result, plugin::Registry};
use bytes::Bytes;
use http::{Request, Response};
use http_body::Body;
use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{
        Arc, RwLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Mutex, Semaphore};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstanceStatus {
    Running,
    Draining,
    Stopped,
}
#[derive(Debug, Clone)]
pub struct Capabilities {
    /// Compiled into the shared native runtime; not the installed registry set.
    pub compiled_protocols: Vec<&'static str>,
    pub configured_protocols: Vec<String>,
    /// Whether the shared native runtime was compiled with JavaScript support.
    pub javascript_enabled: bool,
}
#[derive(Debug, Clone)]
pub struct Status {
    #[cfg(feature = "otel")]
    pub otel: Option<crate::telemetry::OtelStatus>,
    pub telemetry_exporter: Option<crate::telemetry::ExporterStatus>,
    pub accounting: Option<crate::access::AccountingStatus>,
    pub state: InstanceStatus,
    pub generation: u64,
    pub live_generations: usize,
    pub tasks: TaskStatus,
    pub buffered_body_bytes: usize,
    /// SDK JavaScript executors/cleanup cannot be observed or joined externally.
    pub javascript_cleanup_untracked: bool,
}
impl Status {
    pub fn native_idle(&self) -> bool {
        self.tasks.is_idle()
            && self.buffered_body_bytes == 0
            && self
                .accounting
                .as_ref()
                .is_none_or(|a| a.pending == 0 && a.healthy)
    }
}
#[derive(Debug, Clone)]
pub struct ReloadReport {
    pub generation: u64,
    pub live_generations: usize,
}
#[derive(Debug, Clone)]
pub struct ShutdownReport {
    pub status: Status,
    /// Includes native jobs, output ownership and any SDK cleanup we cannot verify.
    pub fully_drained: bool,
}
pub(crate) struct Generation {
    imports: crate::config::federation::ImportPolicy,
    pub(crate) id: u64,
    pub(crate) gateway: Arc<PreparedGateway>,
    config: GatewayConfig,
    capabilities: Capabilities,
}
struct State {
    state: InstanceStatus,
    current: Option<Arc<Generation>>,
    last_generation: u64,
    generations: Vec<Weak<Generation>>,
    js_untracked: bool,
}
struct Instance {
    live: arc_swap::ArcSwapOption<Generation>,
    accepting: AtomicBool,
    state: RwLock<State>,
    reload: Mutex<()>,
    base_registry: Registry,
    auth: AuthPolicy,
    secrets: Arc<dyn SecretProvider>,
    observer: Arc<dyn Observer>,
    base_dir: Option<PathBuf>,
    limits: InstanceLimits,
    resources: Arc<Resources>,
    tasks: Arc<Tasks>,
}
impl Drop for Instance {
    fn drop(&mut self) {
        self.tasks.stop.cancel();
    }
}
pub(crate) struct RequestLease {
    pub(crate) generation: Arc<Generation>,
    _activity: Activity,
    _instance: Arc<Instance>,
}
#[derive(Clone)]
pub struct EmbeddedGateway {
    inner: Arc<Instance>,
}
#[derive(Clone)]
pub struct GatewayControl {
    inner: Arc<Instance>,
}
pub struct Builder {
    imports: crate::config::federation::ImportPolicy,
    config: GatewayConfig,
    registry: Registry,
    auth: Option<AuthPolicy>,
    secrets: Arc<dyn SecretProvider>,
    observer: Arc<dyn Observer>,
    base_dir: Option<PathBuf>,
    limits: InstanceLimits,
    tool_config: Option<crate::server_tools::ServerToolsConfig>,
}
fn provider_config(text: &str) -> Result<(GatewayConfig, crate::config::federation::ImportPolicy)> {
    let mut file: toml::Value = toml::from_str(text).map_err(|e| Error::Config(e.to_string()))?;
    let imports = crate::config::federation::ImportPolicy::extract(&mut file)?;
    let config = file
        .try_into::<crate::config::Config>()
        .map_err(|e| Error::Config(e.to_string()))?;
    Ok((config.into(), imports))
}

impl Builder {
    pub fn server_tools(mut self, config: crate::server_tools::ServerToolsConfig) -> Self {
        self.tool_config = Some(config);
        self
    }

    pub fn registry(mut self, registry: Registry) -> Self {
        self.registry = registry;
        self
    }
    pub fn auth(mut self, auth: AuthPolicy) -> Self {
        self.auth = Some(auth);
        self
    }
    pub fn secrets(mut self, provider: Arc<dyn SecretProvider>) -> Self {
        self.secrets = provider;
        self
    }
    pub fn observer(mut self, observer: Arc<dyn Observer>) -> Self {
        self.observer = observer;
        self
    }
    /// Required for file-backed SDK JavaScript. Never inferred from the host CWD.
    pub fn base_dir(mut self, base: impl Into<PathBuf>) -> Self {
        self.base_dir = Some(base.into());
        self
    }
    pub fn limits(mut self, limits: InstanceLimits) -> Self {
        self.limits = limits;
        self
    }
    pub async fn build(self) -> Result<EmbeddedGateway> {
        if tokio::runtime::Handle::try_current().is_err() {
            return Err(Error::Config(
                "build requires an active Tokio runtime".into(),
            ));
        }
        if self.limits.max_json_jobs == 0
            || self.limits.max_upstream_drains == 0
            || self.limits.max_json_jobs > Semaphore::MAX_PERMITS
            || self.limits.max_upstream_drains > Semaphore::MAX_PERMITS
            || self.limits.max_live_generations < 2
            || self.limits.max_host_metadata_bytes == 0
        {
            return Err(Error::Config("invalid embed instance limits".into()));
        }
        let auth = match (
            self.auth,
            self.config.access.is_some() || self.config.portal.is_some(),
        ) {
            (None, true) => AuthPolicy::HostManaged,
            (Some(_), true) => {
                return Err(Error::Config(
                    "select access or legacy auth, not both".into(),
                ));
            }
            (Some(auth), false) => auth,
            (None, false) => return Err(Error::Config("select an explicit AuthPolicy".into())),
        };
        if self
            .config
            .portal
            .as_ref()
            .is_some_and(|p| !p.journal.is_absolute())
        {
            return Err(Error::Config(
                "embedded portal WAL requires absolute path".into(),
            ));
        }
        if self
            .config
            .access
            .as_ref()
            .and_then(|a| a.accounting.as_ref())
            .is_some_and(|a| !a.journal.is_absolute())
        {
            return Err(Error::Config(
                "embedded accounting requires an absolute journal path".into(),
            ));
        }
        if self
            .config
            .observability
            .report_file
            .as_ref()
            .is_some_and(|p| !p.is_absolute())
        {
            return Err(Error::Config(
                "embedded telemetry report_file must be absolute".into(),
            ));
        }
        if self
            .config
            .observability
            .otel
            .ca_file
            .as_ref()
            .is_some_and(|p| !p.is_absolute())
        {
            return Err(Error::Config(
                "embedded OTel CA file must be absolute".into(),
            ));
        }
        if self.config.logging.file_paths().any(|p| !p.is_absolute()) {
            return Err(Error::Config(
                "embedded logging file paths must be absolute".into(),
            ));
        }
        let mut config = self.config.legacy(&auth);
        resolve_tokenizer_paths(&mut config, self.base_dir.as_ref())?;
        let mut base_registry = self.registry;
        base_registry.import_policy = self.imports.clone();
        if let Some(tools) = self.tool_config {
            base_registry.register_server_tools(tools)?;
        }
        let registry = install_registry(&base_registry, &config, self.base_dir.as_ref()).await?;
        config.validate(&registry)?;
        let mut secrets = ResolvedSecrets::load(&config, self.secrets.as_ref()).await?;
        secrets
            .load_registry(&registry, self.secrets.as_ref())
            .await?;
        let tasks = Arc::new(Tasks::default());
        let resources = Resources::new(&config, &self.limits, tasks.clone());
        let gateway =
            PreparedGateway::prepare(config, registry, resources.clone(), None, &secrets)?;
        gateway.commit_prepared_state();
        let capabilities = capabilities(&self.config);
        let js_untracked = cfg!(feature = "javascript");
        let generation = Arc::new(Generation {
            id: 1,
            imports: self.imports,
            gateway,
            config: self.config,
            capabilities,
        });
        Ok(EmbeddedGateway {
            inner: Arc::new(Instance {
                live: arc_swap::ArcSwapOption::from(Some(generation.clone())),
                accepting: AtomicBool::new(true),
                state: RwLock::new(State {
                    state: InstanceStatus::Running,
                    current: Some(generation.clone()),
                    last_generation: 1,
                    generations: vec![Arc::downgrade(&generation)],
                    js_untracked,
                }),
                reload: Mutex::new(()),
                base_registry,
                auth,
                secrets: self.secrets,
                observer: self.observer,
                base_dir: self.base_dir,
                limits: self.limits,
                resources,
                tasks,
            }),
        })
    }
}
fn resolve_tokenizer_paths(
    config: &mut crate::config::Config,
    base: Option<&PathBuf>,
) -> Result<()> {
    if let Some(base) = base {
        if !base.is_absolute() {
            return Err(Error::Config("base_dir must be absolute".into()));
        }
        config.token_counting.resolve_paths(base);
    }
    if let Some(b) = &mut config.routing.binding
        && b.path.is_relative()
    {
        if let Some(base) = base {
            b.path = base.join(&b.path);
        } else {
            return Err(Error::Config(
                "embedded routing binding path requires absolute path or base_dir".into(),
            ));
        }
    }
    if config.token_counting.tokenizers.iter().any(|t| {
        std::iter::once(&t.path)
            .chain(t.tokenizer_config.iter())
            .chain(t.chat_template.iter())
            .any(|p| !p.is_absolute())
    }) {
        return Err(Error::Config(
            "embedded tokenizer paths require absolute paths or an explicit base_dir".into(),
        ));
    }
    Ok(())
}
async fn install_registry(
    base: &Registry,
    config: &crate::config::Config,
    base_dir: Option<&PathBuf>,
) -> Result<Registry> {
    let mut registry = base.clone();
    if !config.javascript.is_empty() {
        if !cfg!(feature = "javascript") {
            return Err(Error::Config(
                "enable restai-embed/javascript to install scripts".into(),
            ));
        }
        let base_dir = base_dir
            .ok_or_else(|| Error::Config("JavaScript requires explicit base_dir".into()))?;
        if !base_dir.is_absolute() {
            return Err(Error::Config("base_dir must be absolute".into()));
        }
        crate::javascript::install(&mut registry, &config.javascript, base_dir).await?;
    }
    Ok(registry)
}
fn capabilities(config: &GatewayConfig) -> Capabilities {
    use crate::protocol::WireProtocol;
    let mut compiled_protocols: Vec<_> = [
        WireProtocol::Openai,
        WireProtocol::Anthropic,
        WireProtocol::Gemini,
    ]
    .into_iter()
    .filter(|p| p.is_enabled())
    .map(|p| p.name())
    .collect();
    if WireProtocol::Gemini.is_enabled() {
        compiled_protocols.push("gemini-interactions");
    }
    compiled_protocols.extend(
        crate::protocol::realtime::Protocol::all()
            .into_iter()
            .filter(|p| p.enabled())
            .map(|p| p.name()),
    );
    let mut configured_protocols: Vec<_> = config
        .routes
        .iter()
        .flat_map(|r| [r.client_protocol.clone(), r.upstream_protocol.clone()])
        .chain(
            config
                .routing
                .deployments
                .iter()
                .map(|d| d.protocol.clone()),
        )
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    configured_protocols.sort();
    Capabilities {
        compiled_protocols,
        configured_protocols,
        javascript_enabled: cfg!(feature = "javascript"),
    }
}
impl EmbeddedGateway {
    /// Parse request policy including generation-local private peer visibility.
    pub fn builder_from_toml(text: &str) -> Result<Builder> {
        let (config, imports) = provider_config(text)?;
        let mut builder = Self::builder(config);
        builder.imports = imports;
        Ok(builder)
    }

    /// Empty registry and explicit auth by design; no implicit builtin installation.
    pub fn builder(config: GatewayConfig) -> Builder {
        Builder {
            imports: Default::default(),
            tool_config: None,
            config,
            registry: Registry::default(),
            auth: None,
            secrets: Arc::new(EnvSecrets),
            observer: Arc::new(crate::integrations::NoopObserver),
            base_dir: None,
            limits: InstanceLimits::default(),
        }
    }
    pub fn control(&self) -> GatewayControl {
        GatewayControl {
            inner: self.inner.clone(),
        }
    }
    #[cfg(feature = "tower")]
    pub fn tower_service(&self) -> crate::tower::GatewayService {
        crate::tower::GatewayService::new(self.clone())
    }
    /// Errors before headers are mapped to sanitized HTTP responses. Response
    /// body errors remain transport errors; dropping a request future cancels it.
    pub async fn handle<B>(&self, mut request: Request<B>) -> Response<GatewayBody>
    where
        B: Body<Data = Bytes> + Send + 'static,
        B::Error: Send,
    {
        let lease = {
            if self.inner.accepting.load(Ordering::Acquire) {
                self.inner.live.load_full().map(|generation| {
                    Arc::new(RequestLease {
                        generation,
                        _activity: self.inner.tasks.enter(Kind::Request),
                        _instance: self.inner.clone(),
                    })
                })
            } else {
                None
            }
        };
        let Some(lease) = lease else {
            return crate::gateway::engine::error_response(&Error::Busy, None).map(|body| {
                GatewayBody::new(body, None, tokio_util::sync::CancellationToken::new())
            });
        };
        if !self.inner.accepting.load(Ordering::Acquire) {
            drop(lease);
            return crate::gateway::engine::error_response(&Error::Busy, None).map(|body| {
                GatewayBody::new(body, None, tokio_util::sync::CancellationToken::new())
            });
        }
        if let Some(host) = request.extensions().get::<HostContext>() {
            let size = crate::json::to_vec(&host.metadata).map(|v| v.len());
            if !size.is_ok_and(|n| n <= self.inner.limits.max_host_metadata_bytes) {
                return crate::gateway::engine::error_response(
                    &Error::Limit("host context bytes"),
                    None,
                )
                .map(|body| GatewayBody::new(body, Some(lease), self.inner.tasks.stop.clone()));
            }
        }
        let observer = self
            .inner
            .observer
            .for_request(request.extensions())
            .unwrap_or_else(|| self.inner.observer.clone());
        // Upgraded sockets must pin the instance/generation beyond the empty 101 body.
        request.extensions_mut().insert(lease.clone());
        let response = tokio::select! {
            biased;
            _ = self.inner.tasks.stop.cancelled() => None,
            result = lease.generation.gateway.clone().handle(request, Some(observer)) =>
                Some(match result { Ok(response) => response, Err(never) => match never {} }),
        };
        let Some(response) = response else {
            return crate::gateway::engine::error_response(&Error::Busy, None).map(|body| {
                GatewayBody::new(body, None, tokio_util::sync::CancellationToken::new())
            });
        };
        response.map(|body| GatewayBody::new(body, Some(lease), self.inner.tasks.stop.clone()))
    }
}
impl GatewayControl {
    /// Trusted host-only inspection. Never expose this method without administrator auth.
    pub async fn video_task(&self, reservation: &str) -> Result<crate::access::VideoJob> {
        let ledger = self
            .inner
            .resources
            .access
            .lock()
            .map_err(|_| Error::Busy)?
            .as_ref()
            .and_then(|a| a.video_accounting())
            .ok_or_else(|| {
                Error::Unsupported("native video accounting is not configured".into())
            })?;
        ledger.inspect_video(reservation).await
    }
    /// Evidence-backed, immutable resolution of an unresolved reservation. Peta = 10^-15.
    /// This is a privileged financial write; callers must enforce administrator authorization.
    pub async fn reconcile_video(
        &self,
        reservation: &str,
        charge_peta: &str,
        evidence: &str,
    ) -> Result<crate::access::VideoJob> {
        let ledger = self
            .inner
            .resources
            .access
            .lock()
            .map_err(|_| Error::Busy)?
            .as_ref()
            .and_then(|a| a.video_accounting())
            .ok_or_else(|| {
                Error::Unsupported("native video accounting is not configured".into())
            })?;
        ledger
            .reconcile_video(reservation, charge_peta, evidence)
            .await
    }

    pub fn metrics(&self) -> String {
        self.inner.live.load().as_ref().map_or_else(
            || self.inner.resources.telemetry.render(),
            |g| g.gateway.metrics(),
        )
    }
    pub fn binding_cache_status(
        &self,
    ) -> Result<Option<crate::routing::binding_cache::BindingCacheStatus>> {
        self.inner
            .live
            .load()
            .as_ref()
            .map_or(Ok(None), |g| g.gateway.binding_cache_status())
    }
    pub fn deployment_status(&self) -> Vec<crate::routing::DeploymentStatus> {
        self.inner
            .live
            .load()
            .as_ref()
            .map_or_else(Vec::new, |g| g.gateway.deployment_status())
    }
    pub fn ready(&self) -> bool {
        self.inner.accepting.load(Ordering::Acquire)
            && self
                .inner
                .live
                .load()
                .as_ref()
                .is_some_and(|g| g.gateway.ready())
    }

    pub fn status(&self) -> Status {
        let state = self.inner.state.read().expect("embed state poisoned");
        let tasks = self.inner.tasks.status();
        let buffered_body_bytes = self.inner.resources.bodies.used();
        let accounting = self.inner.resources.accounting_status();
        let mode = if state.state != InstanceStatus::Running
            && state.current.is_none()
            && tasks.is_idle()
            && buffered_body_bytes == 0
            && accounting.as_ref().is_none_or(|a| a.pending == 0)
        {
            InstanceStatus::Stopped
        } else {
            state.state
        };
        Status {
            #[cfg(feature = "otel")]
            otel: self.inner.resources.otel.status(),
            telemetry_exporter: self.inner.resources.telemetry.exporter_status(),
            accounting,
            state: mode,
            generation: state.last_generation,
            live_generations: state
                .generations
                .iter()
                .filter(|g| g.strong_count() != 0)
                .count(),
            tasks,
            buffered_body_bytes,
            javascript_cleanup_untracked: state.js_untracked,
        }
    }
    pub fn capabilities(&self) -> Option<Capabilities> {
        self.inner
            .state
            .read()
            .expect("embed state poisoned")
            .current
            .as_ref()
            .map(|g| g.capabilities.clone())
    }
    pub fn has_protocol(&self, name: &str) -> bool {
        self.inner
            .state
            .read()
            .expect("embed state poisoned")
            .current
            .as_ref()
            .is_some_and(|g| g.gateway.has_protocol(name))
    }
    pub fn config(&self) -> Option<GatewayConfig> {
        self.inner
            .state
            .read()
            .expect("embed state poisoned")
            .current
            .as_ref()
            .map(|g| g.config.clone())
    }
    pub async fn reload(&self, next: GatewayConfig) -> Result<ReloadReport> {
        self.reload_impl(next, None, None).await
    }
    /// Replace both request policy and import visibility in one generation.
    pub async fn reload_toml(&self, text: &str) -> Result<ReloadReport> {
        let (config, imports) = provider_config(text)?;
        self.reload_impl(config, None, Some(imports)).await
    }
    /// Atomically publish request policy and a replacement HTTP MCP sidecar (None disables it).
    pub async fn reload_server_tools(
        &self,
        next: GatewayConfig,
        tools: Option<crate::server_tools::ServerToolsConfig>,
    ) -> Result<ReloadReport> {
        self.reload_impl(next, Some(tools), None).await
    }
    async fn reload_impl(
        &self,
        next: GatewayConfig,
        tools: Option<Option<crate::server_tools::ServerToolsConfig>>,
        imports: Option<crate::config::federation::ImportPolicy>,
    ) -> Result<ReloadReport> {
        let _serialize = self.inner.reload.lock().await;
        let (previous, activity) = {
            let state = self.inner.state.read().expect("embed state poisoned");
            if state.state != InstanceStatus::Running {
                return Err(Error::Busy);
            }
            if state
                .generations
                .iter()
                .filter(|g| g.strong_count() != 0)
                .count()
                >= self.inner.limits.max_live_generations
            {
                return Err(Error::Busy);
            }
            (
                state.current.as_ref().expect("running generation").clone(),
                self.inner.tasks.enter(Kind::Reload),
            )
        };
        let _activity = activity;
        let old = &previous.config;
        for (name, changed) in [
            ("max_inflight", old.max_inflight != next.max_inflight),
            ("max_reading", old.max_reading != next.max_reading),
            (
                "max_buffered_body_bytes",
                old.max_buffered_body_bytes != next.max_buffered_body_bytes,
            ),
        ] {
            if changed {
                return Err(Error::Config(format!(
                    "{name} requires a new embed instance"
                )));
            }
        }
        if old.observability.otel != next.observability.otel {
            return Err(Error::Config(
                "OTel configuration changes require a new embed instance".into(),
            ));
        }
        if old.portal != next.portal {
            return Err(Error::Config(
                "portal configuration changes require new instance".into(),
            ));
        }
        if old.access.is_some() != next.access.is_some() {
            return Err(Error::Config(
                "changing authentication mode requires new instance".into(),
            ));
        }
        if next
            .observability
            .report_file
            .as_ref()
            .is_some_and(|p| !p.is_absolute())
        {
            return Err(Error::Config(
                "embedded telemetry report_file must be absolute".into(),
            ));
        }
        if next
            .observability
            .otel
            .ca_file
            .as_ref()
            .is_some_and(|p| !p.is_absolute())
        {
            return Err(Error::Config(
                "embedded OTel CA file must be absolute".into(),
            ));
        }
        if next.logging.file_paths().any(|p| !p.is_absolute()) {
            return Err(Error::Config(
                "embedded logging file paths must be absolute".into(),
            ));
        }
        let mut config = next.legacy(&self.inner.auth);
        let imports = imports.unwrap_or_else(|| previous.imports.clone());
        resolve_tokenizer_paths(&mut config, self.inner.base_dir.as_ref())?;
        // Cancellation drops candidate async preparation, never the published snapshot.
        let (registry, secrets) = tokio::select! {
            biased;
            _ = self.inner.tasks.stop.cancelled() => return Err(Error::Busy),
            prepared = async {
                let mut base_registry = self.inner.base_registry.clone();
                base_registry.import_policy = imports.clone();
                base_registry.replace_server_tools(match tools {
                    Some(tools) => tools.map(Arc::new),
                    None => previous.gateway.server_tools_config(),
                });
                let registry = install_registry(&base_registry, &config, self.inner.base_dir.as_ref()).await?;
                config.validate(&registry)?;
                let mut secrets = ResolvedSecrets::load(&config, self.inner.secrets.as_ref()).await?;
                secrets.load_registry(&registry, self.inner.secrets.as_ref()).await?;
                Ok::<_, Error>((registry, secrets))
            } => prepared?,
        };
        let gateway = PreparedGateway::prepare(
            config,
            registry,
            self.inner.resources.clone(),
            Some(previous.gateway.as_ref()),
            &secrets,
        )?;
        let generation = Arc::new(Generation {
            id: previous.id + 1,
            imports,
            gateway,
            capabilities: capabilities(&next),
            config: next,
        });
        let retired = {
            let mut state = self.inner.state.write().expect("embed state poisoned");
            if state.state != InstanceStatus::Running {
                return Err(Error::Busy);
            }
            state.generations.retain(|g| g.strong_count() != 0);
            if state.generations.len() >= self.inner.limits.max_live_generations {
                return Err(Error::Busy);
            }
            generation.gateway.commit_prepared_state();
            state.last_generation = generation.id;
            state.generations.push(Arc::downgrade(&generation));
            self.inner.live.store(Some(generation.clone()));
            state.current.replace(generation.clone())
        };
        drop(retired);
        drop(previous);
        Ok(ReloadReport {
            generation: generation.id,
            live_generations: self.status().live_generations,
        })
    }
    /// Immediately reject new requests/reloads; existing work may finish.
    pub fn close(&self) {
        self.inner.accepting.store(false, Ordering::Release);
        let mut state = self.inner.state.write().expect("embed state poisoned");
        if state.state == InstanceStatus::Running {
            state.state = InstanceStatus::Draining;
        }
    }
    /// Never shuts down the host runtime/listener. Blocking jobs and externally
    /// retained output cannot be forcibly destroyed; inspect the returned status.
    pub async fn shutdown(&self, grace: Duration) -> ShutdownReport {
        self.close();
        let deadline = tokio::time::Instant::now() + grace;
        let wait = async {
            loop {
                let changed = self.inner.tasks.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if self.status().native_idle() {
                    break;
                }
                // Polling also accounts for a result's byte lease being dropped
                // just after the corresponding job counter reaches zero.
                tokio::select! { _ = &mut changed => {}, _ = tokio::time::sleep(Duration::from_millis(5)) => {} }
            }
        };
        let _ = tokio::time::timeout_at(deadline, wait).await;
        self.inner.resources.stop_accounting();
        let _ = tokio::time::timeout_at(deadline, async {
            loop {
                if self
                    .inner
                    .resources
                    .accounting_status()
                    .is_none_or(|s| s.closed)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await;
        let telemetry_flushed = if let Some(g) = self.inner.live.load_full() {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let budget = if g.config.observability.otel.enabled {
                remaining
            } else {
                remaining.min(Duration::from_millis(100))
            };
            g.gateway.flush_telemetry(budget).await
        } else {
            true
        };
        self.inner.tasks.stop.cancel();
        self.inner.live.store(None);
        let current = self
            .inner
            .state
            .write()
            .expect("embed state poisoned")
            .current
            .take();
        drop(current);
        // Give cancellable drains a scheduling opportunity, without pretending
        // blocking work or user-retained data can be forcibly reclaimed.
        tokio::task::yield_now().await;
        let status = self.status();
        ShutdownReport {
            fully_drained: telemetry_flushed
                && status.native_idle()
                && status.accounting.as_ref().is_none_or(|a| a.closed)
                && !status.javascript_cleanup_untracked,
            status,
        }
    }
}
