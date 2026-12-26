//! Protocol SDK with canonical data, contracts and statically compiled providers.
//! Public exports are the same facade used by native, embedded and WASM clients.
mod adapter;
#[cfg(feature = "protocol-openai")]
mod serving;
#[cfg(feature = "protocol-anthropic")]
pub mod anthropic;
mod builtin;
pub mod compatibility;
pub mod counting;
#[cfg(feature = "protocol-gemini")]
pub mod gemini;
#[cfg(feature = "protocol-gemini")]
pub mod interactions;
mod generation;
mod google_fields;
pub use google_fields::normalize_generate_content;
pub use generation::{GenerationOptions, SafetySetting};
mod metering;
mod model;
mod reasoning;
pub use reasoning::ReasoningConfig;
#[cfg(feature = "protocol-openai")]
pub mod openai;
pub mod operations;
pub mod realtime;
// Metering uses the format and tool validators even in plugin-only builds.
mod request_fields;
mod request_support;
#[cfg(any(
    feature = "protocol-openai",
    feature = "protocol-anthropic",
    feature = "protocol-gemini"
))]
mod response_support;
#[cfg(feature = "protocol-openai")]
pub mod responses;
#[cfg(any(
    feature = "protocol-openai",
    feature = "protocol-anthropic",
    feature = "protocol-gemini"
))]
mod stream_support;
mod transcode;

pub use adapter::{
    ProtocolAdapter, RequestMetadata, ResponseContext, StreamDecoder, StreamEncoder,
};
pub use builtin::{BuiltinAdapter, WireProtocol, builtin_adapter};
pub use metering::{
    MeteredRequest, MeteringCapabilities, inspect_metered, inspect_modalities, output_cap_field,
};
pub use model::media;
pub use model::{
    Completion, Content, Delta, GenerateRequest, Media, MediaKind, MediaSource, Message, OpenaiResponseMetadata, OutputFormat,
    StopReason, Tool, Usage,
};
pub use transcode::{
    finish_stream, transcode_event, transcode_event_bounded, transcode_event_with_budget,
};

#[cfg(feature = "protocol-openai")]
pub(crate) fn now() -> u64 {
    crate::clock::now()
}
