//! Keep the public SDK paths stable when implementation directories change.
use restai::{
    Error, Result,
    billing::BillingRecord,
    buffer::BufferChain,
    config::Config,
    error,
    gateway::{Body, Gateway},
    javascript::ScriptConfig,
    json,
    plugin::Registry,
    protocol::{BuiltinAdapter, WireProtocol},
    runtime,
    sse::Event,
    state::{Phase, RequestState},
};
use std::sync::Arc;

#[test]
fn existing_sdk_module_paths_remain_available() -> Result<()> {
    let _: fn(Config, Registry) -> Result<Arc<Gateway>> = Gateway::new;
    let _ = runtime::run;
    let _: Option<Body> = None;
    let _: Body = http_body_util::BodyExt::boxed_unsync(http_body_util::BodyExt::map_err(
        http_body_util::Full::new(bytes::Bytes::from_static(b"sdk")),
        |never: std::convert::Infallible| -> Error { match never {} },
    ));
    let _: Error = error::Error::Busy;
    let _ = ScriptConfig::default();
    let _ = BuiltinAdapter(WireProtocol::Openai);

    assert!(BufferChain::default().is_empty());
    assert_eq!(BillingRecord::default().total_tokens(), None);
    assert_eq!(RequestState::default().phase(), Phase::Accepted);

    let event = Event::json(None, &json::from_str::<serde_json::Value>("{}")?)?;
    assert!(event.data_present);
    Ok(())
}
