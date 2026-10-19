#![forbid(unsafe_code)]
//! Client entry point: the shared kernel plus optional WASM bindings. The host
//! owns all networking, credentials and persistence.
pub use restai_kernel::*;
#[cfg(all(feature = "wasm", target_arch = "wasm32"))]
mod wasm;
