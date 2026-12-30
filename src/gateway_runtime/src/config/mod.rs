pub mod federation;
pub mod inference_retry;
mod live_webrtc;
pub mod request_fields;
mod speech_bridge;
pub mod websocket;
use crate::{Error, Result, plugin::Registry};
pub use live_webrtc::LiveWebRtcConfig;
pub(crate) use live_webrtc::{
    SECRETS_PATH as LIVE_SECRETS_PATH, SESSIONS_PATH as LIVE_SESSIONS_PATH,
};
use serde::Deserialize;
pub use speech_bridge::SpeechBridgeConfig;
use std::{collections::HashSet, net::SocketAddr, path::Path};

/// Explicit proxy settings for the inference HTTP pool. The URL is selected
/// by destination scheme. Unset schemes connect directly, ignoring ambient
/// process proxy variables. Userinfo is sensitive and must not be logged.
#[derive(Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct UpstreamProxy {
    pub http: Option<String>,
    pub https: Option<String>,
    pub no_proxy: String,
}

impl UpstreamProxy {
    /// Apply the same destination rules to auxiliary provider clients.
    pub fn proxies(&self) -> Result<Vec<reqwest::Proxy>> {
        let mut proxies = Vec::new();
        for (https, value) in [(false, &self.http), (true, &self.https)] {
            let Some(value) = value else { continue };
            let invalid =
                || Error::Config("invalid inference proxy URL (expected HTTP or HTTPS)".into());
            let url = reqwest::Url::parse(value).map_err(|_| invalid())?;
            if !matches!(url.scheme(), "http" | "https")
                || url.host().is_none()
                || url.path() != "/"
                || url.query().is_some()
                || url.fragment().is_some()
            {
                return Err(invalid());
            }
            let proxy = if https {
                reqwest::Proxy::https(url)
            } else {
                reqwest::Proxy::http(url)
            }
            .map_err(|_| invalid())?;
            proxies.push(proxy.no_proxy(reqwest::NoProxy::from_string(&self.no_proxy)));
        }
        Ok(proxies)
    }
}

impl std::fmt::Debug for UpstreamProxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpstreamProxy")
            .field("http", &self.http.is_some())
            .field("https", &self.https.is_some())
            .finish_non_exhaustive()
    }
}

/// Default CLI configuration, relative to the current working directory.
pub const DEFAULT_CONFIG_PATH: &str = "restai.toml";
pub(crate) const ROUTING_ONLY: &str = "restai:routing-only";

