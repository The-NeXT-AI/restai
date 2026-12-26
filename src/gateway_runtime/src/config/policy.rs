//! Request policy only: no listener, worker count, signals or control files.
use crate::{
    config::{Config, Route},
    javascript::ScriptConfig,
};

/// Request policy. Route `api_key_env` values are credential references resolved
/// by the configured SecretProvider; only EnvSecrets interprets them as env vars.
#[derive(Debug, Clone)]
pub struct GatewayConfig {
    pub federation: Option<std::sync::Arc<crate::config::federation::FederationConfig>>,
    pub websocket: crate::websocket::WebSocketConfig,
    pub live_webrtc: Option<crate::config::LiveWebRtcConfig>,
    pub speech_bridge: crate::config::SpeechBridgeConfig,
    /// Fixed HTTPS OpenAI endpoint/model pairs with a separate nested gateway credential.
    pub upstream_key_env: std::collections::BTreeMap<String, String>,
    pub byok: Option<std::sync::Arc<crate::config::ByokConfig>>,
    pub portal: Option<std::sync::Arc<crate::portal::PortalConfig>>,
    pub access: Option<std::sync::Arc<crate::access::AccessConfig>>,
    pub billing_backend: Option<crate::access::BillingBackend>,
    pub media_storage: Option<std::sync::Arc<crate::storage::S3Config>>,
    pub max_inflight: usize,
    pub max_reading: usize,
    pub max_route_inflight: Option<usize>,
    pub max_upstream_inflight: Option<usize>,
    pub max_buffered_body_bytes: usize,
    pub json_offload_threshold_bytes: usize,
    pub upstream_drain_timeout_ms: u64,
    pub upstream_drain_max_bytes: usize,
    pub max_request_bytes: usize,
    pub max_response_bytes: usize,
    pub max_event_bytes: usize,
    pub buffer_size: usize,
    pub cached_buffers: usize,
    pub body_timeout_secs: u64,
    pub connect_timeout_secs: u64,
    pub upstream_proxy: crate::config::UpstreamProxy,
    pub upstream_ca_file: Option<std::path::PathBuf>,
    pub upstream_pool_shards: usize,
    pub upstream_pool_max_shards: Option<usize>,
    pub upstream_pool_target_requests: usize,
    pub upstream_max_connecting: usize,
    pub upstream_header_timeout_secs: u64,
    pub stream_idle_timeout_secs: u64,
    pub max_stream_secs: u64,
    pub heartbeat_secs: u64,
    pub routing: crate::routing::RoutingConfig,
    pub token_counting: crate::token_counting::TokenCountingConfig,
    pub observability: crate::telemetry::ObservabilityConfig,
    pub logging: crate::logging::LoggingConfig,
    pub routes: Vec<Route>,
    pub operation_defaults: std::collections::BTreeMap<String, crate::config::OperationDefaults>,
    pub strict_protocol_conversion: bool,
    pub request_fields:
        std::collections::BTreeMap<String, crate::config::request_fields::RequestFieldPolicy>,
    pub portal_catalog_applied: bool,
    pub portal_secrets: crate::config::secrets::MapSecrets,
    pub portal_channels:
        std::collections::HashMap<String, std::sync::Arc<crate::portal::control::Channel>>,
    pub javascript: Vec<ScriptConfig>,
}
impl Default for GatewayConfig {
    fn default() -> Self {
        Config::default().into()
    }
}
impl From<Config> for GatewayConfig {
    /// Explicitly discards legacy listener, worker, transport and gateway-auth
    /// settings. Select AuthPolicy separately on the builder.
    fn from(c: Config) -> Self {
        Self {
            federation: c.federation,
            websocket: c.websocket,
            live_webrtc: c.live_webrtc,
            speech_bridge: c.speech_bridge,
            upstream_key_env: c.upstream_key_env,
            byok: c.byok,
            portal: c.portal,
            access: c.access,
            billing_backend: c.billing_backend,
            media_storage: c.media_storage,
            max_inflight: c.max_inflight,
            max_reading: c.max_reading,
            max_route_inflight: c.max_route_inflight,
            max_upstream_inflight: c.max_upstream_inflight,
            max_buffered_body_bytes: c.max_buffered_body_bytes,
            json_offload_threshold_bytes: c.json_offload_threshold_bytes,
            upstream_drain_timeout_ms: c.upstream_drain_timeout_ms,
            upstream_drain_max_bytes: c.upstream_drain_max_bytes,
            max_request_bytes: c.max_request_bytes,
            max_response_bytes: c.max_response_bytes,
            max_event_bytes: c.max_event_bytes,
            buffer_size: c.buffer_size,
            cached_buffers: c.cached_buffers,
            body_timeout_secs: c.body_timeout_secs,
            connect_timeout_secs: c.connect_timeout_secs,
            upstream_proxy: c.upstream_proxy,
            upstream_ca_file: c.upstream_ca_file,
            upstream_pool_shards: c.upstream_pool_shards,
            upstream_pool_max_shards: c.upstream_pool_max_shards,
            upstream_pool_target_requests: c.upstream_pool_target_requests,
            upstream_max_connecting: c.upstream_max_connecting,
            upstream_header_timeout_secs: c.upstream_header_timeout_secs,
            stream_idle_timeout_secs: c.stream_idle_timeout_secs,
            max_stream_secs: c.max_stream_secs,
            heartbeat_secs: c.heartbeat_secs,
            routing: c.routing,
            token_counting: c.token_counting,
            observability: c.observability,
            logging: c.logging,
            routes: c.routes,
            operation_defaults: c.operation_defaults,
            strict_protocol_conversion: c.strict_protocol_conversion,
            request_fields: c.request_fields,
            portal_catalog_applied: c.portal_catalog_applied,
            portal_secrets: c.portal_secrets,
            portal_channels: c.portal_channels,
            javascript: c.javascript,
        }
    }
}
impl GatewayConfig {
    /// Merge a fresh host-owned policy before build/reload. Network synchronization remains host-owned.
    pub fn apply_portal_catalog(&mut self, catalog: &crate::config::Catalog) -> crate::Result<()> {
        let mut config = self.legacy(&AuthPolicy::HostManaged);
        config.apply_portal_catalog(catalog)?;
        *self = config.into();
        Ok(())
    }
    /// Parse the same provider/model shorthand and legacy TOML as the CLI.
    /// Listener/auth fields are discarded as in `From<Config>`; choose the
    /// embedded builder's AuthPolicy explicitly. Server tools use the builder.
    pub fn from_toml(text: &str) -> crate::Result<Self> {
        let config: Config =
            toml::from_str(text).map_err(|e| crate::Error::Config(e.to_string()))?;
        Ok(config.into())
    }
    pub(crate) fn legacy(&self, auth: &AuthPolicy) -> Config {
        Config {
            federation: self.federation.clone(),
            websocket: self.websocket.clone(),
            live_webrtc: self.live_webrtc.clone(),
            speech_bridge: self.speech_bridge.clone(),
            upstream_key_env: self.upstream_key_env.clone(),
            byok: self.byok.clone(),
            portal: self.portal.clone(),
            access: self.access.clone(),
            billing_backend: self.billing_backend.clone(),
            media_storage: self.media_storage.clone(),
            max_inflight: self.max_inflight,
            max_reading: self.max_reading,
            max_route_inflight: self.max_route_inflight,
            max_upstream_inflight: self.max_upstream_inflight,
            max_buffered_body_bytes: self.max_buffered_body_bytes,
            json_offload_threshold_bytes: self.json_offload_threshold_bytes,
            upstream_drain_timeout_ms: self.upstream_drain_timeout_ms,
            upstream_drain_max_bytes: self.upstream_drain_max_bytes,
            max_request_bytes: self.max_request_bytes,
            max_response_bytes: self.max_response_bytes,
            max_event_bytes: self.max_event_bytes,
            buffer_size: self.buffer_size,
            cached_buffers: self.cached_buffers,
            body_timeout_secs: self.body_timeout_secs,
            connect_timeout_secs: self.connect_timeout_secs,
            upstream_proxy: self.upstream_proxy.clone(),
            upstream_ca_file: self.upstream_ca_file.clone(),
            upstream_pool_shards: self.upstream_pool_shards,
            upstream_pool_max_shards: self.upstream_pool_max_shards,
            upstream_pool_target_requests: self.upstream_pool_target_requests,
            upstream_max_connecting: self.upstream_max_connecting,
            upstream_header_timeout_secs: self.upstream_header_timeout_secs,
            stream_idle_timeout_secs: self.stream_idle_timeout_secs,
            max_stream_secs: self.max_stream_secs,
            heartbeat_secs: self.heartbeat_secs,
            routing: self.routing.clone(),
            token_counting: self.token_counting.clone(),
            observability: self.observability.clone(),
            logging: self.logging.clone(),
            routes: self.routes.clone(),
            operation_defaults: self.operation_defaults.clone(),
            strict_protocol_conversion: self.strict_protocol_conversion,
            request_fields: self.request_fields.clone(),
            portal_catalog_applied: self.portal_catalog_applied,
            portal_secrets: self.portal_secrets.clone(),
            portal_channels: self.portal_channels.clone(),
            javascript: self.javascript.clone(),
            gateway_api_key_env: match auth {
                AuthPolicy::HostManaged => None,
                AuthPolicy::ApiKey { secret } => Some(secret.clone()),
            },
            ..Config::default()
        }
    }
}
/// Authentication is an explicit builder choice, never inferred from headers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthPolicy {
    /// The host must authenticate before entering the gateway mount.
    HostManaged,
    /// Require a constant-time checked Authorization: Bearer value.
    ApiKey { secret: String },
}
/// Instance capacities do not depend on a fictitious network worker count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceLimits {
    pub max_json_jobs: usize,
    pub max_upstream_drains: usize,
    /// Includes current and request-retained snapshots. Must be at least two.
    pub max_live_generations: usize,
    pub max_host_metadata_bytes: usize,
}
impl Default for InstanceLimits {
    fn default() -> Self {
        Self {
            max_json_jobs: 1,
            max_upstream_drains: 32,
            max_live_generations: 8,
            max_host_metadata_bytes: 64 * 1024,
        }
    }
}
