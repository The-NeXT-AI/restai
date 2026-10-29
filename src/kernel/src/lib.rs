#![forbid(unsafe_code)]
//! One transport-free implementation shared by all three entry points.
//! The root preserves the SDK facade over role-owned implementation modules.
pub mod billing;
mod client;
mod codec;
pub mod protocol;
mod support;

pub use billing::{
    BillingLedger, CacheWriteTier, CacheWriteUse, CompiledPricing, ContextTier, MediaTier, Pricing,
};
pub use client::{
    BillingSnapshot, ClientConfig, Limits, PreparedRequest, ResponseHead, Session, SessionState,
    UsageSnapshot, compiled_protocols,
};
pub use codec::{buffer, events, json, sse};
pub use support::error::{Error, Result};
pub use support::{clock, error};
