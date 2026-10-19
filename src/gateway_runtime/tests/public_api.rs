//! Public paths stay stable while private implementation owners move.
use restai_gateway_runtime::{
    AuthPolicy, Builder, BytesBody, Capabilities, EmbeddedGateway, EnvSecrets, Error, GatewayBody,
    GatewayConfig, GatewayControl, GatewayData, HostContext, InstanceLimits, InstanceStatus,
    MapSecrets, Observer, ReloadReport, Result, Route, SecretProvider, ShutdownReport, Status,
    TaskStatus, access, billing, buffer, config, javascript, json, kernel, native, observability,
    plugin, protocol, routing, sse, state, telemetry,
};

#[test]
fn native_runtime_facade_preserves_existing_paths_and_types() -> Result<()> {
    let _: Option<(
        Builder,
        BytesBody,
        Capabilities,
        GatewayBody,
        GatewayControl,
        GatewayData,
    )> = None;
    let _: Option<(
        InstanceStatus,
        ReloadReport,
        ShutdownReport,
        Status,
        TaskStatus,
    )> = None;
    let _: Option<(EnvSecrets, MapSecrets, Route)> = None;
    let _: Option<&dyn SecretProvider> = None;
    let _: Option<&dyn Observer> = None;
    let _: fn(GatewayConfig) -> Builder = EmbeddedGateway::builder;
    let _: Option<native::WireBody> = None;
    let _: Option<native::PreparedGateway> = None;
    let _: Error = kernel::Error::Busy;
    let _: kernel::billing::BillingRecord = billing::BillingRecord::default();
    let _: telemetry::ObservabilityConfig = observability::ObservabilityConfig::default();
    let _ = (
        config::Config::default(),
        GatewayConfig::default(),
        InstanceLimits::default(),
    );
    let _ = (
        AuthPolicy::HostManaged,
        HostContext::default(),
        javascript::ScriptConfig::default(),
    );
    let _ = (
        plugin::Registry::default(),
        routing::RoutingConfig::default(),
    );
    let _: Option<access::AccessConfig> = None;
    let _: Option<&dyn routing::DeploymentSelector> = None;
    let _ = protocol::BuiltinAdapter(protocol::WireProtocol::Openai);
    assert!(buffer::BufferChain::default().is_empty());
    assert_eq!(
        state::RequestState::default().phase(),
        state::Phase::Accepted
    );
    let event = sse::Event::json(None, &json::from_str::<serde_json::Value>("{}")?)?;
    assert!(event.data_present);
    Ok(())
}

#[cfg(feature = "tower")]
#[test]
fn tower_adapter_keeps_its_original_public_path() {
    let _: Option<restai_gateway_runtime::tower::GatewayService> = None;
}