#[derive(Debug, Clone, Deserialize)]
#[serde(remote = "Self", default, deny_unknown_fields)]
pub struct Config {
    pub federation: Option<std::sync::Arc<federation::FederationConfig>>,
    /// Reject retired chat model families before fallback routing. Prefixes
    /// match at the start of a model component, including provider aliases.
    pub retired_model_prefixes: Vec<String>,
    /// These exact Chat Completions models use max_completion_tokens and
    /// accept function tools only with reasoning disabled. Their legacy
    /// request options are normalized without affecting native Responses.
    pub chat_completions_tools_without_reasoning: Vec<String>,
    /// These Chat Completions models require reasoning and use
    /// max_completion_tokens. Explicitly disabled reasoning maps to low.
    pub chat_completions_required_reasoning: Vec<String>,
    pub websocket: crate::websocket::WebSocketConfig,
    pub live_webrtc: Option<LiveWebRtcConfig>,
    pub speech_bridge: SpeechBridgeConfig,
    pub listen: SocketAddr,
    pub workers: usize,
    pub max_connections: usize,
    pub max_inflight: usize,
    /// Independent admission for request bodies, before upstream slots are acquired.
    pub max_reading: usize,
    /// None shares global execution capacity without fixed route/origin shares.
    pub max_route_inflight: Option<usize>,
    pub max_upstream_inflight: Option<usize>,
    /// Encoded request/non-streaming response payloads, shared across workers.
    pub max_buffered_body_bytes: usize,
    pub json_offload_threshold_bytes: usize,
    pub upstream_drain_timeout_ms: u64,
    pub upstream_drain_max_bytes: usize,
    pub max_request_bytes: usize,
    pub max_response_bytes: usize,
    pub max_event_bytes: usize,
    pub buffer_size: usize,
    pub cached_buffers: usize,
    pub header_timeout_secs: u64,
    pub body_timeout_secs: u64,
    pub downstream_write_timeout_secs: u64,
    pub connect_timeout_secs: u64,
    pub upstream_proxy: UpstreamProxy,
    /// Additional PEM trust anchors for private HTTPS upstreams; verification stays enabled.
    pub upstream_ca_file: Option<std::path::PathBuf>,
    /// Independent HTTPS pools per worker. Opt in only when the upstream permits it.
    pub upstream_pool_shards: usize,
    /// Opt-in HTTPS adaptive pool ceiling per origin and worker (1..=16).
    /// None preserves fixed round-robin sharding; this is not a hard socket cap.
    pub upstream_pool_max_shards: Option<usize>,
    /// Expansion target for entire outstanding exchanges, not peer SETTINGS.
    pub upstream_pool_target_requests: usize,
    /// Concurrent DNS/TCP/TLS establishments per worker, shared across pool shards.
    pub upstream_max_connecting: usize,
    pub upstream_header_timeout_secs: u64,
    pub stream_idle_timeout_secs: u64,
    pub max_stream_secs: u64,
    pub heartbeat_secs: u64,
    pub shutdown_timeout_secs: u64,
    pub gateway_api_key_env: Option<String>,
    /// Fixed upstream URL#model -> environment reference for a nested gateway BYOK header.
    /// Only static HTTPS OpenAI routes; never copied from client headers.
    pub upstream_key_env: std::collections::BTreeMap<String, String>,
    pub byok: Option<std::sync::Arc<ByokConfig>>,
    /// Explicitly trust an external authentication boundary for a non-loopback listener.
    /// Listener-only: embedded gateways select AuthPolicy instead.
    pub allow_unauthenticated: bool,
    pub portal: Option<std::sync::Arc<crate::portal::PortalConfig>>,
    pub access: Option<std::sync::Arc<crate::access::AccessConfig>>,
    pub billing_backend: Option<crate::access::BillingBackend>,
    pub media_storage: Option<std::sync::Arc<crate::storage::S3Config>>,
    pub routing: crate::routing::RoutingConfig,
    pub inference_retry: inference_retry::InferenceRetryConfig,
    pub token_counting: crate::token_counting::TokenCountingConfig,
    pub observability: crate::telemetry::ObservabilityConfig,
    pub logging: crate::logging::LoggingConfig,
    pub routes: Vec<Route>,
    /// Per-route defaults for conversions with no protocol-independent choice.
    #[serde(default)]
    pub operation_defaults: std::collections::BTreeMap<String, OperationDefaults>,
    /// Reject unsupported optional fields on cross-protocol requests.
    #[serde(default)]
    pub strict_protocol_conversion: bool,
    /// Explicit JSON field exceptions on fixed cross-protocol inference routes.
    pub request_fields: std::collections::BTreeMap<String, request_fields::RequestFieldPolicy>,
    /// Set once a portal catalog merge ran; a [byok] section may then legally
    /// have zero channels while the catalog is empty (portal-managed entries).
    #[serde(skip)]
    pub portal_catalog_applied: bool,
    /// Upstream credentials loaded from private files or the portal catalog.
    /// Never deserialized from TOML and redacted in Debug output.
    #[serde(skip)]
    pub portal_secrets: secrets::MapSecrets,
    #[serde(skip)]
    pub portal_channels:
        std::collections::HashMap<String, std::sync::Arc<crate::portal::control::Channel>>,
    pub javascript: Vec<crate::javascript::ScriptConfig>,
}
// Keep the public, normalized Rust configuration unchanged. File-only shorthand
// is expanded before the strict derived deserializer checks the legacy schema.
impl<'de> serde::Deserialize<'de> for Config {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let mut value = serde_json::Value::deserialize(deserializer)?;
        simplified::expand(&mut value).map_err(serde::de::Error::custom)?;
        simplified::apply_upstream_key_overrides(&mut value).map_err(serde::de::Error::custom)?;
        Self::deserialize(value).map_err(serde::de::Error::custom)
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            federation: None,
            retired_model_prefixes: Vec::new(),
            chat_completions_tools_without_reasoning: Vec::new(),
            chat_completions_required_reasoning: Vec::new(),
            websocket: Default::default(),
            live_webrtc: None,
            speech_bridge: Default::default(),
            listen: "127.0.0.1:8080".parse().expect("literal"),
            workers: 1,
            max_connections: 1024,
            max_inflight: 256,
            max_reading: 256,
            max_route_inflight: None,
            max_upstream_inflight: None,
            max_buffered_body_bytes: 128 * 1024 * 1024,
            json_offload_threshold_bytes: 64 * 1024,
            upstream_drain_timeout_ms: 200,
            upstream_drain_max_bytes: 64 * 1024,
            max_request_bytes: 2 * 1024 * 1024,
            max_response_bytes: 8 * 1024 * 1024,
            max_event_bytes: 1024 * 1024,
            buffer_size: 16 * 1024,
            cached_buffers: 128,
            header_timeout_secs: 15,
            body_timeout_secs: 30,
            downstream_write_timeout_secs: 30,
            connect_timeout_secs: 10,
            upstream_proxy: Default::default(),
            upstream_ca_file: None,
            upstream_pool_shards: 1,
            upstream_pool_max_shards: None,
            upstream_pool_target_requests: 100,
            upstream_max_connecting: 16,
            upstream_header_timeout_secs: 60,
            stream_idle_timeout_secs: 90,
            max_stream_secs: 900,
            heartbeat_secs: 15,
            shutdown_timeout_secs: 30,
            gateway_api_key_env: None,
            upstream_key_env: std::collections::BTreeMap::new(),
            byok: None,
            allow_unauthenticated: false,
            portal: None,
            access: None,
            billing_backend: None,
            media_storage: None,
            routing: Default::default(),
            inference_retry: Default::default(),
            token_counting: Default::default(),
            observability: Default::default(),
            logging: Default::default(),
            routes: Vec::new(),
            operation_defaults: Default::default(),
            strict_protocol_conversion: false,
            request_fields: Default::default(),
            javascript: Vec::new(),
            portal_catalog_applied: false,
            portal_secrets: Default::default(),
            portal_channels: Default::default(),
        }
    }
}
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Route {
    pub path: String,
    pub client_protocol: String,
    pub upstream_protocol: String,
    pub upstream_url: String,
    pub upstream_model: Option<String>,
    pub api_key_env: Option<String>,
    /// Direct upstream channel takes the caller-supplied key; no static fallback.
    #[serde(default)]
    pub byok: bool,
    /// Entry receives its model routes from the portal catalog push: the TOML
    /// declares only the client surface (path + client protocol).
    #[serde(default)]
    pub portal_models: bool,
    /// Gemini carries stream selection in its URL rather than in JSON.
    pub stream: Option<bool>,
    #[serde(default)]
    pub filters: Vec<String>,
}
impl Config {
    pub(crate) fn is_retired_model(&self, model: &str) -> bool {
        if self.retired_model_prefixes.is_empty() {
            return false;
        }
        let model = model.to_ascii_lowercase();
        model.split(['/', ':', '.', '_', '-']).any(|part| {
            self.retired_model_prefixes.iter().any(|prefix| {
                !prefix.is_empty()
                    && part.strip_prefix(prefix).is_some_and(|suffix| {
                        suffix.is_empty() || suffix.as_bytes()[0].is_ascii_digit()
                    })
            })
        })
    }

