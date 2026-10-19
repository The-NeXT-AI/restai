//! Canonical wire-independent request, response and delta data.
mod delta;
pub mod media;
mod request;
mod response;
pub use delta::Delta;
pub use request::{Content, GenerateRequest, Message, Tool};
pub use response::{Completion, StopReason, Usage};

pub use media::{Media, MediaKind, MediaSource};
