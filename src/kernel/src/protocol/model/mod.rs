//! Canonical wire-independent request, response and delta data.
mod delta;
pub mod media;
pub(super) mod request;
mod response;
pub use delta::Delta;
pub use request::{Content, GenerateRequest, Message, OutputFormat, Tool};
pub use response::{Completion, OpenaiResponseMetadata, StopReason, Usage};

pub use media::{Media, MediaKind, MediaSource};
