//! JSON execution engine: simd-json tape/borrowed strings, reusable worker-local
//! scratch, and an immutable routing scanner. serde_json::Value is retained only
//! as the public plugin/canonical-subtree compatibility type, never as a parser.
pub mod raw;
mod view;
use crate::Result;
use bytes::Bytes;
use serde::{Serialize, de::DeserializeOwned};
use simd_json::{Buffers, Tape};
use std::cell::RefCell;
pub use view::{Array, Ref};
const MAX_RETAINED_INPUT: usize = 256 * 1024;
struct Scratch {
    buffers: Buffers,
    tape: Tape<'static>,
    input: Vec<u8>,
}
impl Default for Scratch {
    fn default() -> Self {
        Self {
            buffers: Buffers::with_max_depth(512, 128),
            tape: Tape(Vec::new()),
            input: Vec::new(),
        }
    }
}
thread_local! {static SCRATCH:RefCell<Vec<Scratch>>=const{RefCell::new(Vec::new())};}
struct Lease {
    scratch: Option<Scratch>,
    cache: bool,
}
impl Lease {
    fn new(len: usize) -> Self {
        Self {
            scratch: Some(SCRATCH.with(|s| s.borrow_mut().pop()).unwrap_or_default()),
            cache: len <= MAX_RETAINED_INPUT,
        }
    }
    fn get(&mut self) -> &mut Scratch {
        self.scratch.as_mut().expect("live scratch")
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        if self.cache
            && let Some(scratch) = self.scratch.take()
        {
            SCRATCH.with(|s| {
                let mut free = s.borrow_mut();
                if free.len() < 2 {
                    free.push(scratch);
                }
            });
        }
    }
}
fn visit<T>(
    scratch: &mut Scratch,
    input: &mut [u8],
    f: impl FnOnce(Ref<'_>) -> Result<T>,
) -> Result<T> {
    let mut tape = std::mem::replace(&mut scratch.tape, Tape(Vec::new())).reset();
    let result = simd_json::fill_tape(input, &mut scratch.buffers, &mut tape)
        .map_err(crate::Error::from)
        .and_then(|()| f(Ref::Tape(&tape.0)));
    scratch.tape = tape.reset();
    result
}
/// Strings borrow the mutable request/event slab. Only explicitly retained
/// canonical fields are copied; no per-object DOM/hash maps are materialized.
pub fn with_tape<T>(input: &mut [u8], f: impl FnOnce(Ref<'_>) -> Result<T>) -> Result<T> {
    let mut lease = Lease::new(input.len());
    visit(lease.get(), input, f)
}
/// In-place when uniquely owned; shared/static Bytes are never mutated. The
/// fallback copies into reusable scratch rather than allocating a fresh Vec.
pub fn with_bytes<T>(input: Bytes, f: impl FnOnce(Ref<'_>) -> Result<T>) -> Result<T> {
    match input.try_into_mut() {
        Ok(mut input) => with_tape(&mut input, f),
        Err(input) => {
            let mut lease = Lease::new(input.len());
            let s = lease.get();
            let mut buffer = std::mem::take(&mut s.input);
            buffer.clear();
            buffer.extend_from_slice(&input);
            let result = visit(s, &mut buffer, f);
            s.input = buffer;
            result
        }
    }
}
/// Borrow immutable input through reusable scratch; no fresh input allocation
/// once warm. Use this when observers must not mutate the forwarded wire bytes.
pub fn with_slice<T>(input: &[u8], f: impl FnOnce(Ref<'_>) -> Result<T>) -> Result<T> {
    let mut lease = Lease::new(input.len());
    let scratch = lease.get();
    let mut buffer = std::mem::take(&mut scratch.input);
    buffer.clear();
    buffer.extend_from_slice(input);
    let result = visit(scratch, &mut buffer, f);
    scratch.input = buffer;
    result
}

/// Owned compatibility parsing is reserved for mutation plugins/custom adapters
/// and retained tool-argument subtrees. Builtin reads use with_tape instead.
pub fn from_mut_slice<T: DeserializeOwned>(input: &mut [u8]) -> Result<T> {
    let mut lease = Lease::new(input.len());
    Ok(simd_json::serde::from_slice_with_buffers(
        input,
        &mut lease.get().buffers,
    )?)
}
pub fn from_slice<T: DeserializeOwned>(input: &[u8]) -> Result<T> {
    let mut lease = Lease::new(input.len());
    let s = lease.get();
    s.input.clear();
    s.input.extend_from_slice(input);
    Ok(simd_json::serde::from_slice_with_buffers(
        &mut s.input,
        &mut s.buffers,
    )?)
}
pub fn from_str<T: DeserializeOwned>(input: &str) -> Result<T> {
    from_slice(input.as_bytes())
}
pub fn to_vec<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>> {
    Ok(simd_json::to_vec(value)?)
}
pub fn to_string<T: Serialize + ?Sized>(value: &T) -> Result<String> {
    Ok(simd_json::to_string(value)?)
}
pub fn string_vec(value: Ref<'_>) -> Result<Vec<String>> {
    value
        .as_array()
        .ok_or_else(|| crate::Error::Invalid("expected array of strings".into()))?
        .iter()
        .map(|v| {
            v.as_str()
                .map(str::to_owned)
                .ok_or_else(|| crate::Error::Invalid("expected string array element".into()))
        })
        .collect()
}

/// Check an unmaterialized JSON tree before any last-key-wins conversion.
pub fn validate_unique(value: Ref<'_>) -> Result<()> {
    fn check(v: crate::json::Ref<'_>, depth: usize) -> Result<()> {
        if depth > 64 {
            return Err(crate::Error::Invalid("JSON nesting limit".into()));
        }
        if let Some(object) = v.as_object() {
            let mut seen = std::collections::HashSet::new();
            for (key, value) in object.iter() {
                if !seen.insert(key) {
                    return Err(crate::Error::Invalid("duplicate JSON field".into()));
                }
                check(value, depth + 1)?;
            }
        } else if let Some(array) = v.as_array() {
            for value in array.iter() {
                check(value, depth + 1)?;
            }
        }
        Ok(())
    }
    check(value, 0)
}
