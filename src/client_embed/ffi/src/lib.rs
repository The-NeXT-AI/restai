//! Raw pointers are confined to this boundary crate. Caller-owned inputs must
//! be readable for len bytes for the duration of the call. Returned buffers must
//! be freed exactly once with restai_client_buffer_free, never the host allocator.
use restai_client_embed::{ClientConfig, Session};
use std::{
    collections::HashMap,
    panic::{AssertUnwindSafe, catch_unwind},
    slice,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};
const MAX_INPUT: usize = 64 * 1024 * 1024;
const MAX_SESSIONS: usize = 1024;
#[repr(C)]
pub struct RestaiClientBuffer {
    pub data: *mut u8,
    pub len: usize,
}
static NEXT: AtomicU64 = AtomicU64::new(1);
type Handles = HashMap<u64, Arc<Mutex<Session>>>;
fn handles() -> &'static Mutex<Handles> {
    static HANDLES: OnceLock<Mutex<Handles>> = OnceLock::new();
    HANDLES.get_or_init(|| Mutex::new(HashMap::new()))
}
fn buffer(value: serde_json::Value) -> RestaiClientBuffer {
    let bytes = serde_json::to_vec(&value)
        .expect("JSON envelope")
        .into_boxed_slice();
    let len = bytes.len();
    RestaiClientBuffer {
        data: Box::into_raw(bytes).cast::<u8>(),
        len,
    }
}
fn boundary(call: impl FnOnce() -> Result<serde_json::Value, String>) -> RestaiClientBuffer {
    match catch_unwind(AssertUnwindSafe(call)) {
        Ok(Ok(value)) => buffer(serde_json::json!({"ok":true,"value":value})),
        Ok(Err(error)) => buffer(serde_json::json!({"ok":false,"error":error})),
        Err(_) => buffer(serde_json::json!({"ok":false,"error":"client engine panicked"})),
    }
}
unsafe fn input<'a>(data: *const u8, len: usize) -> Result<&'a [u8], String> {
    if len > MAX_INPUT || (len != 0 && data.is_null()) {
        return Err("invalid input pointer/length".into());
    }
    if len == 0 {
        return Ok(&[]);
    }
    // SAFETY: the C ABI requires a readable caller-owned buffer for len bytes.
    Ok(unsafe { slice::from_raw_parts(data, len) })
}
#[unsafe(no_mangle)]
pub extern "C" fn restai_client_abi_version() -> u32 {
    1
}
/// # Safety
/// `data` must be readable for `len` bytes, or null when len is zero.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn restai_client_new(data: *const u8, len: usize) -> RestaiClientBuffer {
    boundary(|| {
        let bytes = unsafe { input(data, len) }?;
        let config: ClientConfig = serde_json::from_slice(bytes)
            .map_err(|_| "invalid client configuration JSON".to_owned())?;
        let session = Session::new(config).map_err(|e| e.to_string())?;
        let mut handles = handles().lock().map_err(|_| "handle registry poisoned")?;
        if handles.len() >= MAX_SESSIONS {
            return Err("client session capacity reached".into());
        }
        let handle = NEXT
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                n.checked_add(1).filter(|n| *n <= i64::MAX as u64)
            })
            .map_err(|_| "handle namespace exhausted")?;
        handles.insert(handle, Arc::new(Mutex::new(session)));
        Ok(serde_json::json!({"handle":handle}))
    })
}
/// # Safety
/// `data` must be readable for `len` bytes, or null when len is zero.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn restai_client_call(
    handle: u64,
    operation: u32,
    data: *const u8,
    len: usize,
) -> RestaiClientBuffer {
    boundary(|| {
        let input = unsafe { input(data, len) }?;
        let session = handles()
            .lock()
            .map_err(|_| "handle registry poisoned")?
            .get(&handle)
            .cloned()
            .ok_or("invalid/closed client handle")?;
        let mut session = session.lock().map_err(|_| "client session poisoned")?;
        session.command(operation, input).map_err(|e| e.to_string())
    })
}
/// Invalid/closed handles return 0; successful removal returns 1. Operations
/// already in progress retain their Arc; callers should cancel before close.
#[unsafe(no_mangle)]
pub extern "C" fn restai_client_close(handle: u64) -> u32 {
    handles()
        .lock()
        .map(|mut h| u32::from(h.remove(&handle).is_some()))
        .unwrap_or(0)
}
/// # Safety
/// Pass only an unmodified live buffer returned by this library, exactly once.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn restai_client_buffer_free(buffer: RestaiClientBuffer) {
    if !buffer.data.is_null() {
        // SAFETY: buffers originate from Box<[u8]> in buffer(), with this length.
        drop(unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(buffer.data, buffer.len)) });
    }
}
