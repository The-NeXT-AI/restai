//! The source layout must not become the public SDK's import contract.
use restai_kernel::{
    BillingLedger, BillingSnapshot, ClientConfig, CompiledPricing, Error, Limits, PreparedRequest,
    Pricing, ResponseHead, Result, Session, SessionState, UsageSnapshot, billing, buffer, clock,
    compiled_protocols, error, events, json, protocol, sse,
};

#[test]
fn portable_root_exports_and_protocol_contracts_remain_available() -> Result<()> {
    let _: Option<(
        BillingSnapshot,
        PreparedRequest,
        ResponseHead,
        UsageSnapshot,
    )> = None;
    let _: Option<CompiledPricing> = None;
    let _: fn(ClientConfig) -> Result<Session> = Session::new;
    let _: fn(usize) -> Result<BillingLedger> = BillingLedger::new;
    let _: fn(&protocol::BuiltinAdapter) -> protocol::WireProtocol = |adapter| adapter.0;
    let _: Option<&dyn protocol::ProtocolAdapter> = None;
    let _: Option<&dyn protocol::StreamDecoder> = None;
    let _: Option<&dyn protocol::StreamEncoder> = None;
    let _: Option<(
        protocol::GenerateRequest,
        protocol::Completion,
        protocol::Delta,
    )> = None;
    let _: Option<(protocol::MeteredRequest, protocol::MeteringCapabilities)> = None;
    let _: Error = error::Error::Busy;
    let record: billing::BillingRecord = Default::default();
    assert_eq!(record.total_tokens(), None);
    assert!(buffer::BufferChain::default().is_empty());
    assert_eq!(Limits::default().max_chunk_bytes, 256 * 1024);
    assert!(!SessionState::Prepared.is_terminal());
    let _ = Pricing {
        currency: "USD".into(),
        input_per_million: Some("1".into()),
        output_per_million: Some("1".into()),
        cached_input_per_million: None,
        cache_creation_per_million: None,
        cache_writes: None,
        context_tiers: None,
        media_tiers: None,
        max_units: None,
        minimum_units: None,
    };
    let event = sse::Event::json(None, &json::from_str::<serde_json::Value>("{}")?)?;
    events::validate_events(&[event], 1024)?;
    assert_eq!(clock::with_created(17, || 42), 42);
    let _ = compiled_protocols();
    Ok(())
}
