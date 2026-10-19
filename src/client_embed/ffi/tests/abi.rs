use restai_client_embed_ffi::*;
use serde_json::Value;
#[cfg(feature = "protocol-openai")]
use serde_json::json;
fn value(buffer: RestaiClientBuffer) -> Value {
    let result = unsafe {
        serde_json::from_slice(std::slice::from_raw_parts(buffer.data, buffer.len)).unwrap()
    };
    unsafe { restai_client_buffer_free(buffer) };
    result
}
#[test]
fn invalid_handles_and_null_inputs_do_not_unwind_across_abi() {
    assert_eq!(restai_client_abi_version(), 1);
    assert!(
        !value(unsafe { restai_client_call(u64::MAX, 6, std::ptr::null(), 0) })["ok"]
            .as_bool()
            .unwrap()
    );
    assert!(
        !value(unsafe { restai_client_new(std::ptr::null(), 1) })["ok"]
            .as_bool()
            .unwrap()
    );
    assert_eq!(restai_client_close(u64::MAX), 0);
}
#[cfg(feature = "protocol-openai")]
#[test]
fn owned_buffers_and_stale_handles_have_explicit_lifetimes() {
    let config = serde_json::to_vec(&json!({"upstream_url":"https://example.test/api"})).unwrap();
    let created = value(unsafe { restai_client_new(config.as_ptr(), config.len()) });
    let handle = created["value"]["handle"].as_u64().unwrap();
    let bill = value(unsafe { restai_client_call(handle, 6, std::ptr::null(), 0) });
    assert_eq!(bill["value"]["authoritative"], false);
    assert_eq!(restai_client_close(handle), 1);
    assert_eq!(restai_client_close(handle), 0);
    assert_eq!(
        value(unsafe { restai_client_call(handle, 6, std::ptr::null(), 0) })["ok"],
        false
    );
}