    pub(crate) fn speech_model(
        &self,
        path: &str,
    ) -> Option<(usize, &crate::access::SpeechModelConfig)> {
        self.access
            .as_ref()?
            .accounting
            .as_ref()?
            .speech_models
            .iter()
            .enumerate()
            .find(|(_, p)| p.route == path)
    }
    pub(crate) fn video_model(&self, path: &str) -> Option<&crate::access::VideoModelConfig> {
        self.access
            .as_ref()?
            .accounting
            .as_ref()?
            .video_models
            .iter()
            .find(|m| m.create_route == path || m.resource_routes.iter().any(|p| p == path))
    }
    pub(crate) fn validate_pool(&self) -> Result<()> {
        if !(1..=16).contains(&self.upstream_pool_shards) {
            return Err(Error::Config("upstream_pool_shards must be 1..=16".into()));
        }
        if self
            .upstream_pool_max_shards
            .is_some_and(|max| !(self.upstream_pool_shards..=16).contains(&max))
        {
            return Err(Error::Config(
                "upstream_pool_max_shards must be upstream_pool_shards..=16".into(),
            ));
        }
        if !(1..=65536).contains(&self.upstream_pool_target_requests) {
            return Err(Error::Config(
                "upstream_pool_target_requests must be 1..=65536".into(),
            ));
        }
        if !(1..=256).contains(&self.upstream_max_connecting) {
            return Err(Error::Config(
                "upstream_max_connecting must be 1..=256".into(),
            ));
        }
        Ok(())
    }
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let mut c: Self = toml::from_str(&std::fs::read_to_string(path)?)
            .map_err(|e| Error::Config(e.to_string()))?;
        c.resolve_paths(path);
        Ok(c)
    }
    pub(crate) fn resolve_paths(&mut self, path: &Path) {
        if let Some(b) = &mut self.routing.binding
            && b.path.is_relative()
        {
            b.path = path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(&b.path);
        }
        self.logging
            .resolve_paths(path.parent().unwrap_or_else(|| Path::new(".")));
        self.token_counting
            .resolve_paths(path.parent().unwrap_or_else(|| Path::new(".")));
        if let Some(portal) = self.portal.as_mut() {
            let portal = std::sync::Arc::make_mut(portal);
            if portal.journal.is_relative() {
                portal.journal = path
                    .parent()
                    .unwrap_or_else(|| Path::new("."))
                    .join(&portal.journal);
            }
        }
        if let Some(ca) = self.upstream_ca_file.as_mut()
            && ca.is_relative()
        {
            *ca = path.parent().unwrap_or_else(|| Path::new(".")).join(&*ca);
        }
        if let Some(ca) = self.observability.otel.ca_file.as_mut()
            && ca.is_relative()
        {
            *ca = path.parent().unwrap_or_else(|| Path::new(".")).join(&*ca);
        }
        if let Some(file) = self.observability.report_file.as_mut()
            && file.is_relative()
        {
            *file = path.parent().unwrap_or_else(|| Path::new(".")).join(&*file);
        }
        if let Some(a) = self
            .access
            .as_mut()
            .and_then(|a| std::sync::Arc::make_mut(a).accounting.as_mut())
            && a.journal.is_relative()
        {
            a.journal = path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(&a.journal);
        }
    }
    /// Validate the real bound address too, when a host supplies its own listener.
    pub fn validate_listener(&self, address: SocketAddr) -> Result<()> {
        if !address.ip().to_canonical().is_loopback()
            && self.portal.is_none()
            && self.access.is_none()
            && self.gateway_api_key_env.is_none()
            && !self.allow_unauthenticated
        {
            return Err(Error::Config(
                "non-loopback listener requires access or gateway_api_key_env; set allow_unauthenticated = true only behind a trusted authentication boundary".into(),
            ));
        }
        Ok(())
    }
    pub fn validate(&self, registry: &Registry) -> Result<()> {
        registry.import_policy.validate(self)?;
        if let Some(backend) = &self.billing_backend {
            backend.validate(self)?;
        }
        for protocol in self.inference_retry.protocols.keys() {
            registry.adapter(protocol)?;
        }
        if let Some(federation) = &self.federation {
            federation.validate(self)?;
            if federation.imports() {
                registry.adapter("openai")?;
            }
        }
        self.websocket.validate(self)?;
        if let Some(live) = &self.live_webrtc {
            live.validate(self)?;
        }
        self.speech_bridge.validate(self, registry)?;
        crate::access::speech::validate_routes(self, registry)?;
        self.validate_listener(self.listen)?;
        if let Some(byok) = &self.byok {
            byok.validate(self, registry)?;
        } else if ByokConfig::any_channel(self) {
            return Err(Error::Config(
                "byok channels require a [byok] section".into(),
            ));
        }
        if let Some(portal) = &self.portal {
            portal.validate()?;
            if self.access.is_some() || self.gateway_api_key_env.is_some() {
                return Err(Error::Config(
                    "portal, access and legacy auth are mutually exclusive".into(),
                ));
            }
            if self
                .observability
                .report_file
                .as_ref()
                .is_some_and(|p| p == &portal.journal)
            {
                return Err(Error::Config("portal WAL cannot be telemetry sink".into()));
            }
        }
        if let Some(tools) = registry.server_tools() {
            tools.validate(self, registry)?;
        }

        if let Some(a) = &self.access {
            if self.gateway_api_key_env.is_some() {
                return Err(Error::Config(
                    "access and legacy gateway key are mutually exclusive".into(),
                ));
            }
            a.validate()?;
            if a.tenants
                .iter()
                .filter_map(|t| t.rate.as_ref())
                .chain(a.keys.iter().filter_map(|k| k.rate.as_ref()))
                .any(|r| usize::from(r.worker_slices) > self.workers)
            {
                return Err(Error::Config(
                    "worker_slices cannot exceed configured worker count".into(),
                ));
            }
        }
        self.validate_pool()?;
        self.token_counting.validate()?;
        if let Some(storage) = &self.media_storage {
            storage.validate(self, registry)?;
        }
        for route in &self.routes {
            if registry
                .adapter(&route.client_protocol)?
                .operation()
                .is_some_and(|s| s.operation == crate::protocol::operations::Operation::AudioUpload)
                && self.media_storage.is_none()
            {
                return Err(Error::Config(
                    "s3-audio-upload requires media_storage configuration".into(),
                ));
            }
            if route.portal_models {
                if self.portal.is_none() {
                    return Err(Error::Config(
                        "portal_models entries require a [portal] section".into(),
                    ));
                }
                if !catalog_protocols::is_pending(&route.upstream_url) {
                    // Post-merge shape: entry upstream comes from the catalog.
                    continue;
                }
            } else if catalog_protocols::is_pending(&route.upstream_url) {
                return Err(Error::Config(
                    "portal-models placeholder URL is reserved".into(),
                ));
            }
        }
        self.routing.validate(self, registry)?;
        self.observability.validate(self)?;
        self.observability.validate_prices(registry)?;
        self.logging.validate(self)?;
        if self.javascript.len() > 64 {
            return Err(Error::Config("too many JavaScript modules".into()));
        }
        for script in &self.javascript {
            script.validate()?;
        }
        for (name, n) in [
            ("workers", self.workers),
            ("max_connections", self.max_connections),
            ("max_inflight", self.max_inflight),
            ("max_reading", self.max_reading),
            ("max_buffered_body_bytes", self.max_buffered_body_bytes),
            (
                "json_offload_threshold_bytes",
                self.json_offload_threshold_bytes,
            ),
            ("upstream_drain_max_bytes", self.upstream_drain_max_bytes),
            ("max_request_bytes", self.max_request_bytes),
            ("max_response_bytes", self.max_response_bytes),
            ("max_event_bytes", self.max_event_bytes),
            ("buffer_size", self.buffer_size),
        ] {
            if n == 0 {
                return Err(Error::Config(format!("{name} must be positive")));
            }
        }
        if self.workers > 256
            || self.max_connections > tokio::sync::Semaphore::MAX_PERMITS
            || self.max_inflight > tokio::sync::Semaphore::MAX_PERMITS
            || self.max_reading > tokio::sync::Semaphore::MAX_PERMITS
        {
            return Err(Error::Config("worker/admission limit too large".into()));
        }
        if [self.max_route_inflight, self.max_upstream_inflight]
            .into_iter()
            .flatten()
            .any(|n| n == 0 || n > self.max_inflight)
        {
            return Err(Error::Config(
                "route/upstream limits must be 1..=max_inflight".into(),
            ));
        }
        if !(1..=1000).contains(&self.upstream_drain_timeout_ms) {
            return Err(Error::Config(
                "upstream_drain_timeout_ms must be 1..=1000".into(),
            ));
        }
        for n in [
            self.header_timeout_secs,
            self.body_timeout_secs,
            self.downstream_write_timeout_secs,
            self.connect_timeout_secs,
            self.upstream_header_timeout_secs,
            self.stream_idle_timeout_secs,
            self.max_stream_secs,
            self.heartbeat_secs,
            self.shutdown_timeout_secs,
        ] {
            if n == 0 || n > 31_536_000 {
                return Err(Error::Config(
                    "timeouts/heartbeat must be 1..=31536000 seconds".into(),
                ));
            }
        }
        if self.heartbeat_secs >= self.stream_idle_timeout_secs {
            return Err(Error::Config(
                "heartbeat must be shorter than upstream idle timeout".into(),
            ));
        }
        if self.routes.len() > 1024 {
            return Err(Error::Config("at most 1024 entry routes supported".into()));
        }
        if self.routes.is_empty()
            && self.live_webrtc.is_none()
            && !self.federation.as_ref().is_some_and(|f| f.imports())
        {
            return Err(Error::Config("at least one route is required".into()));
        }
        crate::access::accounting::video::validate_routes(self, registry)?;
        let mut paths = HashSet::new();
        for r in &self.routes {
            if !r.path.starts_with('/')
                || r.path.contains(['?', '#'])
                || matches!(r.path.as_str(), "/healthz" | "/readyz" | "/v1/models")
                || r.path.starts_with(federation::PREFIX)
                || !matches!(
                    crate::protocol::counting::CountEndpoint::parse(&r.path),
                    Ok(None)
                )
                || !paths.insert(&r.path)
            {
                return Err(Error::Config(format!("invalid/duplicate route {}", r.path)));
            }
            if r.upstream_model
                .as_ref()
                .is_some_and(|m| m.is_empty() || m.len() > 256)
            {
                return Err(Error::Config(
                    "upstream_model must have 1..=256 bytes".into(),
                ));
            }
            registry
                .adapter(&r.client_protocol)?
                .validate_client_path(&r.path)?;
            if r.portal_models && catalog_protocols::is_pending(&r.upstream_url) {
                continue;
            }
            let upstream = registry.adapter(&r.upstream_protocol)?;
            let client = registry.adapter(&r.client_protocol)?;
            if let Some(source) = client.websocket_protocol() {
                let target = upstream.websocket_protocol().ok_or_else(|| {
                    Error::Config("WebSocket cannot be converted to HTTP/SSE".into())
                })?;
                if crate::protocol::realtime::Protocol::parse(&r.client_protocol) != Some(source)
                    || crate::protocol::realtime::Protocol::parse(&r.upstream_protocol)
                        != Some(target)
                    || !source.can_convert(target)
                {
                    return Err(Error::Config(
                        "only audited WS protocol identities and pairs are supported".into(),
                    ));
                }
                registry.validate_websocket_modules(&r.filters)?;
                continue; // Transport-specific constraints were checked above.
            }
            if self.websocket.responses_paths.contains(&r.path) {
                registry.validate_websocket_modules(&r.filters)?;
            }
            match (client.operation(), upstream.operation()) {
                (Some(source), Some(target)) => {
                    if !source.can_convert(target) && !source.can_bridge_speech(target) {
                        return Err(Error::Config(
                            "endpoint operations have no safe conversion mapping".into(),
                        ));
                    }
                    if r.upstream_model.is_none()
                        || r.stream.is_some()
                        || !r.filters.is_empty()
                        || (!r.portal_models
                            && !(r.client_protocol == "openai-images"
                                && r.upstream_protocol == "openai-images")
                            && self.routing.models.iter().any(|m| m.path == r.path))
                    {
                        return Err(Error::Config("operation routes require a fixed model and forbid chat filters or stream overrides; only native OpenAI image generation supports local model routing".into()));
                    }
                    if source.operation == crate::protocol::operations::Operation::RealtimeCall
                        && (self.access.is_some() || self.portal.is_some())
                        && !r.byok
                    {
                        return Err(Error::Config("Realtime WebRTC calls require host-managed access or BYOK because subsequent media bypasses gateway accounting".into()));
                    }
                    if (source.resource()
                        || source.operation == crate::protocol::operations::Operation::VideoList)
                        && self.access.is_some()
                        && self.video_model(&r.path).is_none()
                    {
                        return Err(Error::Config("provider resource IDs need host-owned tenant authorization; shared tenant access cannot expose resource operations without an ownership repository".into()));
                    }
                    crate::protocol::operations::validate_template(&r.path, source.resource())?;
                    let operation_url = reqwest::Url::parse(&r.upstream_url)
                        .map_err(|_| Error::Config("invalid operation URL".into()))?;
                    crate::protocol::operations::validate_template(
                        &operation_url.path().replace("%7Bid%7D", "{id}"),
                        target.resource(),
                    )?;
                    if source.resource() != r.path.contains("{id}")
                        || target.resource() != r.upstream_url.contains("{id}")
                    {
                        return Err(Error::Config(
                            "resource operations require matching {id} route/upstream templates"
                                .into(),
                        ));
                    }
                }
                (None, None) => {
                    if r.path.contains(['{', '}']) {
                        return Err(Error::Config(
                            "chat route cannot contain resource template".into(),
                        ));
                    }
                }
                _ => {
                    return Err(Error::Config(
                        "chat and media/resource endpoints cannot be mixed".into(),
                    ));
                }
            }
            let strict = self.access.as_ref().is_some_and(|a| {
                a.accounting.is_some() || a.tenants.iter().any(|t| t.tokens_per_minute.is_some())
            });
            let cap = upstream.metering_capabilities();
            let funded_operation = self
                .access
                .as_ref()
                .and_then(|a| a.accounting.as_ref())
                .is_some_and(|a| {
                    a.tariffs.iter().any(|t| {
                        matches!(
                            t.price.profile,
                            crate::billing::rating::Profile::Embedding
                                | crate::billing::rating::Profile::Jev
                                | crate::billing::rating::Profile::Clairic
                        ) && t.protocol == upstream.name()
                            && r.upstream_model.as_deref() == Some(t.upstream())
                    })
                });
            if (strict
                && !funded_operation
                && self.video_model(&r.path).is_none()
                && self.speech_model(&r.path).is_none()
                && !cap.bounded_text_tools)
                || (((strict
                    && self.video_model(&r.path).is_none()
                    && self.speech_model(&r.path).is_none())
                    || (self.observability.usage && upstream.operation().is_none()))
                    && !cap.trusted_usage)
            {
                return Err(Error::Config(
                    "route lacks required bounded-request/trusted-usage capabilities".into(),
                ));
            }

            registry.validate_modules(&r.filters)?;
            if r.upstream_url == ROUTING_ONLY {
                if r.path != federation::CHAT
                    || r.client_protocol != "openai"
                    || r.upstream_protocol != "openai"
                    || r.portal_models
                    || r.byok
                    || r.api_key_env.is_some()
                    || r.upstream_model.is_some()
                    || !self.routing.models.iter().any(|m| m.path == r.path)
                    || self
                        .routing
                        .models
                        .iter()
                        .any(|m| m.path == r.path && m.model == "*")
                {
                    return Err(Error::Config(
                        "routing_only requires explicit Chat Completions model rules".into(),
                    ));
                }
                continue;
            }
            let u =
                reqwest::Url::parse(&r.upstream_url).map_err(|e| Error::Config(e.to_string()))?;
            let speech_ws = upstream
                .operation()
                .is_some_and(|s| s.speech_websocket().is_some());
            if (!speech_ws && !["http", "https"].contains(&u.scheme()))
                || u.host_str().is_none()
                || !u.username().is_empty()
                || u.password().is_some()
                || u.fragment().is_some()
            {
                return Err(Error::Config(
                    "upstream URL must be absolute http(s), without credentials or fragment".into(),
                ));
            }
            upstream.upstream_urls(u, r.upstream_model.as_deref())?;
        }
        for (path, defaults) in &self.operation_defaults {
            let route = self
                .routes
                .iter()
                .find(|r| r.path == *path)
                .ok_or_else(|| {
                    Error::Config(format!(
                        "operation_defaults references unknown route {path}"
                    ))
                })?;
            if let Some(kind) = defaults.input_type.as_deref()
                && (route.client_protocol != "openai-embeddings"
                    || route.upstream_protocol != "cohere-embeddings"
                    || !matches!(
                        kind,
                        "search_document" | "search_query" | "classification" | "clustering"
                    ))
            {
                return Err(Error::Config(format!(
                    "invalid Cohere input_type on {path}"
                )));
            }
            if !defaults.voices.is_empty()
                && (!matches!(
                    (
                        route.client_protocol.as_str(),
                        route.upstream_protocol.as_str()
                    ),
                    ("openai-speech", "gemini-speech")
                        | ("gemini-speech", "openai-speech")
                        | ("openai-speech" | "gemini-speech", "dashscope-tts-ws")
                ) || defaults.voices.iter().any(|(k, v)| {
                    k.trim().is_empty()
                        || v.trim().is_empty()
                        || k.len() > 256
                        || v.len() > 256
                        || k.contains(char::is_control)
                        || v.contains(char::is_control)
                }))
            {
                return Err(Error::Config(format!("invalid voice mapping on {path}")));
            }
        }
        request_fields::validate(self, registry)?;
        self.token_counting.validate_origins(self, registry)?;
        Ok(())
    }
    pub fn validate_secrets(&self) -> Result<()> {
        if let Some(name) = self.billing_backend.as_ref().and_then(|b| b.secret()) {
            secret(name)?;
        }
        for name in self
            .gateway_api_key_env
            .iter()
            .chain(self.routes.iter().filter_map(|r| r.api_key_env.as_ref()))
            .chain(
                self.routing
                    .deployments
                    .iter()
                    .filter_map(|d| d.api_key_env.as_ref()),
            )
            .chain(self.observability.metrics_key_env.iter())
            .chain(self.live_webrtc.iter().flat_map(|live| live.secret_refs()))
            .chain(self.federation.iter().flat_map(|f| f.secret_refs()))
        {
            if !self.portal_secrets.0.contains_key(name) {
                secret(name)?;
            }
        }
        if let Some(a) = &self.access {
            for reference in a.secret_refs() {
                secret(reference)?;
            }
        }
        if let Some(storage) = &self.media_storage {
            for reference in storage.secret_refs() {
                secret(reference)?;
            }
        }
        Ok(())
    }
}
pub(crate) fn secret(name: &str) -> Result<String> {
    let value = std::env::var(name)
        .map_err(|_| Error::Config(format!("missing environment variable {name}")))?;
    if value.is_empty() || http::HeaderValue::from_str(&value).is_err() {
        return Err(Error::Config(format!("invalid secret in {name}")));
    }
    Ok(value)
}

