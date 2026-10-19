//! Internal composition API for native entry points, not a second request engine.
pub use crate::gateway::engine::body::{Output, WireBody};
pub use crate::gateway::engine::{PreparedGateway, Resources};
use crate::{InstanceLimits, Result, config::Config, plugin::Registry};
use std::sync::Arc;
pub fn full(data: bytes::Bytes) -> WireBody {
    crate::gateway::engine::body::full(data)
}
pub fn resources(config: &Config) -> Arc<Resources> {
    let limits = InstanceLimits {
        max_json_jobs: config.workers.clamp(1, 16),
        max_upstream_drains: config.max_inflight.min(32),
        ..Default::default()
    };
    Resources::new(
        config,
        &limits,
        Arc::new(crate::integrations::tasks::Tasks::default()),
    )
}
/// Prepare and accept a single snapshot, retaining its routing policies/debt.
/// Multiworker hosts must instead stage the whole batch with `prepare_candidate`.
pub fn prepare(
    config: Config,
    registry: Registry,
    resources: Arc<Resources>,
    previous: Option<&PreparedGateway>,
) -> Result<Arc<PreparedGateway>> {
    let gateway = prepare_candidate(config, registry, resources, previous)?;
    gateway.commit_prepared_state();
    Ok(gateway)
}
/// Prepare a candidate without publishing its new routing state. After every
/// worker has prepared successfully, call `PreparedGateway::commit_prepared_state`
/// immediately before installing the accepted snapshot.
pub fn prepare_candidate(
    config: Config,
    registry: Registry,
    resources: Arc<Resources>,
    previous: Option<&PreparedGateway>,
) -> Result<Arc<PreparedGateway>> {
    config.validate(&registry)?;
    let mut secrets = crate::config::secrets::ResolvedSecrets::environment(&config)?;
    secrets.environment_registry(&registry)?;
    PreparedGateway::prepare(config, registry, resources, previous, &secrets)
}
