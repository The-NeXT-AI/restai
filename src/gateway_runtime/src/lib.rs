#![forbid(unsafe_code)]
//! Native execution layer shared by standalone and in-process entry points.
//! The root is a compatibility facade; implementation owners are grouped by role.
pub mod config;
mod extensions;
mod gateway;
mod governance;
mod integrations;
pub mod observability;
pub mod storage;
pub mod token_counting;
pub use config::websocket;

pub use extensions::{javascript, plugin, server_tools};
pub use gateway::state;
pub use governance::{access, portal, routing};
#[doc(hidden)]
pub use integrations::native;
#[cfg(feature = "tower")]
pub use integrations::tower;
pub use observability as telemetry;
pub use observability::logging;

pub use config::policy::{AuthPolicy, GatewayConfig, InstanceLimits};
pub use config::secrets::{EnvSecrets, MapSecrets, SecretProvider};
pub use config::{
    ByokConfig, ByokPrice, Catalog, CatalogModel, CatalogProvider, CatalogRouting, CatalogUpstream,
    Route, SpeechBridgeConfig,
};
pub use gateway::body::{BytesBody, GatewayBody, GatewayData};
pub use integrations::control::{
    Builder, Capabilities, EmbeddedGateway, GatewayControl, InstanceStatus, ReloadReport,
    ShutdownReport, Status,
};
pub use integrations::tasks::TaskStatus;
pub use integrations::{HostContext, Observer, RoutingIdentity};
pub use restai_kernel as kernel;
pub use restai_kernel::{Error, Result, billing, buffer, clock, error, json, protocol, sse};