mod byok;
mod catalog;
mod channel_keys;
pub use channel_keys::ChannelKeys;
pub(crate) mod catalog_protocols;
mod simplified;
pub use byok::{ByokConfig, ByokPrice};
pub use catalog::{
    Catalog, CatalogModel, CatalogProvider, CatalogRouting, CatalogTier, CatalogUpstream,
};

pub(crate) use byok::{Credential, PreparedByok, price_origin, validate_input_only_price};
pub(crate) mod policy;
pub(crate) mod secrets;

#[cfg(all(test, feature = "protocol-openai"))]
mod listener_tests {
    use super::*;
    fn config() -> Config {
        toml::from_str(
            r#"
[[routes]]
path = "/chat"
client_protocol = "openai"
upstream_protocol = "openai"
upstream_url = "http://127.0.0.1:1"
"#,
        )
        .unwrap()
    }
    #[test]
    fn non_loopback_listeners_require_authentication_or_explicit_opt_out() {
        assert!(!Config::default().allow_unauthenticated);
        for address in ["0.0.0.0:8080", "[::]:8080", "192.168.1.2:8080"] {
            let mut c = config();
            c.listen = address.parse().unwrap();
            let error = c.validate(&Registry::builtins()).unwrap_err();
            assert!(error.to_string().contains("allow_unauthenticated"));
            c.gateway_api_key_env = Some("GATEWAY_KEY".into());
            assert!(c.validate(&Registry::builtins()).is_ok());
            c.gateway_api_key_env = None;
            c.allow_unauthenticated = true;
            assert!(c.validate(&Registry::builtins()).is_ok());
        }
        let parsed: Config =
            toml::from_str("listen = '0.0.0.0:8080'\nallow_unauthenticated = true").unwrap();
        assert!(parsed.allow_unauthenticated);
    }
    #[test]
    fn ipv4_mapped_loopback_is_local_but_mapped_public_addresses_require_auth() {
        for local in ["127.0.0.1:8080", "[::1]:8080", "[::ffff:127.0.0.1]:8080"] {
            let mut c = config();
            c.listen = local.parse().unwrap();
            assert!(c.validate(&Registry::builtins()).is_ok());
        }
        let mut c = config();
        c.listen = "[::ffff:192.168.1.2]:8080".parse().unwrap();
        assert!(c.validate(&Registry::builtins()).is_err());
    }
    #[test]
    fn native_access_authentication_satisfies_public_listener_requirement() {
        let mut c = config();
        c.listen = "0.0.0.0:8080".parse().unwrap();
        c.access = Some(std::sync::Arc::new(
            toml::from_str(
                r#"
pepper_secret = "pepper"
[[tenants]]
id = 1
max_reading = 8
max_inflight = 8
[[keys]]
id = 7
tenant_id = 1
secret_ref = "key"
routes = ["/chat"]
models = ["m"]
"#,
            )
            .unwrap(),
        ));
        assert!(c.validate(&Registry::builtins()).is_ok());
    }
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OperationDefaults {
    pub input_type: Option<String>,
    pub voices: std::collections::BTreeMap<String, String>,
}
