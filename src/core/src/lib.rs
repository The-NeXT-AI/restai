#![forbid(unsafe_code)]
//! Standalone entry and backwards-compatible SDK paths. Pure logic is shared
//! with both embed modes; the native gateway execution has one implementation.
pub mod gateway;
pub mod logging;
pub mod runtime;
pub use restai_gateway_runtime::websocket;
pub use restai_gateway_runtime::{access, config, javascript, plugin, state};
pub use restai_kernel as kernel;
pub use restai_kernel::{Error, Result, billing, buffer, clock, error, json, protocol, sse};

pub use restai_gateway_runtime::{
    portal, routing, server_tools, storage, telemetry, token_counting,
};
