use crate::{ClientConfig, Session};
use wasm_bindgen::prelude::*;
fn js_error(e: impl std::fmt::Display) -> JsValue {
    JsValue::from_str(&e.to_string())
}
#[wasm_bindgen(js_name=ClientSession)]
pub struct WasmSession {
    inner: Session,
}
#[wasm_bindgen(js_class=ClientSession)]
impl WasmSession {
    #[wasm_bindgen(constructor)]
    pub fn new(config_json: &str) -> Result<WasmSession, JsValue> {
        let config: ClientConfig = crate::json::from_str(config_json).map_err(js_error)?;
        Ok(Self {
            inner: Session::new(config).map_err(js_error)?,
        })
    }
    pub fn prepare_request(&mut self, input: &[u8]) -> Result<String, JsValue> {
        crate::json::to_string(&self.inner.prepare_request(input).map_err(js_error)?)
            .map_err(js_error)
    }
    pub fn start_response(&mut self, status: u16, content_type: &str) -> Result<String, JsValue> {
        crate::json::to_string(
            &self
                .inner
                .start_response(status, content_type)
                .map_err(js_error)?,
        )
        .map_err(js_error)
    }
    pub fn push_response(&mut self, input: &[u8]) -> Result<Vec<u8>, JsValue> {
        self.inner.push_response(input).map_err(js_error)
    }
    pub fn finish(&mut self) -> Result<Vec<u8>, JsValue> {
        self.inner.finish().map_err(js_error)
    }
    pub fn cancel(&mut self) -> String {
        crate::json::to_string(&self.inner.cancel()).expect("serializable billing")
    }
    pub fn billing(&self) -> String {
        crate::json::to_string(&self.inner.billing()).expect("serializable billing")
    }
    pub fn fail_response(&mut self) -> String {
        crate::json::to_string(&self.inner.fail_response()).expect("serializable billing")
    }
    pub fn is_complete(&self) -> bool {
        self.inner.is_complete()
    }
}
#[wasm_bindgen]
pub fn compiled_protocols() -> String {
    crate::json::to_string(&crate::compiled_protocols()).expect("protocol names")
}
