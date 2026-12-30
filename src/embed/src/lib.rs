#![forbid(unsafe_code)]
//! In-process entry point. The request engine is shared with the standalone CLI.
//! Host framework adapters do not own listeners, process signals or log setup.
#[cfg(feature = "axum")]
pub mod axum;
#[cfg(feature = "tower")]
pub use restai_gateway_runtime::tower;
pub use restai_gateway_runtime::{
    AuthPolicy, Builder, ByokConfig, ByokPrice, BytesBody, Capabilities, EmbeddedGateway,
    EnvSecrets, Error, GatewayBody, GatewayConfig, GatewayControl, GatewayData, HostContext,
    InstanceLimits, InstanceStatus, MapSecrets, Observer, ReloadReport, Result, Route,
    RoutingIdentity, SecretProvider, ShutdownReport, Status, TaskStatus, access,
    billing as billing_sdk, buffer, javascript, json, kernel, plugin, protocol, sse, state,
    storage,
};

pub use restai_gateway_runtime::{
    logging, portal, routing, server_tools, telemetry, token_counting,
};

pub use restai_gateway_runtime::config::federation::{
    FederationChatAuthorizer, FederationChatOpener, FederationConfig, OpenedChat,
};
pub use restai_gateway_runtime::config::{LiveWebRtcConfig, OperationDefaults, UpstreamProxy};
pub use restai_gateway_runtime::{SpeechBridgeConfig, websocket};
