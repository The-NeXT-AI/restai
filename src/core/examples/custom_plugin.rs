//! Run with: cargo run --example custom_plugin -- src/core/examples/plugin.toml
use bytes::Bytes;
use restai::{
    Result,
    config::Config,
    plugin::{Filter, Module, Registry, RequestContext},
    sse::Event,
};
use serde_json::{Value, json};
use std::sync::Arc;
struct Uppercase;
struct UppercaseFilter;
impl Module for Uppercase {
    fn name(&self) -> &str {
        "uppercase"
    }
    fn create(&self) -> Box<dyn Filter> {
        Box::new(UppercaseFilter)
    }
}
impl Filter for UppercaseFilter {
    fn needs_request_json(&self) -> bool {
        false
    }
    fn on_response(&mut self, _: &mut RequestContext, response: &mut Value) -> Result<()> {
        if let Some(text) = response["choices"][0]["message"]["content"].as_str() {
            response["choices"][0]["message"]["content"] = json!(text.to_uppercase());
        }
        Ok(())
    }
    fn on_event(&mut self, _: &mut RequestContext, mut event: Event) -> Result<Vec<Event>> {
        // Filters run on the downstream protocol after built-in conversion.
        if event.data.is_empty() || event.data == "[DONE]" {
            return Ok(vec![event]);
        }
        let mut value: Value = restai::json::from_slice(&event.data)?;
        if let Some(text) = value["choices"][0]["delta"]["content"].as_str() {
            value["choices"][0]["delta"]["content"] = json!(text.to_uppercase());
            event.data = Bytes::from(restai::json::to_vec(&value)?);
        }
        Ok(vec![event])
    }
    fn on_finish(&mut self, ctx: &RequestContext) {
        eprintln!("request {}: {:?}", ctx.id, ctx.state.phase());
    }
}
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| concat!(env!("CARGO_MANIFEST_DIR"), "/examples/plugin.toml").into());
    let mut registry = Registry::builtins();
    registry.register_module(Arc::new(Uppercase))?;
    restai::runtime::run(Config::load(path)?, registry).await
}
